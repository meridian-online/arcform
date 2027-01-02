//! Operators that fetch, discover and unpack files: requests, redirects, links and archives.

use super::*;

#[test]
fn http_fetch_declares_only_its_output() {
    // Ingress produces the local artifact and reads no graph node (the
    // network source isn't in the AssetGraph).
    let hf: Value =
        serde_yaml::from_str("url: https://x/edgar.parquet\nout: build/edgar.parquet").unwrap();
    let a = assets_for("http_fetch", Some(&hf)).unwrap();
    assert_eq!(a.produces, vec!["build/edgar.parquet".to_string()]);
    assert!(a.reads.is_empty());
}

// ── html_link_discover ──────────────────────────────────────────────────

#[test]
fn archive_extract_is_in_catalog() {
    assert!(resolve("archive_extract@^1.0").is_ok());
}

#[test]
fn html_link_discover_is_in_catalog() {
    assert!(resolve("html_link_discover@1").is_ok());
    assert!(resolve("html_link_discover@2").is_err()); // version not satisfied
}

/// Each operator a transport feature carries, with a `with:` block it accepts.
const TRANSPORT_OPERATORS: [(&str, &str, bool, &str); 11] = [
    (
        "reduce_columns",
        "reduce-columns",
        cfg!(feature = "reduce-columns"),
        "input: data/a.parquet\ncolumns: [a, b]\nmethod: pca\nout: build/a.parquet",
    ),
    (
        "http_fetch",
        "http-fetch",
        cfg!(feature = "http-fetch"),
        "url: https://x.invalid/a.csv\nout: build/a.csv",
    ),
    (
        "html_link_discover",
        "http-fetch",
        cfg!(feature = "http-fetch"),
        "url: https://x.invalid/\npattern: 'a.*\\.zip'\nout: build/urls.txt",
    ),
    (
        "ducklake_write",
        "http-fetch",
        cfg!(feature = "http-fetch"),
        "public_base: https://lake.example/\ncatalog: catalog/t.ducklake\ndata_path: lake/\n\
             local_catalog: build/lake/t.ducklake\ntables:\n  - table: demo.codes\n    \
             from: data/codes.parquet\n    descriptor: codes.json\ncredential:\n  type: r2\n  \
             bucket: b\n  env: { key_id: K, secret: S, account_id: A }",
    ),
    (
        "lake_descriptor",
        "http-fetch",
        cfg!(feature = "http-fetch"),
        "catalog: lake/open.ducklake\nall: build/all.json",
    ),
    (
        "opendal_fetch",
        "opendal",
        cfg!(feature = "opendal"),
        "from: s3://bucket/a.parquet\nto: build/a.parquet",
    ),
    (
        "opendal_list",
        "opendal",
        cfg!(feature = "opendal"),
        "from: s3://bucket/raw/\nto: build/files.parquet",
    ),
    (
        "opendal_put",
        "opendal",
        cfg!(feature = "opendal"),
        "from: build/a.parquet\nto: s3://bucket/a.parquet",
    ),
    (
        "statistics_read",
        "file-readers",
        cfg!(feature = "file-readers"),
        "path: raw/a.sav\noutput: t",
    ),
    (
        "pdf_read",
        "file-readers",
        cfg!(feature = "file-readers"),
        "path: raw/a.pdf\noutput: t",
    ),
    (
        "evtx_read",
        "file-readers",
        cfg!(feature = "file-readers"),
        "path: raw/a.evtx\noutput: t",
    ),
];

// A build without a transport still knows the operators it carries: each is in the
// catalog, validates its `with:`, declares its assets and is described, in every
// build. Only running one needs the feature, and a build without it says which.
#[test]
fn a_transport_operator_is_described_in_every_build_and_runs_only_with_its_feature() {
    for (name, feature, built, with) in TRANSPORT_OPERATORS {
        let with: Value = serde_yaml::from_str(with).unwrap();
        let op = resolve(&format!("{name}@1")).unwrap_or_else(|e| panic!("{name}: {e}"));
        assert!(catalog_names().contains(&name), "{name}");
        let assets = op.assets(&with).unwrap_or_else(|e| panic!("{name}: {e}"));
        assert!(
            !assets.produces.is_empty() || !assets.reads.is_empty(),
            "{name} declares its assets"
        );
        assert!(description(name).is_some(), "{name} is described");
        assert!(with_schema(name).is_some(), "{name} has a `with:` schema");
        assert_eq!(op.missing_feature(), (!built).then_some(feature), "{name}");
        if !built {
            let dir = tempfile::tempdir().unwrap();
            let ctx = OpContext {
                dir: dir.path(),
                db_path: &dir.path().join("t.duckdb"),
                env: &HashMap::new(),
                dotenv: no_dotenv(),
                timeout: None,
                cache: None,
                packs: HashMap::new(),
                step_name: name,
                workspace_key: None,
                source_dir: dir.path(),
                force: false,
                publish: false,
                no_publish: false,
                offline: false,
                assets: crate::local_assets::run_plan::AssetRunOptions::default(),
                forwarded_secrets: &std::sync::Mutex::new(Vec::new()),
                rotated_secrets: None,
                secrets: ResolvedStepSecrets::empty(),
                strip_env: no_strip_env(),
                scrubber: no_scrubber(),
                parent_inputs: no_parent_inputs(),
                connection: None,
            };
            let err = op.run(&with, &ctx).expect_err(name).to_string();
            assert!(
                err.contains(&format!("`{feature}` feature")),
                "{name}: {err}"
            );
            assert!(
                std::fs::read_dir(dir.path()).unwrap().next().is_none(),
                "{name}"
            );
        }
    }
}

// A run refuses a step this build cannot run before any step runs, naming the
// step and the feature, where the manifest itself still loads.
#[test]
fn a_run_refuses_an_operator_its_build_cannot_run_before_any_step() {
    for (name, feature, built, with) in TRANSPORT_OPERATORS {
        let indented: String = with.lines().map(|l| format!("\n      {l}")).collect();
        let yaml = format!(
            "name: t\nsteps:\n  - name: first\n    command: echo hi\n  \
                 - name: fetch\n    op: {name}@1\n    with:{indented}\n"
        );
        let manifest = crate::manifest::Manifest::from_yaml_str(&yaml)
            .unwrap_or_else(|e| panic!("{name} loads: {e}\n{yaml}"));
        let refused = refuse_unrunnable(&manifest);
        if built {
            refused.unwrap_or_else(|e| panic!("{name}: {e}"));
        } else {
            let err = refused.expect_err(name).to_string();
            assert!(err.contains("step 'fetch'"), "{name}: {err}");
            assert!(
                err.contains(&format!("`{feature}` feature")),
                "{name}: {err}"
            );
        }
    }
}

#[test]
fn html_link_discover_declares_only_its_output() {
    let with: Value = serde_yaml::from_str(
        "url: https://www.sec.gov/x\npattern: 'ncen.*\\.zip'\nout: build/ncen_urls.txt",
    )
    .unwrap();
    let a = assets_for("html_link_discover", Some(&with)).unwrap();
    assert_eq!(a.produces, vec!["build/ncen_urls.txt".to_string()]);
    assert!(a.reads.is_empty());
}

#[test]
fn html_link_discover_rejects_bad_config() {
    // missing required `out`
    let bad: Value = serde_yaml::from_str("url: https://x\npattern: 'a'").unwrap();
    assert!(assets_for("html_link_discover", Some(&bad)).is_err());
    // unknown field (deny_unknown_fields)
    let bad: Value =
        serde_yaml::from_str("url: https://x\npattern: 'a'\nout: o\nbogus: 1").unwrap();
    assert!(assets_for("html_link_discover", Some(&bad)).is_err());
    // invalid `pattern` regex is a load-time validation error
    let bad: Value = serde_yaml::from_str("url: https://x\npattern: '('\nout: o").unwrap();
    assert!(assets_for("html_link_discover", Some(&bad)).is_err());
}

#[test]
fn discover_links_extracts_absolutises_dedups_in_order() {
    let page = "https://www.sec.gov/data-research/sec-markets-data/form-n-cen-data-sets";
    let html = r#"
            <a href="/files/dera/data/ncen_2024q4.zip">Q4</a>
            <a href='/files/dera/data/ncen_2024q3.zip'>Q3</a>
            <a href="/about">nope</a>
            <a href="https://cdn.example.com/ncen_2024q2.zip">Q2 abs</a>
            <a href="/files/dera/data/ncen_2024q4.zip">Q4 dup</a>
            <a href="/files/dera/data/other_2024q1.zip">other</a>
        "#;
    let re = regex::Regex::new(r"ncen.*\.zip").unwrap();
    let all = discover_links(html, page, &re, None);
    assert_eq!(
        all,
        vec![
            "https://www.sec.gov/files/dera/data/ncen_2024q4.zip".to_string(),
            "https://www.sec.gov/files/dera/data/ncen_2024q3.zip".to_string(),
            "https://cdn.example.com/ncen_2024q2.zip".to_string(),
        ]
    );
    // `/about` and `other_2024q1.zip` don't match `pattern`; the duplicate Q4 is
    // de-duped, first-seen order preserved.

    // cap: `limit` truncates to the head of the ordered, de-duped list.
    let capped = discover_links(html, page, &re, Some(2));
    assert_eq!(
        capped,
        vec![
            "https://www.sec.gov/files/dera/data/ncen_2024q4.zip".to_string(),
            "https://www.sec.gov/files/dera/data/ncen_2024q3.zip".to_string(),
        ]
    );
}

#[test]
fn absolutise_handles_relative_forms() {
    let page = "https://www.sec.gov/a/b/page.html";
    assert_eq!(
        absolutise(page, "/files/x.zip").as_deref(),
        Some("https://www.sec.gov/files/x.zip")
    );
    // path-relative resolves against the page's directory base.
    assert_eq!(
        absolutise(page, "c.zip").as_deref(),
        Some("https://www.sec.gov/a/b/c.zip")
    );
    // absolute is kept verbatim; protocol-relative borrows the page scheme.
    assert_eq!(
        absolutise(page, "https://cdn/x").as_deref(),
        Some("https://cdn/x")
    );
    assert_eq!(
        absolutise(page, "//cdn.example.com/x").as_deref(),
        Some("https://cdn.example.com/x")
    );
    assert_eq!(absolutise(page, "#frag"), None);
    assert_eq!(absolutise(page, ""), None);
}

// ── archive_extract ─────────────────────────────────────────────────────

#[test]
fn archive_extract_declares_members_and_reads() {
    let with: Value = serde_yaml::from_str(
        "archive: build/ncen/2024q1.zip\nmembers: [REGISTRANT.tsv, FUND_REPORTED_INFO.tsv]\ndest: build/ncen/2024q1",
    )
    .unwrap();
    let a = assets_for("archive_extract", Some(&with)).unwrap();
    assert_eq!(a.reads, vec!["build/ncen/2024q1.zip".to_string()]);
    // Case-preserved, exactly as `members` declares it — `asset.rs` is the one
    // place that lowercases for graph identity; this layer must not do it first,
    // or the real on-disk spelling is gone before anything downstream sees it.
    assert_eq!(
        a.produces,
        vec![
            "build/ncen/2024q1/REGISTRANT.tsv".to_string(),
            "build/ncen/2024q1/FUND_REPORTED_INFO.tsv".to_string(),
        ]
    );
    // Explicit members are individual files, not the coarse directory node.
    assert_eq!(
        a.kinds.get("build/ncen/2024q1/REGISTRANT.tsv"),
        Some(&crate::asset_kind::AssetKind::File)
    );
    assert_eq!(
        a.kinds.get("build/ncen/2024q1.zip"),
        Some(&crate::asset_kind::AssetKind::File)
    );
}

#[test]
fn archive_extract_pattern_only_declares_dest_node() {
    let with: Value =
        serde_yaml::from_str("archive: a.zip\npattern: '\\.tsv$'\ndest: build/out").unwrap();
    let a = assets_for("archive_extract", Some(&with)).unwrap();
    assert_eq!(a.reads, vec!["a.zip".to_string()]);
    assert_eq!(a.produces, vec!["build/out".to_string()]);
    // A pattern-only selection isn't known until the archive is opened — however
    // many files match land inside `dest`, so it is a directory, not one file.
    // This is what fixes round 7's regression: emptying this directory while
    // keeping it present must still be answerable for drift, which only a
    // directory-content hash (not an `is_dir()` presence check) can do.
    assert_eq!(
        a.kinds.get("build/out"),
        Some(&crate::asset_kind::AssetKind::Directory)
    );
}

/// A step's run takes its extraction from `extraction`, so a `pattern` that is
/// no regex is refused there, and never read as selecting nothing.
#[test]
fn archive_extract_extraction_refuses_a_pattern_that_is_no_regex() {
    let with: Value =
        serde_yaml::from_str("archive: a.zip\npattern: '(unclosed'\ndest: out").unwrap();
    let cfg = ArchiveExtractConfig::parse(&with).expect("the config reads");
    let refused = cfg
        .extraction(Path::new("/protocol"))
        .err()
        .map(|e| e.to_string());
    assert!(
        refused
            .as_deref()
            .is_some_and(|e| e.contains("invalid `pattern` regex")),
        "an extraction from a pattern that is no regex must be refused, got {refused:?}"
    );
}

#[test]
fn archive_extract_rejects_bad_config() {
    // neither `members` nor `pattern` — nothing to select
    let bad: Value = serde_yaml::from_str("archive: a.zip\ndest: out").unwrap();
    assert!(assets_for("archive_extract", Some(&bad)).is_err());
    // unknown field (deny_unknown_fields)
    let bad: Value =
        serde_yaml::from_str("archive: a.zip\nmembers: [x]\ndest: out\nbogus: 1").unwrap();
    assert!(assets_for("archive_extract", Some(&bad)).is_err());
    // invalid `pattern` regex
    let bad: Value = serde_yaml::from_str("archive: a.zip\npattern: '('\ndest: out").unwrap();
    assert!(assets_for("archive_extract", Some(&bad)).is_err());
    // blank or directory-shaped `dates` path
    let bad: Value =
        serde_yaml::from_str("archive: a.zip\nmembers: [x]\ndest: out\ndates: ''").unwrap();
    assert!(assets_for("archive_extract", Some(&bad)).is_err());
    let bad: Value =
        serde_yaml::from_str("archive: a.zip\nmembers: [x]\ndest: out\ndates: build/").unwrap();
    assert!(assets_for("archive_extract", Some(&bad)).is_err());
}

#[test]
fn safe_relative_guards_zip_slip_and_preserves_case() {
    // Rejected: traversal, absolute, Windows drive / UNC.
    assert!(safe_relative("../evil.txt").is_none());
    assert!(safe_relative("a/../../b").is_none());
    assert!(safe_relative("/etc/passwd").is_none());
    assert!(safe_relative("C:\\Windows\\x").is_none());
    assert!(safe_relative("\\\\server\\share").is_none());
    // Accepted: real case preserved, `.` components dropped.
    assert_eq!(
        safe_relative("REGISTRANT.tsv"),
        Some(PathBuf::from("REGISTRANT.tsv"))
    );
    assert_eq!(
        safe_relative("Sub/Dir/File.TSV"),
        Some(PathBuf::from("Sub/Dir/File.TSV"))
    );
    assert_eq!(safe_relative("./a/./b"), Some(PathBuf::from("a/b")));
}

/// Build a DEFLATE-compressed in-memory zip of `(name, bytes)` members. Exercises
/// the `deflate-flate2` backend end-to-end (the compression the N-CEN zips use).
fn build_zip(entries: &[(&str, &[u8])], method: zip::CompressionMethod) -> Vec<u8> {
    use std::io::{Cursor, Write};
    let mut buf = Vec::new();
    {
        let mut zw = zip::ZipWriter::new(Cursor::new(&mut buf));
        let opts = zip::write::SimpleFileOptions::default().compression_method(method);
        for (name, bytes) in entries {
            zw.start_file(*name, opts).unwrap();
            zw.write_all(bytes).unwrap();
        }
        zw.finish().unwrap();
    }
    buf
}

#[test]
fn extract_members_roundtrip_preserves_case_and_selects() {
    let dir = tempfile::tempdir().unwrap();
    let zip_bytes = build_zip(
        &[
            ("REGISTRANT.tsv", b"cik\tlei\n1\tABC\n"),
            ("FUND_REPORTED_INFO.tsv", b"series_id\tlei\nS1\tXYZ\n"),
            ("SUBMISSION.tsv", b"unwanted\n"),
        ],
        zip::CompressionMethod::Deflated,
    );
    let members = vec![
        "REGISTRANT.tsv".to_string(),
        "FUND_REPORTED_INFO.tsv".to_string(),
    ];
    let written = extract_members(
        std::io::Cursor::new(&zip_bytes),
        dir.path(),
        &members,
        None,
        None,
    )
    .unwrap();
    assert_eq!(written.len(), 2);

    // Real (upper) case preserved on disk; content round-trips through DEFLATE.
    let reg = dir.path().join("REGISTRANT.tsv");
    assert!(
        reg.exists(),
        "REGISTRANT.tsv (real case) should exist on disk"
    );
    assert_eq!(std::fs::read_to_string(&reg).unwrap(), "cik\tlei\n1\tABC\n");
    assert!(dir.path().join("FUND_REPORTED_INFO.tsv").exists());
    // Non-selected member is not extracted; no leftover `.part` temp file.
    assert!(!dir.path().join("SUBMISSION.tsv").exists());
    assert!(!dir.path().join("REGISTRANT.tsv.part").exists());
}

/// Clear the UTF-8 flag (general purpose bit 11) on every local and central header
/// of `zip_bytes`, and replace each `from` byte of member names with `to`, so a test
/// can hold a name the writer would otherwise flag or refuse.
fn unflag_names(mut zip_bytes: Vec<u8>, from: u8, to: u8) -> Vec<u8> {
    let mut i = 0;
    while i + 46 <= zip_bytes.len() {
        let (flag_at, name_len_at, name_at) = match &zip_bytes[i..i + 4] {
            [0x50, 0x4b, 0x03, 0x04] => (i + 6, i + 26, i + 30),
            [0x50, 0x4b, 0x01, 0x02] => (i + 8, i + 28, i + 46),
            _ => {
                i += 1;
                continue;
            }
        };
        zip_bytes[flag_at + 1] &= !0x08;
        let name_len =
            u16::from_le_bytes([zip_bytes[name_len_at], zip_bytes[name_len_at + 1]]) as usize;
        for b in &mut zip_bytes[name_at..name_at + name_len] {
            if *b == from {
                *b = to;
            }
        }
        i = name_at + name_len;
    }
    zip_bytes
}

/// Both passes of `extract_members` (the central-directory count and the extraction
/// itself) must decode a member's name alike: an unflagged name that is valid UTF-8
/// reads as UTF-8, and one that is not reads as CP437.
#[test]
fn extract_members_decodes_unflagged_names_alike_in_both_passes() {
    // Valid UTF-8 written without the UTF-8 flag.
    let dir = tempfile::tempdir().unwrap();
    let zip_bytes = unflag_names(
        build_zip(&[("café.tsv", b"utf8")], zip::CompressionMethod::Stored),
        0,
        0,
    );
    let written = extract_members(
        std::io::Cursor::new(&zip_bytes),
        dir.path(),
        &["café.tsv".to_string()],
        None,
        None,
    )
    .unwrap();
    assert_eq!(written, vec![dir.path().join("café.tsv")]);
    assert_eq!(
        std::fs::read_to_string(dir.path().join("café.tsv")).unwrap(),
        "utf8"
    );

    // CP437 0x82 is `é`; the byte alone is not valid UTF-8.
    let dir = tempfile::tempdir().unwrap();
    let zip_bytes = unflag_names(
        build_zip(&[("caf~.tsv", b"cp437")], zip::CompressionMethod::Stored),
        b'~',
        0x82,
    );
    let written = extract_members(
        std::io::Cursor::new(&zip_bytes),
        dir.path(),
        &["café.tsv".to_string()],
        None,
        None,
    )
    .unwrap();
    assert_eq!(written, vec![dir.path().join("café.tsv")]);
    assert_eq!(
        std::fs::read_to_string(dir.path().join("café.tsv")).unwrap(),
        "cp437"
    );
}

/// The Protocol's directory can reach an operator as a relative path, and `dest` is
/// already joined onto it, so the refusals must hold for that spelling too.
#[cfg(unix)]
#[test]
fn remove_stale_refuses_an_unsafe_dest_under_a_relative_protocol_directory() {
    let outside = tempfile::tempdir().unwrap();
    std::fs::write(outside.path().join("mine.txt"), "mine").unwrap();
    // Below the working directory with no `..`, which would lead back to the same place
    // from any directory deep enough and hide a path joined twice.
    std::fs::create_dir_all("target").unwrap();
    let held = tempfile::tempdir_in("target").unwrap();
    let root = std::fs::canonicalize(held.path()).unwrap();
    let dir = Path::new("target").join(root.file_name().unwrap());
    for sub in ["raw", "build/.arcform", "data"] {
        std::fs::create_dir_all(root.join(sub)).unwrap();
    }
    std::os::unix::fs::symlink(outside.path(), root.join("linked")).unwrap();
    std::fs::write(
        root.join("raw/a.zip"),
        build_zip(&[("a.csv", b"new")], zip::CompressionMethod::Stored),
    )
    .unwrap();
    std::fs::write(root.join("data/p.duckdb"), "db").unwrap();

    let env = HashMap::new();
    let db = dir.join("data/p.duckdb");
    let mut ctx = test_ctx(&dir, &env);
    ctx.db_path = &db;
    let run = |dest: &str| {
        let with: Value = serde_yaml::from_str(&format!(
            "archive: raw/a.zip\nmembers: [a.csv]\ndest: {dest}\nremove_stale: true"
        ))
        .unwrap();
        ArchiveExtract.run(&with, &ctx)
    };
    for (dest, why) in [
        (".", "it is the protocol directory"),
        ("raw", "it holds the archive"),
        ("data", "it holds the database"),
        ("build", "arc keeps its run records there"),
        ("linked", "outside"),
    ] {
        let refused = run(dest).err().map(|e| e.to_string());
        assert!(
            refused.as_deref().is_some_and(|e| e.contains(why)),
            "dest {dest}: {refused:?}"
        );
    }
    assert!(root.join("raw/a.zip").exists() && db.exists());
    assert!(outside.path().join("mine.txt").exists());

    std::fs::create_dir_all(root.join("build/daily")).unwrap();
    std::fs::write(root.join("build/daily/old.csv"), "old").unwrap();
    run("build/daily").unwrap();
    assert!(root.join("build/daily/a.csv").exists());
    assert!(!root.join("build/daily/old.csv").exists());
}

#[test]
fn extraction_syncs_once_over_every_directory_it_wrote_to() {
    let tmp = tempfile::tempdir().unwrap();
    let dest = tmp.path().join("out");
    let zip_bytes = build_zip(
        &[
            ("top.txt", b"a"),
            ("a/b/deep.txt", b"b"),
            ("a/b/other.txt", b"c"),
            ("skipped/not.json", b"d"),
        ],
        zip::CompressionMethod::Deflated,
    );
    let re = regex::Regex::new(r"\.txt$").unwrap();
    let mut synced = Vec::new();
    extract_members_then(
        std::io::Cursor::new(&zip_bytes),
        &dest,
        &[],
        Some(&re),
        None,
        |dirs| {
            assert_eq!(std::fs::read(dest.join("top.txt")).unwrap(), b"a");
            assert_eq!(std::fs::read(dest.join("a/b/other.txt")).unwrap(), b"c");
            synced.push(dirs.iter().cloned().collect::<Vec<_>>());
        },
    )
    .unwrap();
    assert_eq!(
        synced,
        [[dest.clone(), dest.join("a"), dest.join("a/b")].to_vec()]
    );
}

#[test]
#[cfg(any(target_os = "macos", target_os = "linux"))]
fn the_last_sync_runs_once_for_each_filesystem() {
    let tmp = tempfile::tempdir().unwrap();
    let sub = tmp.path().join("sub");
    std::fs::create_dir(&sub).unwrap();
    let missing = tmp.path().join("missing");
    assert_eq!(finish_member_sync(&[missing.clone()].into()), 0);
    assert_eq!(
        finish_member_sync(&[tmp.path().to_path_buf(), sub, missing].into()),
        1
    );
}

#[test]
fn extract_members_selects_by_pattern() {
    let dir = tempfile::tempdir().unwrap();
    let zip_bytes = build_zip(
        &[
            ("REGISTRANT.tsv", b"a"),
            ("FUND_REPORTED_INFO.tsv", b"b"),
            ("readme.txt", b"c"),
        ],
        zip::CompressionMethod::Deflated,
    );
    let re = regex::Regex::new(r"\.tsv$").unwrap();
    let written = extract_members(
        std::io::Cursor::new(&zip_bytes),
        dir.path(),
        &[],
        Some(&re),
        None,
    )
    .unwrap();
    assert_eq!(written.len(), 2);
    assert!(dir.path().join("REGISTRANT.tsv").exists());
    assert!(!dir.path().join("readme.txt").exists());
}

#[test]
fn extract_members_blocks_zip_slip_write() {
    let dir = tempfile::tempdir().unwrap();
    // A hostile member named `../evil.txt`.
    let zip_bytes = build_zip(&[("../evil.txt", b"pwned")], zip::CompressionMethod::Stored);
    let re = regex::Regex::new("evil").unwrap();
    let res = extract_members(
        std::io::Cursor::new(&zip_bytes),
        dir.path(),
        &[],
        Some(&re),
        None,
    );
    // Invariant: whether the writer stored `../evil.txt` verbatim (→ guard rejects,
    // `Err`) or normalised it (→ lands safely inside `dest`), nothing is ever
    // written to the traversal target outside `dest`.
    let escaped = dir.path().parent().unwrap().join("evil.txt");
    assert!(
        !escaped.exists(),
        "zip-slip must never write outside dest (res_ok={})",
        res.is_ok()
    );
}

type DosStamp = (u16, u8, u8, u8, u8, u8);

struct DatedZipEntry<'a> {
    name: &'a str,
    bytes: &'a [u8],
    dos_time: DosStamp,
    utc_mtime: Option<u32>,
}

/// Build an in-memory zip whose entries carry explicit MS-DOS dates and optional
/// extended-timestamp (`0x5455`) UTC mtimes.
fn build_dated_zip(entries: &[DatedZipEntry<'_>]) -> Vec<u8> {
    use std::io::{Cursor, Write};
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
                payload[0] = 1; // flags: modification time present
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

/// Build a valid zip containing duplicate central-directory entries with the same
/// name by writing distinct placeholder names of equal byte length and rewriting
/// them to `duplicate_name` (CRC-32 covers file content only, not the filename).
fn build_duplicate_member_zip(
    duplicate_name: &str,
    first: (&[u8], DosStamp),
    second: (&[u8], DosStamp),
    extra: &[DatedZipEntry<'_>],
) -> Vec<u8> {
    let mut alt = duplicate_name.as_bytes().to_vec();
    alt[0] = if alt[0] == b'X' { b'Y' } else { b'X' };
    let alt_name = String::from_utf8(alt).unwrap();

    let mut entries = vec![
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
    ];
    for e in extra {
        entries.push(DatedZipEntry {
            name: e.name,
            bytes: e.bytes,
            dos_time: e.dos_time,
            utc_mtime: e.utc_mtime,
        });
    }
    let mut bytes = build_dated_zip(&entries);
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

#[test]
fn archive_extract_declares_dates_as_produced_file() {
    let with_members: Value = serde_yaml::from_str(
        "archive: build/sbsdf.zip\nmembers: [econcord.txt]\ndest: build/sbsdf\ndates: build/sbsdf_dates.json",
    )
    .unwrap();
    let a = assets_for("archive_extract", Some(&with_members)).unwrap();
    assert_eq!(a.reads, vec!["build/sbsdf.zip".to_string()]);
    assert_eq!(
        a.produces,
        vec![
            "build/sbsdf/econcord.txt".to_string(),
            "build/sbsdf_dates.json".to_string(),
        ]
    );
    assert_eq!(
        a.kinds.get("build/sbsdf_dates.json"),
        Some(&crate::asset_kind::AssetKind::File)
    );

    let with_pattern: Value = serde_yaml::from_str(
        "archive: build/sbsdf.zip\npattern: '\\.txt$'\ndest: build/sbsdf\ndates: build/sbsdf_dates.json",
    )
    .unwrap();
    let a = assets_for("archive_extract", Some(&with_pattern)).unwrap();
    assert_eq!(
        a.produces,
        vec![
            "build/sbsdf".to_string(),
            "build/sbsdf_dates.json".to_string(),
        ]
    );
    assert_eq!(
        a.kinds.get("build/sbsdf"),
        Some(&crate::asset_kind::AssetKind::Directory)
    );
    assert_eq!(
        a.kinds.get("build/sbsdf_dates.json"),
        Some(&crate::asset_kind::AssetKind::File)
    );
}

#[test]
fn extract_members_writes_dates_for_present_member_and_ignores_extended_utc_timestamp() {
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("out");
    let dates_path = dir.path().join("meta/dates.json");
    // DOS local date/time 2026-07-27 12:38:06 paired with an extended-timestamp
    // UTC mtime of 2026-07-27 16:38:06Z (which converts to 2026-07-28 in UTC+10),
    // plus a late-at-night local entry (2026-12-31 23:59:58) and an unselected
    // neighbour with a different date.
    let utc_2026_07_27_16_38_06: u32 = 1_785_170_286;
    let zip_bytes = build_dated_zip(&[
        DatedZipEntry {
            name: "iconcord.txt",
            bytes: b"neighbour",
            dos_time: (2026, 10, 22, 0, 54, 0),
            utc_mtime: None,
        },
        DatedZipEntry {
            name: "econcord.txt",
            bytes: b"codes",
            dos_time: (2026, 7, 27, 12, 38, 6),
            utc_mtime: Some(utc_2026_07_27_16_38_06),
        },
        DatedZipEntry {
            name: "late.txt",
            bytes: b"year-end",
            dos_time: (2026, 12, 31, 23, 59, 58),
            utc_mtime: None,
        },
    ]);
    let members = vec!["econcord.txt".to_string(), "late.txt".to_string()];
    let written = extract_members(
        std::io::Cursor::new(&zip_bytes),
        &dest,
        &members,
        None,
        Some(&dates_path),
    )
    .unwrap();
    assert_eq!(written.len(), 2);
    assert!(dest.join("econcord.txt").is_file());
    assert!(dest.join("late.txt").is_file());
    assert!(!dest.join("iconcord.txt").exists());
    assert!(dates_path.is_file());
    assert!(!dir.path().join("meta/dates.json.part").exists());

    let parsed: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&dates_path).unwrap()).unwrap();
    assert_eq!(
        parsed,
        serde_json::json!([
            { "member": "econcord.txt", "date": "2026-07-27" },
            { "member": "late.txt", "date": "2026-12-31" }
        ])
    );
}

#[test]
fn extract_members_fails_when_named_member_is_absent_and_writes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("out");
    let dates_path = dir.path().join("dates.json");
    let zip_bytes = build_dated_zip(&[
        DatedZipEntry {
            name: "iconcord.txt",
            bytes: b"other",
            dos_time: (2026, 10, 22, 0, 54, 0),
            utc_mtime: None,
        },
        DatedZipEntry {
            name: "old/econcord.txt",
            bytes: b"nested",
            dos_time: (2025, 7, 1, 0, 0, 0),
            utc_mtime: None,
        },
    ]);
    let members = vec!["econcord.txt".to_string()];
    let err = extract_members(
        std::io::Cursor::new(&zip_bytes),
        &dest,
        &members,
        None,
        Some(&dates_path),
    )
    .unwrap_err();
    let msg = err.to_string();
    assert!(msg.contains("0 members named 'econcord.txt'"), "got: {msg}");
    assert!(!dest.exists(), "dest must not be created on absent member");
    assert!(
        !dates_path.exists(),
        "dates file must not be written on absent member"
    );
}

#[test]
fn extract_members_fails_when_selected_member_is_present_twice_and_writes_nothing() {
    let zip_bytes = build_duplicate_member_zip(
        "econcord.txt",
        (b"first", (2026, 7, 27, 12, 0, 0)),
        (b"second", (2026, 8, 1, 12, 0, 0)),
        &[DatedZipEntry {
            name: "keep.txt",
            bytes: b"ok",
            dos_time: (2026, 7, 20, 0, 0, 0),
            utc_mtime: None,
        }],
    );

    // Explicit `members` naming the duplicated entry fails and writes nothing.
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("out");
    let dates_path = dir.path().join("dates.json");
    let members = vec!["econcord.txt".to_string()];
    let err = extract_members(
        std::io::Cursor::new(&zip_bytes),
        &dest,
        &members,
        None,
        Some(&dates_path),
    )
    .unwrap_err();
    assert!(
        err.to_string().contains("2 members named 'econcord.txt'"),
        "got: {err}"
    );
    assert!(!dest.exists());
    assert!(!dates_path.exists());

    // `pattern` matching the duplicated entry also fails and writes nothing.
    let dir2 = tempfile::tempdir().unwrap();
    let dest2 = dir2.path().join("out");
    let dates2 = dir2.path().join("dates.json");
    let re = regex::Regex::new(r"\.txt$").unwrap();
    let err2 = extract_members(
        std::io::Cursor::new(&zip_bytes),
        &dest2,
        &[],
        Some(&re),
        Some(&dates2),
    )
    .unwrap_err();
    assert!(
        err2.to_string().contains("2 members named 'econcord.txt'"),
        "got: {err2}"
    );
    assert!(!dest2.exists());
    assert!(!dates2.exists());

    // Selecting only the non-duplicated neighbour ignores the unselected duplicate.
    let dir3 = tempfile::tempdir().unwrap();
    let dest3 = dir3.path().join("out");
    let dates3 = dir3.path().join("dates.json");
    let members3 = vec!["keep.txt".to_string()];
    extract_members(
        std::io::Cursor::new(&zip_bytes),
        &dest3,
        &members3,
        None,
        Some(&dates3),
    )
    .unwrap();
    let parsed: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&dates3).unwrap()).unwrap();
    assert_eq!(
        parsed,
        serde_json::json!([{ "member": "keep.txt", "date": "2026-07-20" }])
    );
}

#[test]
fn extract_members_writes_sorted_dates_for_pattern_matches() {
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("out");
    let dates_path = dir.path().join("dates.json");
    let zip_bytes = build_dated_zip(&[
        DatedZipEntry {
            name: "z.csv",
            bytes: b"1",
            dos_time: (2026, 3, 15, 9, 0, 0),
            utc_mtime: None,
        },
        DatedZipEntry {
            name: "a.csv",
            bytes: b"2",
            dos_time: (2026, 1, 5, 18, 30, 0),
            utc_mtime: None,
        },
        DatedZipEntry {
            name: "notes.txt",
            bytes: b"3",
            dos_time: (2025, 12, 1, 0, 0, 0),
            utc_mtime: None,
        },
    ]);
    let re = regex::Regex::new(r"\.csv$").unwrap();
    extract_members(
        std::io::Cursor::new(&zip_bytes),
        &dest,
        &[],
        Some(&re),
        Some(&dates_path),
    )
    .unwrap();
    let parsed: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&dates_path).unwrap()).unwrap();
    assert_eq!(
        parsed,
        serde_json::json!([
            { "member": "a.csv", "date": "2026-01-05" },
            { "member": "z.csv", "date": "2026-03-15" }
        ])
    );
}

#[test]
fn extract_members_rejects_invalid_dos_date_only_when_dates_requested() {
    // Patch the central-directory MS-DOS date field to 0x0000 (invalid: month 0, day 0).
    let mut zip_bytes = build_dated_zip(&[DatedZipEntry {
        name: "a.txt",
        bytes: b"hi",
        dos_time: (2026, 7, 27, 12, 0, 0),
        utc_mtime: None,
    }]);
    let cd_pos = zip_bytes
        .windows(4)
        .position(|w| w == [0x50, 0x4b, 0x01, 0x02])
        .expect("central directory header");
    // MS-DOS last_mod_date sits at bytes 14..16 of the central directory header.
    zip_bytes[cd_pos + 14] = 0;
    zip_bytes[cd_pos + 15] = 0;

    let dir_with = tempfile::tempdir().unwrap();
    let dates_path = dir_with.path().join("dates.json");
    let err = extract_members(
        std::io::Cursor::new(&zip_bytes),
        &dir_with.path().join("out"),
        &["a.txt".to_string()],
        None,
        Some(&dates_path),
    )
    .unwrap_err();
    assert!(
        err.to_string().contains("carries no valid date"),
        "got: {err}"
    );
    assert!(!dir_with.path().join("out").exists());
    assert!(!dates_path.exists());

    // Without `dates:`, extraction still succeeds.
    let dir_without = tempfile::tempdir().unwrap();
    let written = extract_members(
        std::io::Cursor::new(&zip_bytes),
        &dir_without.path().join("out"),
        &["a.txt".to_string()],
        None,
        None,
    )
    .unwrap();
    assert_eq!(written.len(), 1);
}

#[test]
fn opendal_fetch_declares_only_its_output() {
    let of: Value =
        serde_yaml::from_str("from: s3://securelake/edgar.parquet\nto: build/edgar.parquet")
            .unwrap();
    let a = assets_for("opendal_fetch", Some(&of)).unwrap();
    assert_eq!(a.produces, vec!["build/edgar.parquet".to_string()]);
    assert!(a.reads.is_empty());
}

#[test]
fn opendal_fetch_accepts_headers() {
    // `headers` is a valid config field on opendal_fetch — it is carried to
    // the http(s) backend via a custom ReqwestTransport (see run()), not
    // rejected. The live transport wiring is proven by the SEC fetch in the
    // spike run; here we just assert the config is accepted + lineage holds.
    let with: Value = serde_yaml::from_str(
        "from: https://www.sec.gov/files/company_tickers.json\nto: build/tickers.json\nheaders:\n  User-Agent: 'Meridian (research@meridian.online)'",
    )
    .unwrap();
    let assets = assets_for("opendal_fetch", Some(&with)).unwrap();
    assert_eq!(assets.produces, vec!["build/tickers.json".to_string()]);
    assert!(assets.reads.is_empty());
}

#[cfg(feature = "http-fetch")]
#[test]
fn sha256_validator_accepts_only_a_bare_64_hex_digest() {
    let digest = "6b552ea48424648dc86d00df276f93fdfc55e9ad342ce3e4affc23a3a370792b";
    assert_eq!(
        sha256_validator(&format!("\"{}\"", digest)),
        Some(digest.to_string())
    );
    assert_eq!(
        sha256_validator(&format!("W/\"{}\"", digest.to_ascii_uppercase())),
        Some(digest.to_string())
    );
    // A git blob sha1 (40 hex), an opaque storage id, and an md5 are not it.
    assert_eq!(
        sha256_validator("\"9bb295ddab0e05d785b879661af7260fed5140fc\""),
        None
    );
    assert_eq!(sha256_validator("\"storage-object-id\""), None);
    assert_eq!(
        sha256_validator("\"5d41402abc4b2a76b9719d911017c592\""),
        None
    );
}

#[cfg(feature = "http-fetch")]
#[test]
fn join_location_resolves_absolute_and_relative_targets() {
    let base = "https://example.test/datasets/x/resolve/main/a.parquet";
    assert_eq!(
        join_location(base, "https://cdn.example.test/blob?sig=1").as_deref(),
        Some("https://cdn.example.test/blob?sig=1")
    );
    assert_eq!(
        join_location(base, "/blob").as_deref(),
        Some("https://example.test/blob")
    );
    assert_eq!(
        join_location(base, "b.parquet").as_deref(),
        Some("https://example.test/datasets/x/resolve/main/b.parquet")
    );
    assert_eq!(join_location("not a url", "/blob"), None);
}

#[cfg(feature = "http-fetch")]
fn fetch(dir: &Path, url: &str) -> Result<StepOutput> {
    let env = HashMap::new();
    let with: Value =
        serde_yaml::from_str(&format!("url: {}\nout: build/artifact.bin", url)).unwrap();
    HttpFetch.run(&with, &test_ctx(dir, &env))
}

/// An origin that gives every request `answer`, and what each one sent, body and all.
#[cfg(feature = "http-fetch")]
fn answering(answer: &str) -> (String, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
    use std::io::{BufRead, BufReader, Read, Write};

    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/rpc", listener.local_addr().unwrap());
    let requests = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let (heard, answer) = (requests.clone(), answer.to_string());
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut request = String::new();
            while reader.read_line(&mut request).is_ok_and(|n| n > 2) {}
            let length = request
                .lines()
                .find_map(|l| {
                    l.to_lowercase()
                        .strip_prefix("content-length: ")?
                        .parse()
                        .ok()
                })
                .unwrap_or(0);
            let mut body = vec![0; length];
            reader.read_exact(&mut body).unwrap();
            request.push_str(std::str::from_utf8(&body).unwrap());
            heard.lock().unwrap().push(request);
            let _ = stream.write_all(answer.as_bytes());
        }
    });
    (url, requests)
}

/// `HTTP/1.1 <status>` with `body`, as [`answering`] takes it.
#[cfg(feature = "http-fetch")]
fn reply(status: &str, body: &str) -> String {
    format!(
        "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
}

// The reply answers the body, so neither the copy on disk, its sidecar nor a matching
// pin may stand in for asking.
#[cfg(feature = "http-fetch")]
#[test]
fn a_post_is_sent_every_time_and_leaves_no_sidecar() {
    let (url, requests) = answering(&reply("200 OK", "the price is 3"));
    let dir = tempfile::tempdir().unwrap();
    let out = artifact(dir.path());
    std::fs::create_dir_all(out.parent().unwrap()).unwrap();
    std::fs::write(dir.path().join("ask.xml"), "<ask/>").unwrap();
    let earlier = crate::ingress_meta::FetchMeta {
        url: url.clone(),
        ..Default::default()
    };
    crate::ingress_meta::write(&out, &earlier).unwrap();

    let pin = {
        use sha2::{Digest, Sha256};
        format!("{:x}", Sha256::digest("the price is 3"))
    };
    for body in ["body: '{\"item\": 1}'", "body_file: ask.xml"] {
        fetch_with(
            dir.path(),
            &url,
            None,
            &format!("method: POST\n{body}\nsha256: {pin}"),
        )
        .unwrap();
        assert_eq!(std::fs::read_to_string(&out).unwrap(), "the price is 3");
        assert!(crate::ingress_meta::read(&out).is_none());
    }
    let requests = requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    assert!(requests[0].starts_with("POST /rpc ") && requests[0].ends_with("{\"item\": 1}"));
    assert!(requests[1].ends_with("<ask/>"));
}

#[cfg(feature = "http-fetch")]
#[test]
fn a_post_that_is_refused_or_answers_the_wrong_bytes_writes_nothing() {
    let wrong_pin = format!("sha256: {}", "0".repeat(64));
    let moved = "HTTP/1.1 307 Temporary Redirect\r\nLocation: http://elsewhere.invalid/\r\n\
                     Content-Length: 0\r\nConnection: close\r\n\r\n";
    for (answer, more, says) in [
        (
            reply("500 Internal Server Error", "<Fault>no such item</Fault>"),
            "",
            "no such item",
        ),
        (
            moved.to_string(),
            "",
            "redirected (307) to http://elsewhere.invalid/",
        ),
        (reply("200 OK", "other bytes"), wrong_pin.as_str(), "0000"),
    ] {
        let (url, requests) = answering(&answer);
        let dir = tempfile::tempdir().unwrap();
        let said = fetch_with(
            dir.path(),
            &url,
            None,
            &format!("method: POST\nbody: ask\n{more}"),
        )
        .unwrap_err()
        .to_string();
        assert!(said.contains(says), "{said}");
        assert!(!artifact(dir.path()).exists(), "{says}");
        assert_eq!(requests.lock().unwrap().len(), 1, "{says}");
    }
}

#[cfg(unix)]
#[test]
fn a_source_is_in_the_folder_or_in_an_input_arc_linked() {
    use std::os::unix::fs::symlink;
    let outside = tempfile::tempdir().unwrap();
    let parts = outside.path().join("parts");
    std::fs::create_dir(&parts).unwrap();
    std::fs::write(parts.join("a.csv"), "given").unwrap();
    std::fs::write(outside.path().join("b.csv"), "private").unwrap();
    symlink(outside.path().join("b.csv"), parts.join("b.csv")).unwrap();
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("in")).unwrap();
    std::fs::write(dir.path().join("in/a.csv"), "ours").unwrap();
    symlink(dir.path().join("in/a.csv"), dir.path().join("ours.csv")).unwrap();
    for link in ["given", "planted"] {
        symlink(&parts, dir.path().join(link)).unwrap();
    }
    symlink(outside.path().join("gone"), dir.path().join("gone")).unwrap();
    let inputs = crate::manifest::Manifest::from_yaml_str(
        "name: p\ninputs:\n  given:\n    path: given/\n    kind: directory\n  \
             planted:\n    path: planted/\n    kind: directory\n  gone:\n    path: gone\n\
             steps:\n  - name: s\n    command: echo ok\n",
    )
    .unwrap()
    .inputs;
    let made = ["given", "gone"].map(|link| {
        let entry = crate::subflow::record_staged_entry(&dir.path().join(link)).unwrap();
        (link.to_string(), entry)
    });
    let made = std::collections::BTreeMap::from(made);
    crate::subflow::write_staged_inputs(dir.path(), &made).unwrap();

    let env = HashMap::new();
    let mut ctx = test_ctx(dir.path(), &env);
    ctx.parent_inputs = &inputs;
    let read = |path: &str| {
        table_cells::ready_source("op", "from", &ctx, path)
            .map(|file| std::fs::read_to_string(file).unwrap())
            .map_err(|e| e.to_string())
    };
    assert_eq!(read("in/a.csv").unwrap(), "ours");
    assert_eq!(read("ours.csv").unwrap(), "ours");
    assert_eq!(read("given/a.csv").unwrap(), "given");
    for (path, says) in [
        ("planted/a.csv", "outside"),
        ("given/b.csv", "outside"),
        ("given/c.csv", "cannot be read"),
        ("gone", "cannot be read"),
        ("given", "is not a file"),
        ("in", "is not a file"),
        ("c.csv", "is not a file"),
    ] {
        let said = read(path).unwrap_err();
        assert!(said.contains(says), "{path}: {said}");
    }
    let nowhere = dir.path().join("nowhere");
    assert!(crate::subflow::resolve_staged_input(&nowhere, &inputs, "given").is_err());
    // A file may be yet to come into a given folder, but the folder itself must be there.
    let place = |path: &str| crate::subflow::staged_place(dir.path(), &inputs, path);
    let (slot, coming) = place("given/late.csv").unwrap().unwrap();
    assert_eq!(slot, "given");
    assert!(coming.ends_with("late.csv") && !coming.exists());
    let said = place("gone").unwrap_err().to_string();
    assert!(said.contains("the input `gone` cannot be read"), "{said}");
}

/// What a link names is outside the folder, so nothing is sent, and nothing written.
#[cfg(all(unix, feature = "http-fetch"))]
#[test]
fn a_step_sends_and_writes_only_inside_the_protocols_folder() {
    let outside = tempfile::tempdir().unwrap();
    std::fs::write(outside.path().join("a.csv"), "private").unwrap();
    let dir = tempfile::tempdir().unwrap();
    std::os::unix::fs::symlink(outside.path(), dir.path().join("out")).unwrap();

    let (url, requests) = answering(&reply("200 OK", "sent"));
    let said = fetch_with(dir.path(), &url, None, "method: POST\nbody_file: out/a.csv")
        .unwrap_err()
        .to_string();
    assert!(said.contains("body_file"), "{said}");
    assert!(requests.lock().unwrap().is_empty());

    #[cfg(feature = "opendal")]
    {
        let env = HashMap::new();
        let run = |op: &dyn Operator, with: &str| {
            op.run(
                &serde_yaml::from_str(with).unwrap(),
                &test_ctx(dir.path(), &env),
            )
            .unwrap_err()
            .to_string()
        };
        let said = run(
            &opendal_put::OpendalPut,
            "from: out/a.csv\nto: ftp://127.0.0.1:1/a.csv",
        );
        assert!(said.contains("`from`"), "{said}");
        let said = run(
            &opendal_list::OpendalList,
            "from: ftp://127.0.0.1:1/\nto: out/made/files.parquet",
        );
        assert!(said.contains("`to`"), "{said}");
        assert_eq!(std::fs::read_dir(outside.path()).unwrap().count(), 1);
    }
}

#[cfg(feature = "opendal")]
#[test]
fn an_opendal_fetch_that_fails_leaves_nothing_behind() {
    let dir = tempfile::tempdir().unwrap();
    let env = HashMap::new();
    let with = "from: ftp://127.0.0.1:1/a.csv\nto: build/a.csv";
    let said = OpendalFetch
        .run(
            &serde_yaml::from_str(with).unwrap(),
            &test_ctx(dir.path(), &env),
        )
        .unwrap_err()
        .to_string();
    assert!(said.contains("a.csv"), "{said}");
    let left = std::fs::read_dir(dir.path().join("build")).unwrap();
    assert_eq!(left.count(), 0);
}

#[test]
fn a_get_carries_no_body_and_a_request_has_one_body() {
    for (with, says) in [
        ("body: a", "a GET request carries no body"),
        ("body_file: a.xml", "a GET request carries no body"),
        ("method: POST\nbody: a\nbody_file: a.xml", "not both"),
        ("method: DELETE", "unknown variant"),
        (
            "method: POST\nbody_file: /etc/hosts",
            "inside the Protocol's folder",
        ),
        (
            "method: POST\nbody_file: ../.env",
            "inside the Protocol's folder",
        ),
    ] {
        let with = serde_yaml::from_str(&format!("url: https://x.invalid/\nout: a\n{with}"));
        let said = HttpFetchConfig::parse(&with.unwrap())
            .unwrap_err()
            .to_string();
        assert!(said.contains(says), "{said}");
    }
    let with = "url: https://x.invalid/\nout: a\nmethod: POST\nbody_file: ask.xml";
    let assets = HttpFetch
        .assets(&serde_yaml::from_str(with).unwrap())
        .unwrap();
    assert_eq!(assets.reads, ["ask.xml"]);
}

// The sidecar records the validator the REDIRECT offered, not the one
// the redirect target answered under. Reverting to the final hop's `ETag` puts
// `STORAGE_VALIDATOR` in the sidecar and reddens this.
#[cfg(feature = "http-fetch")]
#[test]
fn fetch_records_the_redirects_validator_not_the_final_hops() {
    let digest = payload_digest();
    let linked = format!("\"{}\"", digest);
    let server = origin::Origin::start(origin::Spec::linked(&linked));
    let dir = tempfile::tempdir().unwrap();

    fetch(dir.path(), &server.url("/file")).unwrap();

    let out = dir.path().join("build/artifact.bin");
    assert_eq!(std::fs::read(&out).unwrap(), origin::PAYLOAD);
    let meta = crate::ingress_meta::read(&out).expect("sidecar written");
    assert_eq!(meta.etag.as_deref(), Some(linked.as_str()));
    assert_ne!(meta.etag.as_deref(), Some(origin::STORAGE_VALIDATOR));
    assert_eq!(meta.content_sha256.as_deref(), Some(digest.as_str()));
}

// A second run against an unchanged remote transfers no payload — the
// origin's byte counter does not move, and the redirect target is not asked
// for at all.
#[cfg(feature = "http-fetch")]
#[test]
fn second_fetch_against_an_unchanged_remote_transfers_no_payload() {
    let digest = payload_digest();
    let linked = format!("\"{}\"", digest);
    let server = origin::Origin::start(origin::Spec::linked(&linked));
    let dir = tempfile::tempdir().unwrap();
    let url = server.url("/file");

    fetch(dir.path(), &url).unwrap();
    let after_first = server.bytes_served();
    assert_eq!(after_first, origin::PAYLOAD.len());

    fetch(dir.path(), &url).unwrap();
    assert_eq!(server.bytes_served(), after_first, "second run transferred");
    assert_eq!(server.hits("/blob"), 1, "redirect target re-requested");

    let sent = server.heads();
    let conditional = sent.last().expect("a second request was made");
    assert!(
        conditional
            .to_ascii_lowercase()
            .contains(&format!("if-none-match: {}", linked.to_ascii_lowercase())),
        "{}",
        conditional
    );
}

// The same no-retransfer guarantee for the other redirect shape — a `302` carrying no `ETag`, no
// `Last-Modified` and no `X-Linked-ETag`, which is what an http→https upgrade or
// a release redirect sends. Nothing on the first hop is storable, so the second
// run's `304` can only come from the target's validator, reached by forwarding
// the conditional. Recording the first hop's alone re-transfers PAYLOAD.
#[cfg(feature = "http-fetch")]
#[test]
fn a_redirect_carrying_no_validator_records_the_targets() {
    let server = origin::Origin::start(origin::Spec::default());
    let dir = tempfile::tempdir().unwrap();
    let url = server.url("/file");
    let out = dir.path().join("build/artifact.bin");

    fetch(dir.path(), &url).unwrap();
    let after_first = server.bytes_served();
    assert_eq!(after_first, origin::PAYLOAD.len());
    let meta = crate::ingress_meta::read(&out).expect("sidecar written");
    assert_eq!(meta.etag.as_deref(), Some(origin::STORAGE_VALIDATOR));

    fetch(dir.path(), &url).unwrap();
    assert_eq!(server.bytes_served(), after_first, "second run transferred");
    assert_eq!(std::fs::read(&out).unwrap(), origin::PAYLOAD);

    let sent = server.heads();
    let to_target = sent
        .last()
        .expect("the target was asked")
        .to_ascii_lowercase();
    assert!(
        to_target.contains(&format!(
            "if-none-match: {}",
            origin::STORAGE_VALIDATOR.to_ascii_lowercase()
        )),
        "{}",
        to_target
    );
}

// The fallback is reached only where the first hop offers nothing: a `302` with a
// `Last-Modified` and no `ETag` keeps that, and `STORAGE_VALIDATOR` — which the
// origin would not recognise — stays out of the sidecar.
#[cfg(feature = "http-fetch")]
#[test]
fn a_redirect_offering_only_last_modified_keeps_it() {
    const WHEN: &str = "Wed, 21 Oct 2026 07:28:00 GMT";
    let server = origin::Origin::start(origin::Spec {
        redirect_last_modified: Some(WHEN.to_string()),
        ..Default::default()
    });
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("build/artifact.bin");

    fetch(dir.path(), &server.url("/file")).unwrap();

    let meta = crate::ingress_meta::read(&out).expect("sidecar written");
    assert_eq!(meta.last_modified.as_deref(), Some(WHEN));
    assert!(meta.etag.is_none(), "{:?}", meta.etag);
}

// Where the origin declares a content hash on the redirect, the sidecar
// records it with no body transferred — here on a sidecar that predates the
// field, against an origin that ignores conditional requests entirely.
#[cfg(feature = "http-fetch")]
#[test]
fn declared_content_hash_is_recorded_without_downloading_the_body() {
    let digest = payload_digest();
    let server = origin::Origin::start(origin::Spec::linked_unconditional(&format!(
        "\"{}\"",
        digest
    )));
    let dir = tempfile::tempdir().unwrap();
    let url = server.url("/file");
    let out = dir.path().join("build/artifact.bin");

    fetch(dir.path(), &url).unwrap();
    let after_first = server.bytes_served();

    // Roll the sidecar back to the shape a fetch wrote before `content_sha256`
    // existed: the bytes' own hash, and no declaration.
    let mut aged = crate::ingress_meta::read(&out).unwrap();
    aged.content_sha256 = None;
    crate::ingress_meta::write(&out, &aged).unwrap();

    fetch(dir.path(), &url).unwrap();

    assert_eq!(server.bytes_served(), after_first, "second run transferred");
    assert_eq!(server.hits("/blob"), 1, "redirect target re-requested");
    assert_eq!(std::fs::read(&out).unwrap(), origin::PAYLOAD);
    let meta = crate::ingress_meta::read(&out).unwrap();
    assert_eq!(meta.content_sha256.as_deref(), Some(digest.as_str()));
}

// The declared hash is a match test, not a blanket skip: a different one is
// fetched.
#[cfg(feature = "http-fetch")]
#[test]
fn a_changed_declared_content_hash_transfers_again() {
    let digest = payload_digest();
    let server = origin::Origin::start(origin::Spec::linked_unconditional(&format!(
        "\"{}\"",
        digest
    )));
    let dir = tempfile::tempdir().unwrap();
    let url = server.url("/file");
    let out = dir.path().join("build/artifact.bin");

    fetch(dir.path(), &url).unwrap();
    let mut moved = crate::ingress_meta::read(&out).unwrap();
    moved.sha256 = "0".repeat(64);
    moved.content_sha256 = Some("1".repeat(64));
    crate::ingress_meta::write(&out, &moved).unwrap();

    fetch(dir.path(), &url).unwrap();
    assert_eq!(server.hits("/blob"), 2);
    assert_eq!(server.bytes_served(), origin::PAYLOAD.len() * 2);
}

// A credential the Protocol set via `headers_env` reaches the origin and stops
// there — every secret-backed header is dropped across a redirect.
#[cfg(feature = "http-fetch")]
#[test]
fn credentials_are_not_forwarded_to_the_redirect_target() {
    let server = origin::Origin::start(origin::Spec::linked_unconditional("\"opaque\""));
    let dir = tempfile::tempdir().unwrap();
    let env = HashMap::new();
    let secrets = ResolvedStepSecrets::new(BTreeMap::from([
        ("TEST_TOK".to_string(), "hunter2".to_string()),
        ("TEST_COOKIE".to_string(), "session=abc".to_string()),
    ]));
    let with: Value = serde_yaml::from_str(&format!(
        "url: {}\nout: build/artifact.bin\nheaders_env:\n  Authorization:\n    env: TEST_TOK\n    prefix: 'Bearer '\n  Cookie: TEST_COOKIE",
        server.url("/file")
    ))
    .unwrap();
    let mut ctx = test_ctx(dir.path(), &env);
    ctx.secrets = &secrets;
    HttpFetch.run(&with, &ctx).unwrap();

    let heads = server.heads();
    let to_origin = heads.first().unwrap().to_ascii_lowercase();
    let to_target = heads.last().unwrap().to_ascii_lowercase();
    assert!(to_origin.contains("authorization: bearer hunter2"));
    assert!(to_origin.contains("cookie: session=abc"));
    assert!(!to_target.contains("authorization"), "{}", to_target);
    assert!(!to_target.contains("cookie:"), "{}", to_target);
}

// `html_link_discover` sends the Protocol's headers, including secret-backed
// `headers_env` credentials, with its request, after arc's own User-Agent.
#[cfg(feature = "http-fetch")]
#[test]
fn html_link_discover_sends_the_protocols_headers() {
    let server = origin::Origin::start(origin::Spec::default());
    let dir = tempfile::tempdir().unwrap();
    let env = HashMap::new();
    let secrets = ResolvedStepSecrets::new(BTreeMap::from([(
        "TEST_TOK".to_string(),
        "hunter2".to_string(),
    )]));
    let with: Value = serde_yaml::from_str(&format!(
        "url: {}\npattern: x\nout: links.txt\nheaders:\n  X-Probe: probe\nheaders_env:\n  Authorization:\n    env: TEST_TOK\n    prefix: 'Bearer '",
        server.url("/blob")
    ))
    .unwrap();
    let mut ctx = test_ctx(dir.path(), &env);
    ctx.secrets = &secrets;
    HtmlLinkDiscover.run(&with, &ctx).unwrap();
    let head = server.heads().first().unwrap().to_ascii_lowercase();
    assert!(head.contains("authorization: bearer hunter2"), "{head}");
    assert!(head.contains("x-probe: probe"), "{head}");
    assert!(head.contains("user-agent: arcform"), "{head}");
}

// `html_link_discover` drops secret-backed `headers_env` headers when following a 302
// redirect, resolves links from the final page, and refuses redirect chains past
// `MAX_REDIRECTS` as well as a 3xx without a `Location` header.
#[cfg(feature = "http-fetch")]
#[test]
fn html_link_discover_strips_credentials_on_redirect_and_enforces_redirect_limits() {
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let seen = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
    let seen_bg = Arc::clone(&seen);
    let handle = std::thread::spawn(move || {
        // 2 requests for the 302 -> final page check, 1 for 302 without Location,
        // and MAX_REDIRECTS + 1 for the redirect-loop check.
        let total = 2 + 1 + (MAX_REDIRECTS as usize + 1);
        for _ in 0..total {
            let Ok((mut stream, _)) = listener.accept() else {
                break;
            };
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut req_line = String::new();
            let _ = reader.read_line(&mut req_line);
            let path = req_line
                .split_whitespace()
                .nth(1)
                .unwrap_or("/")
                .to_string();
            let mut headers_raw = String::new();
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).is_err() || line.trim().is_empty() {
                    break;
                }
                headers_raw.push_str(&line);
            }
            seen_bg.lock().unwrap().push((path.clone(), headers_raw));
            let resp = match path.as_str() {
                "/start" => "HTTP/1.1 302 Found\r\nLocation: /dir/index.html\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string(),
                "/dir/index.html" => {
                    let body = "<a href=\"report.csv\">csv</a>";
                    format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len())
                }
                "/no-location" => "HTTP/1.1 302 Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string(),
                _ => "HTTP/1.1 302 Found\r\nLocation: /loop\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string(),
            };
            let _ = stream.write_all(resp.as_bytes());
            let _ = stream.flush();
        }
    });

    let dir = tempfile::tempdir().unwrap();
    let env = HashMap::new();
    let secrets = ResolvedStepSecrets::new(BTreeMap::from([
        ("TEST_TOK".to_string(), "hunter2".to_string()),
        ("TEST_KEY".to_string(), "k-secret".to_string()),
    ]));

    // 1. 302 redirect drops Authorization & X-API-Key and writes final page links.
    let with: Value = serde_yaml::from_str(&format!(
        "url: http://{addr}/start\npattern: '\\.csv$'\nout: links.txt\nheaders_env:\n  Authorization:\n    env: TEST_TOK\n    prefix: 'Bearer '\n  X-API-Key: TEST_KEY"
    ))
    .unwrap();
    let mut ctx = test_ctx(dir.path(), &env);
    ctx.secrets = &secrets;
    HtmlLinkDiscover.run(&with, &ctx).unwrap();
    let links = std::fs::read_to_string(dir.path().join("links.txt")).unwrap();
    assert_eq!(links.trim(), format!("http://{addr}/dir/report.csv"));

    // 2. 302 without Location fails instead of succeeding with empty body.
    let no_loc: Value = serde_yaml::from_str(&format!(
        "url: http://{addr}/no-location\npattern: '\\.csv$'\nout: noloc.txt"
    ))
    .unwrap();
    let err = HtmlLinkDiscover
        .run(&no_loc, &ctx)
        .expect_err("302 without Location must fail")
        .to_string();
    assert!(err.contains("302"), "{err}");

    // 3. Chain exceeding MAX_REDIRECTS fails cleanly.
    let loop_with: Value = serde_yaml::from_str(&format!(
        "url: http://{addr}/loop\npattern: '\\.csv$'\nout: loop.txt"
    ))
    .unwrap();
    let err = HtmlLinkDiscover
        .run(&loop_with, &ctx)
        .expect_err("redirect loop must fail")
        .to_string();
    assert!(err.contains("redirects"), "{err}");

    let _ = handle.join();
    let recorded = seen.lock().unwrap();
    let hop0 = recorded[0].1.to_ascii_lowercase();
    let hop1 = recorded[1].1.to_ascii_lowercase();
    assert!(hop0.contains("authorization: bearer hunter2"), "{hop0}");
    assert!(hop0.contains("x-api-key: k-secret"), "{hop0}");
    assert!(!hop1.contains("authorization"), "{hop1}");
    assert!(!hop1.contains("x-api-key"), "{hop1}");
}

// `opendal_fetch` sends the Protocol's headers with its requests to an http(s)
// source.
#[cfg(all(feature = "http-fetch", feature = "opendal"))]
#[test]
fn opendal_fetch_sends_the_protocols_headers() {
    let server = origin::Origin::start(origin::Spec::default());
    let dir = tempfile::tempdir().unwrap();
    let env = HashMap::new();
    let with: Value = serde_yaml::from_str(&format!(
        "from: {}\nto: out.bin\nheaders:\n  X-Probe: probe",
        server.url("/blob")
    ))
    .unwrap();
    OpendalFetch
        .run(&with, &test_ctx(dir.path(), &env))
        .unwrap();
    let heads = server.heads();
    assert!(!heads.is_empty(), "no request reached the origin");
    for head in heads {
        assert!(
            head.to_ascii_lowercase().contains("x-probe: probe"),
            "{head}"
        );
    }
}

/// A file outside a Protocol's folder, with a link to it at each of `names` inside.
#[cfg(unix)]
struct PlantedLinks {
    protocol: tempfile::TempDir,
    outside: tempfile::TempDir,
    names: Vec<&'static str>,
}

#[cfg(unix)]
impl PlantedLinks {
    fn at(names: &[&'static str]) -> Self {
        let planted = PlantedLinks {
            protocol: tempfile::tempdir().unwrap(),
            outside: tempfile::tempdir().unwrap(),
            names: names.to_vec(),
        };
        std::fs::write(planted.kept(), "kept").unwrap();
        for name in names {
            let link = planted.dir().join(name);
            std::fs::create_dir_all(link.parent().unwrap()).unwrap();
            std::os::unix::fs::symlink(planted.kept(), link).unwrap();
        }
        planted
    }

    fn dir(&self) -> &Path {
        self.protocol.path()
    }

    fn kept(&self) -> PathBuf {
        self.outside.path().join("kept.txt")
    }

    /// The outside file is as it was, no link is left, and `out` is a plain file.
    fn assert_not_followed(&self, out: &str) {
        assert_eq!(std::fs::read_to_string(self.kept()).unwrap(), "kept");
        for name in &self.names {
            assert!(
                !self.dir().join(name).is_symlink(),
                "{name} is still a link"
            );
        }
        let out = std::fs::symlink_metadata(self.dir().join(out)).unwrap();
        assert!(out.is_file(), "{out:?}");
    }
}

// A transfer writes `.part` and `.arcmeta` beside its artifact, and a second Protocol
// fetching the same URL writes both from the shared cache instead.
#[cfg(all(unix, feature = "http-fetch"))]
#[test]
fn http_fetch_follows_no_link_left_beside_its_output() {
    let server = origin::Origin::start(origin::Spec::linked(OPAQUE));
    let (_store, cache) = shared_cache();
    for source in ["the origin", "the shared cache"] {
        let served = server.bytes_served();
        let planted = PlantedLinks::at(&["build/artifact.bin.part", "build/artifact.bin.arcmeta"]);
        fetch_with(planted.dir(), &server.url("/file"), Some(&cache), "").unwrap();
        planted.assert_not_followed("build/artifact.bin");
        assert_eq!(
            std::fs::read(artifact(planted.dir())).unwrap(),
            origin::PAYLOAD,
            "from {source}"
        );
        assert!(crate::ingress_meta::read(&artifact(planted.dir())).is_some());
        assert_eq!(
            server.bytes_served() > served,
            source == "the origin",
            "from {source}"
        );
    }
}

#[cfg(all(unix, feature = "http-fetch"))]
#[test]
fn a_post_follows_no_link_left_beside_its_output() {
    let (url, _requests) = answering(&reply("200 OK", "the price is 3"));
    let planted = PlantedLinks::at(&["build/artifact.bin.part", "build/artifact.bin.arcmeta"]);
    fetch_with(planted.dir(), &url, None, "method: POST\nbody: ask").unwrap();
    planted.assert_not_followed("build/artifact.bin");
    assert_eq!(
        std::fs::read_to_string(artifact(planted.dir())).unwrap(),
        "the price is 3"
    );
}

#[cfg(all(unix, feature = "http-fetch"))]
#[test]
fn html_link_discover_follows_no_link_left_beside_its_output() {
    let server = origin::Origin::start(origin::Spec::default());
    let planted = PlantedLinks::at(&["links.txt.part"]);
    let env = HashMap::new();
    let with: Value = serde_yaml::from_str(&format!(
        "url: {}\npattern: x\nout: links.txt",
        server.url("/blob")
    ))
    .unwrap();
    HtmlLinkDiscover
        .run(&with, &test_ctx(planted.dir(), &env))
        .unwrap();
    planted.assert_not_followed("links.txt");
}

// A folder at the `.part` name cannot be written, and renaming it would make it the output.
#[cfg(feature = "http-fetch")]
#[test]
fn html_link_discover_fails_when_its_part_file_cannot_be_written() {
    let server = origin::Origin::start(origin::Spec::default());
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("links.txt.part")).unwrap();
    let env = HashMap::new();
    let with: Value = serde_yaml::from_str(&format!(
        "url: {}\npattern: x\nout: links.txt",
        server.url("/blob")
    ))
    .unwrap();
    let err = HtmlLinkDiscover
        .run(&with, &test_ctx(dir.path(), &env))
        .unwrap_err()
        .to_string();
    assert!(err.contains("html_link_discover: write"), "{err}");
    assert!(!dir.path().join("links.txt").exists());
}

#[cfg(all(unix, feature = "http-fetch", feature = "opendal"))]
#[test]
fn opendal_fetch_follows_no_link_left_beside_its_output() {
    let server = origin::Origin::start(origin::Spec::default());
    let planted = PlantedLinks::at(&["out.bin.part"]);
    let env = HashMap::new();
    let with: Value =
        serde_yaml::from_str(&format!("from: {}\nto: out.bin", server.url("/blob"))).unwrap();
    OpendalFetch
        .run(&with, &test_ctx(planted.dir(), &env))
        .unwrap();
    planted.assert_not_followed("out.bin");
}

/// A zip and a tar that each hold `member`, whose content is `new`.
fn zip_and_tar_of(member: &str) -> [(&'static str, Vec<u8>); 2] {
    let zip = build_zip(&[(member, b"new")], zip::CompressionMethod::Stored);
    let mut header = tar::Header::new_gnu();
    header.set_size(3);
    header.set_mode(0o644);
    header.set_mtime(1_767_225_600);
    let mut tar = tar::Builder::new(Vec::new());
    tar.append_data(&mut header, member, &b"new"[..]).unwrap();
    [("a.zip", zip), ("a.tar", tar.into_inner().unwrap())]
}

#[test]
fn archive_extract_fails_when_a_member_or_the_dates_cannot_be_written() {
    let extract = |dir: &Path, archive: &str| {
        let with: Value = serde_yaml::from_str(&format!(
            "archive: {archive}\nmembers: [d/a.csv]\ndest: out\ndates: dates.json"
        ))
        .unwrap();
        ArchiveExtract
            .run(&with, &test_ctx(dir, &HashMap::new()))
            .unwrap_err()
            .to_string()
    };
    // What stands in the way, whether it is a folder, and the call it stops.
    for (blocked, is_folder, stopped) in [
        ("out/d", false, "mkdir"),
        ("out/d/a.csv.part", true, "create"),
        ("out/d/a.csv", true, "rename"),
        ("dates.json", true, "rename"),
    ] {
        for (archive, bytes) in zip_and_tar_of("d/a.csv") {
            let dir = tempfile::tempdir().unwrap();
            std::fs::write(dir.path().join(archive), bytes).unwrap();
            let in_the_way = dir.path().join(blocked);
            std::fs::create_dir_all(in_the_way.parent().unwrap()).unwrap();
            if is_folder {
                std::fs::create_dir(&in_the_way).unwrap();
            } else {
                std::fs::write(&in_the_way, "kept").unwrap();
            }
            let refused = extract(dir.path(), archive);
            assert!(
                refused.contains(&format!("archive_extract: {stopped} ")),
                "{archive}, {blocked}: {refused}"
            );
            assert!(
                !dir.path().join("dates.json").is_file(),
                "{archive}, {blocked}: a failed step recorded its members"
            );
        }
    }

    // A zip's directory still reads when a member's content is damaged.
    let [(archive, mut bytes), _] = zip_and_tar_of("d/a.csv");
    let content = bytes.windows(3).position(|held| held == b"new").unwrap();
    bytes[content] = b'N';
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join(archive), bytes).unwrap();
    let refused = extract(dir.path(), archive);
    assert!(refused.contains("extract 'd/a.csv'"), "{refused}");
    assert!(!dir.path().join("out/d/a.csv").exists());
}

#[cfg(unix)]
#[test]
fn archive_extract_follows_no_link_left_beside_its_outputs() {
    for (archive, bytes) in zip_and_tar_of("a.csv") {
        let planted = PlantedLinks::at(&["out/a.csv.part", "out/dates.json.part"]);
        std::fs::write(planted.dir().join(archive), bytes).unwrap();
        let env = HashMap::new();
        let with: Value = serde_yaml::from_str(&format!(
            "archive: {archive}\nmembers: [a.csv]\ndest: out\ndates: out/dates.json"
        ))
        .unwrap();
        ArchiveExtract
            .run(&with, &test_ctx(planted.dir(), &env))
            .unwrap();
        planted.assert_not_followed("out/a.csv");
        planted.assert_not_followed("out/dates.json");
        assert_eq!(
            std::fs::read_to_string(planted.dir().join("out/a.csv")).unwrap(),
            "new",
            "{archive}"
        );
    }
}

#[cfg(feature = "http-fetch")]
#[test]
fn retry_after_is_read_as_seconds_or_as_a_date() {
    let now = std::time::UNIX_EPOCH + Duration::from_secs(1_445_412_460); // 07:27:40
    let read = |v: &str| parse_retry_after(v, now).map(|d| d.as_secs());
    assert_eq!(read(" 120 "), Some(120));
    assert_eq!(read("Wed, 21 Oct 2015 07:28:00 GMT"), Some(20));
    assert_eq!(read("Wed, 21 Oct 2015 07:00:00 GMT"), Some(0), "gone by");
    for odd in [
        "",
        "-1",
        "soon",
        "Wed, 21 Okt 2015 07:28:00 GMT",
        "Wed, 21 Oct 2015",
    ] {
        assert_eq!(read(odd), None, "{odd}");
    }
}

#[cfg(feature = "http-fetch")]
#[test]
fn a_refused_request_carries_its_status_and_the_wait_it_asks_for() {
    let resp: ureq::Response = "HTTP/1.1 429 Slow\r\nRetry-After: 5\r\n\r\nslow"
        .parse()
        .unwrap();
    let e = request_failed(&ureq::Error::Status(429, resp), "said".to_string());
    let Error::SourceAnswered {
        answer, message, ..
    } = e
    else {
        panic!("{e:?}");
    };
    assert_eq!(message, "said");
    assert_eq!(answer.retry_after(), Some(Duration::from_secs(5)));
    assert!(matches!(answer, Answer::Status { code: 429, .. }));
}

#[cfg(feature = "http-fetch")]
#[test]
fn a_request_connects_within_the_time_left_and_thirty_seconds_at_most() {
    let secs = Duration::from_secs;
    assert_eq!(connect_limit(None), secs(30));
    assert_eq!(connect_limit(Some(secs(3600))), secs(30));
    assert_eq!(connect_limit(Some(secs(2))), secs(2));
}

#[cfg(feature = "http-fetch")]
#[test]
fn only_a_broken_request_at_the_time_limit_is_a_timeout() {
    let timed_out = |limit: Option<Duration>, e: Error| {
        let e = Deadline::after(limit).explain(e);
        matches!(e, Error::StepTimeout { .. })
    };
    let broken = || fetch_failed("connection reset".to_string());
    assert!(timed_out(Some(Duration::ZERO), broken()));
    assert!(!timed_out(Some(Duration::from_secs(3600)), broken()));
    assert!(!timed_out(None, broken()));
    let refused = source_answered(Answer::Missing, "gone".to_string());
    assert!(!timed_out(Some(Duration::ZERO), refused));
}

// Each fetch writes one file, and it is a name inside the Protocol's folder.
#[test]
fn opendal_fetch_and_every_other_fetch_refuse_a_destination_outside_the_protocol() {
    let outside = tempfile::tempdir().unwrap();
    let absolute = outside.path().join("a.csv").display().to_string();
    for dest in [absolute.as_str(), "../a.csv", "build/../../a.csv", ""] {
        let links = format!("url: http://127.0.0.1:9/a\npattern: a\nout: {dest:?}");
        let mut fetches = fetches_to("http://127.0.0.1:9/a", dest);
        fetches.push((&HtmlLinkDiscover, serde_yaml::from_str(&links).unwrap()));
        for (op, with) in fetches {
            let refused = match op.assets(&with) {
                Err(e) => e.to_string(),
                Ok(_) => panic!("{} took {dest:?}", op.name()),
            };
            assert!(
                refused.contains("a file inside the Protocol's folder"),
                "{}: {refused}",
                op.name()
            );
        }
    }
}

/// Whether this build can run `op`: `opendal_fetch` needs its own feature.
#[cfg(feature = "http-fetch")]
fn can_run(op: &dyn Operator) -> bool {
    op.name() != "opendal_fetch" || cfg!(feature = "opendal")
}

/// The three fetches, each keeping what `url` serves in `dest`.
fn fetches_to(url: &str, dest: &str) -> Vec<(&'static dyn Operator, Value)> {
    let with = |yaml: String| serde_yaml::from_str::<Value>(&yaml).unwrap();
    vec![
        (&HttpFetch, with(format!("url: {url}\nout: {dest:?}"))),
        (&OpendalFetch, with(format!("from: {url}\nto: {dest:?}"))),
        (
            &Dlt,
            with(format!(
                "source: {{ client: {{ base_url: '{url}' }}, resources: [a] }}\nout: {dest:?}"
            )),
        ),
    ]
}

// People link `build` to a larger drive, so a linked folder is followed.
#[cfg(all(unix, feature = "http-fetch"))]
#[test]
fn an_http_or_opendal_fetch_writes_through_a_linked_folder() {
    let server = origin::Origin::start(origin::Spec::default());
    let drive = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    std::os::unix::fs::symlink(drive.path(), dir.path().join("build")).unwrap();
    let env = HashMap::new();
    for (op, with) in fetches_to(&server.url("/blob"), "./build/new/a.csv")
        .into_iter()
        .filter(|(op, _)| op.name() != "dlt" && can_run(*op))
    {
        op.run(&with, &test_ctx(dir.path(), &env)).unwrap();
        let landed = drive.path().join("new/a.csv");
        assert!(landed.is_file(), "{}", op.name());
        std::fs::remove_file(landed).unwrap();
    }
    assert!(dir.path().join("build").is_symlink());
}

/// An origin that promises more bytes than it sends.
#[cfg(any(feature = "http-fetch", feature = "opendal"))]
const CUT_SHORT: &str = "HTTP/1.1 200 OK\r\nContent-Length: 100\r\nConnection: close\r\n\r\nhalf";

#[cfg(feature = "http-fetch")]
#[test]
fn a_failed_http_or_opendal_fetch_keeps_a_last_good_file_named_part() {
    let (cut_short, _requests) = answering(CUT_SHORT);
    let dir = tempfile::tempdir().unwrap();
    let env = HashMap::new();
    let kept = dir.path().join("a.part");
    // `http_fetch` makes its unfinished file once an answer has come, and `opendal_fetch`
    // before it asks. Both fail on a reply cut short without disturbing an existing file.
    for (op, with) in fetches_to(&cut_short, "a.part")
        .into_iter()
        .filter(|(op, _)| op.name() != "dlt" && can_run(*op))
    {
        std::fs::write(&kept, "the last good copy").unwrap();
        assert!(
            op.run(&with, &test_ctx(dir.path(), &env)).is_err(),
            "{}",
            op.name()
        );
        assert_eq!(
            std::fs::read_to_string(&kept).ok().as_deref(),
            Some("the last good copy"),
            "{}",
            op.name()
        );
        assert!(!dir.path().join("a.part.part").exists(), "{}", op.name());
    }
}

/// An origin that answers `HEAD` with `405` and each `GET` with the next raw HTTP reply in
/// `replies` (repeating the last once the list is spent).
#[cfg(feature = "opendal")]
fn answering_gets(replies: &[&str]) -> (String, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
    use std::io::{BufRead, BufReader, Write};

    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/file", listener.local_addr().unwrap());
    let requests = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let heard = requests.clone();
    let replies: Vec<String> = replies.iter().map(|r| (*r).to_string()).collect();
    std::thread::spawn(move || {
        let mut get_index = 0usize;
        for mut stream in listener.incoming().flatten() {
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut request = String::new();
            while reader.read_line(&mut request).is_ok_and(|n| n > 2) {}
            if request.starts_with("HEAD ") {
                let _ = stream.write_all(
                    b"HTTP/1.1 405 Method Not Allowed\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                );
                continue;
            }
            heard.lock().unwrap().push(request);
            let answer = &replies[get_index.min(replies.len() - 1)];
            get_index += 1;
            let _ = stream.write_all(answer.as_bytes());
        }
    });
    (url, requests)
}

#[cfg(feature = "opendal")]
#[test]
fn opendal_fetch_refuses_a_200_reply_to_a_ranged_retry() {
    let half = "HTTP/1.1 200 OK\r\nContent-Length: 10\r\nConnection: close\r\n\r\nabcde";
    let full = "HTTP/1.1 200 OK\r\nContent-Length: 10\r\nConnection: close\r\n\r\nabcdefghij";
    let (url, requests) = answering_gets(&[half, full]);
    let dir = tempfile::tempdir().unwrap();
    let env = HashMap::new();
    let with: Value = serde_yaml::from_str(&format!("from: {url}\nto: out.bin")).unwrap();

    let result = OpendalFetch.run(&with, &test_ctx(dir.path(), &env));
    let out = dir.path().join("out.bin");
    assert!(
        result.is_err(),
        "expected error, got Ok with file {:?}",
        std::fs::read_to_string(&out).ok()
    );
    assert!(!out.exists(), "must not write a corrupted file");
    assert!(!dir.path().join("out.bin.part").exists());
    let seen = requests.lock().unwrap();
    assert_eq!(seen.len(), 2, "expected initial GET plus one ranged retry");
    assert!(
        seen[1].to_ascii_lowercase().contains("range: bytes=5-"),
        "{}",
        seen[1]
    );
}

#[cfg(feature = "opendal")]
#[test]
fn opendal_fetch_stops_when_a_server_always_cuts_short_and_ignores_ranges() {
    let (url, requests) = answering_gets(&[CUT_SHORT]);
    let dir = tempfile::tempdir().unwrap();
    let env = HashMap::new();
    let with: Value = serde_yaml::from_str(&format!("from: {url}\nto: out.bin")).unwrap();

    let err = OpendalFetch
        .run(&with, &test_ctx(dir.path(), &env))
        .expect_err("cut-short server ignoring Range must fail instead of looping")
        .to_string();
    assert!(err.contains("200 OK"), "{err}");
    assert!(!dir.path().join("out.bin").exists());
    assert!(!dir.path().join("out.bin.part").exists());
    let seen = requests.lock().unwrap();
    assert_eq!(
        seen.len(),
        2,
        "expected initial GET plus one refused ranged retry, got {}",
        seen.len()
    );
    assert!(
        seen[1].to_ascii_lowercase().contains("range: bytes=4-"),
        "{}",
        seen[1]
    );
}

#[cfg(feature = "opendal")]
#[test]
fn opendal_fetch_resumes_a_cut_short_reply_only_with_a_matching_206_content_range() {
    let half = "HTTP/1.1 200 OK\r\nContent-Length: 10\r\nConnection: close\r\n\r\nabcde";
    let rest_ok = "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 5-9/10\r\nContent-Length: 5\r\nConnection: close\r\n\r\nfghij";
    let rest_wrong_start = "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-9/10\r\nContent-Length: 10\r\nConnection: close\r\n\r\nabcdefghij";
    let rest_no_header =
        "HTTP/1.1 206 Partial Content\r\nContent-Length: 5\r\nConnection: close\r\n\r\nfghij";

    let env = HashMap::new();

    // Matching 206 Content-Range resumes cleanly and writes the exact file.
    let (url, requests) = answering_gets(&[half, rest_ok]);
    let dir = tempfile::tempdir().unwrap();
    let with: Value = serde_yaml::from_str(&format!("from: {url}\nto: out.bin")).unwrap();
    OpendalFetch
        .run(&with, &test_ctx(dir.path(), &env))
        .unwrap();
    assert_eq!(
        std::fs::read_to_string(dir.path().join("out.bin")).unwrap(),
        "abcdefghij"
    );
    assert_eq!(requests.lock().unwrap().len(), 2);

    // A 206 with a mismatched start offset or no Content-Range is refused.
    for (label, bad_rest) in [
        ("wrong start", rest_wrong_start),
        ("missing Content-Range", rest_no_header),
    ] {
        let (url, requests) = answering_gets(&[half, bad_rest]);
        let dir = tempfile::tempdir().unwrap();
        let with: Value = serde_yaml::from_str(&format!("from: {url}\nto: out.bin")).unwrap();
        let err = OpendalFetch
            .run(&with, &test_ctx(dir.path(), &env))
            .expect_err(label)
            .to_string();
        assert!(err.contains("Content-Range"), "{label}: {err}");
        assert!(!dir.path().join("out.bin").exists(), "{label}");
        assert!(!dir.path().join("out.bin.part").exists(), "{label}");
        assert_eq!(requests.lock().unwrap().len(), 2, "{label}");
    }
}
