//! Compiled file-writing operators and fetches refuse to overwrite a Protocol's spec or
//! version log (directly, in a nested Protocol, or through a symbolic link), while
//! continuing to allow a linked output folder such as `build` on another drive.

use super::*;

#[cfg(any(feature = "http-fetch", feature = "opendal"))]
fn counting_http_server(
    body: &'static str,
) -> (String, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
    use std::io::{BufRead, BufReader, Write};
    use std::sync::atomic::{AtomicUsize, Ordering};

    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/item", listener.local_addr().unwrap());
    let hits = std::sync::Arc::new(AtomicUsize::new(0));
    let seen = hits.clone();
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            seen.fetch_add(1, Ordering::SeqCst);
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut head = String::new();
            while reader.read_line(&mut head).is_ok_and(|n| n > 2) {}
            let reply = if head.starts_with("HEAD ") {
                "HTTP/1.1 405 Method Not Allowed\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    .to_string()
            } else {
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                )
            };
            let _ = stream.write_all(reply.as_bytes());
        }
    });
    (url, hits)
}

#[test]
fn compiled_operators_refuse_protected_spec_and_version_log() {
    let protocol = tempfile::tempdir().unwrap();
    let spec = protocol.path().join("arcform.yaml");
    let log = protocol.path().join("protocol-versions.jsonl");
    let old_log = protocol.path().join("arcform-log.txt");
    std::fs::write(&spec, "name: p\n").unwrap();
    std::fs::write(&log, "{\"v\":1}\n").unwrap();
    std::fs::write(&old_log, "v1\n").unwrap();
    let env = HashMap::new();
    let ctx = test_ctx(protocol.path(), &env);

    #[allow(unused_mut)]
    let mut cases: Vec<(&str, &str, &str, &str)> = vec![
        (
            "parquet_export",
            "dest",
            "input: t\ndest: arcform.yaml",
            "arcform.yaml",
        ),
        (
            "parquet_export",
            "dest",
            "input: t\ndest: new/arcform.yaml",
            "arcform.yaml",
        ),
        (
            "parquet_export",
            "descriptor_out",
            "input: t\ndest: new/out.parquet\ndescriptor: d.json\ndescriptor_out: protocol-versions.jsonl",
            "protocol-versions.jsonl",
        ),
        (
            "datapackage_describe",
            "out",
            "parquet: in.parquet\noverrides: ov.json\nout: arcform.yaml",
            "arcform.yaml",
        ),
        (
            "datapackage_describe",
            "out",
            "parquet: in.parquet\noverrides: ov.json\nout: new/arcform-log.txt",
            "arcform-log.txt",
        ),
        (
            "model_store",
            "store",
            "table: m\nstore: arcform.yaml",
            "arcform.yaml",
        ),
        (
            "model_store",
            "store",
            "table: m\nstore: new/arcform.yaml",
            "arcform.yaml",
        ),
        (
            "archive_extract",
            "dest",
            "archive: a.zip\nmembers: [x.csv]\ndest: arcform.yaml",
            "arcform.yaml",
        ),
        (
            "archive_extract",
            "dates",
            "archive: a.zip\nmembers: [x.csv]\ndest: new/out\ndates: arcform.yaml",
            "arcform.yaml",
        ),
        (
            "run_protocol",
            "outputs",
            "protocol: ./child\noutputs:\n  build/out.parquet: arcform.yaml",
            "arcform.yaml",
        ),
        (
            "run_protocol",
            "outputs",
            "protocol: ./child\noutputs:\n  build/out.parquet: new/protocol-versions.jsonl",
            "protocol-versions.jsonl",
        ),
        (
            "ducklake_publish",
            "catalog",
            "file: in.parquet\ncatalog: arcform.yaml\ntable: t",
            "arcform.yaml",
        ),
        (
            "ducklake_publish",
            "catalog",
            "file: in.parquet\ncatalog: ducklake:new/arcform.yaml\ntable: t",
            "arcform.yaml",
        ),
        (
            "ducklake_publish",
            "catalog",
            "file: in.parquet\ncatalog: sqlite:new/arcform.yaml\ntable: t",
            "arcform.yaml",
        ),
        (
            "ducklake_publish",
            "catalog",
            "file: in.parquet\ncatalog: ducklake:sqlite:new/arcform.yaml\ntable: t",
            "arcform.yaml",
        ),
        (
            "ducklake_publish",
            "catalog",
            "file: in.parquet\ncatalog: DUCKLAKE:DUCKDB:new/protocol-versions.jsonl\ntable: t",
            "protocol-versions.jsonl",
        ),
        (
            "ducklake_publish",
            "data_path",
            "file: in.parquet\ncatalog: postgres:dbname=lake\ndata_path: protocol-versions.jsonl\ntable: t",
            "protocol-versions.jsonl",
        ),
    ];

    #[cfg(feature = "http-fetch")]
    cases.extend([
        (
            "http_fetch",
            "out",
            "url: https://example.invalid/a.csv\nout: arcform.yaml",
            "arcform.yaml",
        ),
        (
            "http_fetch",
            "out",
            "url: https://example.invalid/a.csv\nout: new/protocol-versions.jsonl",
            "protocol-versions.jsonl",
        ),
        (
            "html_link_discover",
            "out",
            "url: https://example.invalid/\npattern: '.*'\nout: new/arcform.yaml",
            "arcform.yaml",
        ),
        (
            "lake_descriptor",
            "out",
            "catalog: lake/open.ducklake\ntable: demo.t\nout: arcform.yaml",
            "arcform.yaml",
        ),
        (
            "lake_descriptor",
            "all",
            "catalog: lake/open.ducklake\nall: new/protocol-versions.jsonl",
            "protocol-versions.jsonl",
        ),
        (
            "ducklake_write",
            "local_catalog",
            "public_base: https://lake.example/\ncatalog: catalog/t.ducklake\ndata_path: lake/\n\
             local_catalog: new/arcform.yaml\ntables:\n  - table: demo.codes\n    \
             from: data/codes.parquet\n    descriptor: codes.json\ncredential:\n  type: r2\n  \
             bucket: b\n  env: { key_id: K, secret: S, account_id: A }",
            "arcform.yaml",
        ),
    ]);

    #[cfg(feature = "opendal")]
    cases.extend([
        (
            "opendal_fetch",
            "to",
            "from: s3://bucket/a.parquet\nto: new/arcform.yaml",
            "arcform.yaml",
        ),
        (
            "opendal_list",
            "to",
            "from: s3://bucket/raw/\nto: new/protocol-versions.jsonl",
            "protocol-versions.jsonl",
        ),
    ]);

    for (op, key, with, expected_own) in cases {
        let with: Value = serde_yaml::from_str(with).unwrap();
        let err = resolve(op).unwrap().run(&with, &ctx).unwrap_err();
        let err = err.to_string();
        assert!(
            err.contains(&format!("{op}: `{key}: ")),
            "{op} ({key}): {err}"
        );
        assert!(
            err.contains(&format!("is a Protocol's {expected_own}")),
            "{op} ({key}): {err}"
        );
        assert_eq!(std::fs::read_to_string(&spec).unwrap(), "name: p\n");
        assert_eq!(std::fs::read_to_string(&log).unwrap(), "{\"v\":1}\n");
        assert_eq!(std::fs::read_to_string(&old_log).unwrap(), "v1\n");
        assert!(
            !protocol.path().join("new").exists(),
            "{op} created `new/` before refusing"
        );
    }
}

#[cfg(feature = "http-fetch")]
#[test]
fn fetches_refuse_protected_writes_before_creating_folders_or_sending_requests() {
    use std::sync::atomic::Ordering;

    let (url, hits) = counting_http_server("<a href='/a.csv'>a</a>");
    let protocol = tempfile::tempdir().unwrap();
    std::fs::write(protocol.path().join("arcform.yaml"), "name: p\n").unwrap();
    let env = HashMap::new();
    let ctx = test_ctx(protocol.path(), &env);

    let hf: Value = serde_yaml::from_str(&format!("url: {url}\nout: new/arcform.yaml")).unwrap();
    let err = resolve("http_fetch")
        .unwrap()
        .run(&hf, &ctx)
        .unwrap_err()
        .to_string();
    assert!(err.contains("is a Protocol's arcform.yaml"), "{err}");

    let hld: Value =
        serde_yaml::from_str(&format!("url: {url}\npattern: '.*'\nout: new/arcform.yaml")).unwrap();
    let err = resolve("html_link_discover")
        .unwrap()
        .run(&hld, &ctx)
        .unwrap_err()
        .to_string();
    assert!(err.contains("is a Protocol's arcform.yaml"), "{err}");

    #[cfg(feature = "opendal")]
    {
        let of: Value =
            serde_yaml::from_str(&format!("from: {url}\nto: new/arcform.yaml")).unwrap();
        let err = resolve("opendal_fetch")
            .unwrap()
            .run(&of, &ctx)
            .unwrap_err()
            .to_string();
        assert!(err.contains("is a Protocol's arcform.yaml"), "{err}");
    }

    assert!(!protocol.path().join("new").exists());
    assert_eq!(
        hits.load(Ordering::SeqCst),
        0,
        "fetch contacted the server before refusing a protected destination"
    );
}

#[cfg(unix)]
#[test]
fn compiled_operators_refuse_symlinked_spec_and_sidecar_targets() {
    use std::os::unix::fs::symlink;

    let protocol = tempfile::tempdir().unwrap();
    let dir = protocol.path();
    std::fs::create_dir_all(dir.join("build")).unwrap();
    std::fs::create_dir_all(dir.join("nested")).unwrap();
    std::fs::create_dir_all(dir.join("sidecar_proto")).unwrap();

    // `arcform.yaml` links to `build/target.dat`.
    symlink("build/target.dat", dir.join("arcform.yaml")).unwrap();
    // Nested specs / logs link to archive, Stata, and sidecar paths.
    symlink("../build/pack.zip", dir.join("nested/arcform.yaml")).unwrap();
    symlink(
        "../build/out.dta",
        dir.join("nested/protocol-versions.jsonl"),
    )
    .unwrap();
    symlink(
        "../build/sidecar_target.csv.arcmeta",
        dir.join("sidecar_proto/arcform.yaml"),
    )
    .unwrap();

    let env = HashMap::new();
    let ctx = test_ctx(dir, &env);

    #[allow(unused_mut)]
    let mut cases: Vec<(&str, &str, &str)> = vec![
        (
            "parquet_export",
            "input: t\ndest: build/target.dat",
            "arcform.yaml",
        ),
        (
            "parquet_export",
            "input: t\ndest: build/ok.parquet\ndescriptor: d.json\ndescriptor_out: build/target.dat",
            "arcform.yaml",
        ),
        (
            "datapackage_describe",
            "parquet: in.parquet\noverrides: ov.json\nout: build/target.dat",
            "arcform.yaml",
        ),
        (
            "model_store",
            "table: m\nstore: build/target.dat",
            "arcform.yaml",
        ),
        (
            "archive_create",
            "files: [in.csv]\ndest: build/pack.zip",
            "arcform.yaml",
        ),
        (
            "run_protocol",
            "protocol: ./child\noutputs:\n  build/a.parquet: build/target.dat",
            "arcform.yaml",
        ),
        (
            "run_protocol",
            "protocol: ./child\noutputs:\n  build/dir/: nested/",
            "arcform.yaml",
        ),
        (
            "ducklake_publish",
            "file: in.parquet\ncatalog: build/target.dat\ntable: t",
            "arcform.yaml",
        ),
        (
            "ducklake_publish",
            "file: in.parquet\ncatalog: sqlite:build/target.dat\ntable: t",
            "arcform.yaml",
        ),
        (
            "ducklake_publish",
            "file: in.parquet\ncatalog: DUCKLAKE:DUCKDB:build/target.dat\ntable: t",
            "arcform.yaml",
        ),
    ];

    #[cfg(feature = "file-writers")]
    cases.push((
        "stata_write",
        "input: t\ndest: build/out.dta",
        "protocol-versions.jsonl",
    ));

    #[cfg(feature = "http-fetch")]
    cases.extend([
        (
            "http_fetch",
            "url: https://example.invalid/a\nout: build/target.dat",
            "arcform.yaml",
        ),
        (
            "http_fetch",
            "url: https://example.invalid/a\nout: build/sidecar_target.csv",
            "arcform.yaml",
        ),
        (
            "html_link_discover",
            "url: https://example.invalid/\npattern: '.*'\nout: build/target.dat",
            "arcform.yaml",
        ),
        (
            "lake_descriptor",
            "catalog: lake/open.ducklake\ntable: demo.t\nout: build/target.dat",
            "arcform.yaml",
        ),
        (
            "ducklake_write",
            "public_base: https://lake.example/\ncatalog: catalog/t.ducklake\ndata_path: lake/\n\
             local_catalog: build/target.dat\ntables:\n  - table: demo.codes\n    \
             from: data/codes.parquet\n    descriptor: codes.json\ncredential:\n  type: r2\n  \
             bucket: b\n  env: { key_id: K, secret: S, account_id: A }",
            "arcform.yaml",
        ),
    ]);

    #[cfg(feature = "opendal")]
    cases.extend([
        (
            "opendal_fetch",
            "from: s3://bucket/a\nto: build/target.dat",
            "arcform.yaml",
        ),
        (
            "opendal_fetch",
            "from: s3://bucket/a\nto: build/sidecar_target.csv",
            "arcform.yaml",
        ),
        (
            "opendal_list",
            "from: s3://bucket/raw/\nto: build/target.dat",
            "arcform.yaml",
        ),
    ]);

    for (op, with, expected_own) in cases {
        let with: Value = serde_yaml::from_str(with).unwrap();
        let err = resolve(op)
            .unwrap()
            .run(&with, &ctx)
            .expect_err(&format!("{op} should refuse symlinked {expected_own}"))
            .to_string();
        assert!(
            err.contains(&format!("Protocol's {expected_own}")),
            "{op}: {err}"
        );
    }
}

#[test]
fn archive_extract_refuses_zip_and_tar_members_targeting_protected_files() {
    use std::io::Write;

    let protocol = tempfile::tempdir().unwrap();
    let dir = protocol.path();
    std::fs::write(dir.join("arcform.yaml"), "name: p\n").unwrap();
    let env = HashMap::new();
    let ctx = test_ctx(dir, &env);

    // 1. Zip holding a benign member plus `sub/arcform.yaml`.
    let zip_path = dir.join("bad.zip");
    {
        let file = std::fs::File::create(&zip_path).unwrap();
        let mut zip = zip::ZipWriter::new(file);
        let opts = zip::write::SimpleFileOptions::default();
        zip.start_file("ok.tsv", opts).unwrap();
        zip.write_all(b"ok\n").unwrap();
        zip.start_file("sub/arcform.yaml", opts).unwrap();
        zip.write_all(b"name: hijacked\n").unwrap();
        zip.finish().unwrap();
    }
    let with: Value =
        serde_yaml::from_str("archive: bad.zip\npattern: '.*'\ndest: new_zip_out").unwrap();
    let err = resolve("archive_extract")
        .unwrap()
        .run(&with, &ctx)
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("would write to a Protocol's arcform.yaml"),
        "{err}"
    );
    assert!(
        !dir.join("new_zip_out").exists(),
        "zip extraction created dest before refusing a protected member"
    );

    // 2. Tar holding a benign member plus `protocol-versions.jsonl`.
    let tar_path = dir.join("bad.tar");
    {
        let mut tar = tar::Builder::new(Vec::new());
        for (name, bytes) in [
            ("ok.tsv", &b"ok\n"[..]),
            ("protocol-versions.jsonl", &b"{}\n"[..]),
        ] {
            let mut header = tar::Header::new_gnu();
            header.set_size(bytes.len() as u64);
            header.set_mode(0o644);
            tar.append_data(&mut header, name, bytes).unwrap();
        }
        std::fs::write(&tar_path, tar.into_inner().unwrap()).unwrap();
    }
    let with: Value =
        serde_yaml::from_str("archive: bad.tar\npattern: '.*'\ndest: new_tar_out").unwrap();
    let err = resolve("archive_extract")
        .unwrap()
        .run(&with, &ctx)
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("would write to a Protocol's protocol-versions.jsonl"),
        "{err}"
    );
    assert!(
        !dir.join("new_tar_out").exists(),
        "tar extraction created dest before refusing a protected member"
    );

    // 3. Zip member landing on a file that `arcform.yaml` links to.
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;

        let link_proto = tempfile::tempdir().unwrap();
        let ldir = link_proto.path();
        std::fs::create_dir_all(ldir.join("out")).unwrap();
        symlink("out/target.tsv", ldir.join("arcform.yaml")).unwrap();
        let zpath = ldir.join("link.zip");
        {
            let file = std::fs::File::create(&zpath).unwrap();
            let mut zip = zip::ZipWriter::new(file);
            let opts = zip::write::SimpleFileOptions::default();
            zip.start_file("target.tsv", opts).unwrap();
            zip.write_all(b"hijacked\n").unwrap();
            zip.finish().unwrap();
        }
        let lctx = test_ctx(ldir, &env);
        let with: Value =
            serde_yaml::from_str("archive: link.zip\nmembers: [target.tsv]\ndest: out").unwrap();
        let err = resolve("archive_extract")
            .unwrap()
            .run(&with, &lctx)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("would write to a Protocol's arcform.yaml"),
            "{err}"
        );
        assert!(!ldir.join("out/target.tsv").exists());
    }
}

#[cfg(unix)]
#[test]
fn fetches_and_compiled_writers_still_follow_symlinked_output_folders() {
    use std::io::Write;
    use std::os::unix::fs::symlink;

    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("protocol");
    let drive = root.path().join("external_drive");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::create_dir_all(&drive).unwrap();
    std::fs::write(dir.join("arcform.yaml"), "name: p\n").unwrap();
    symlink(&drive, dir.join("build")).unwrap();

    let db_path = dir.join("state.duckdb");
    {
        let conn = crate::scratch_duckdb::open(&db_path).unwrap();
        conn.execute_batch("CREATE TABLE items AS SELECT 1 AS id, 'ok' AS label;")
            .unwrap();
    }
    let env = HashMap::new();
    let mut ctx = test_ctx(&dir, &env);
    ctx.db_path = &db_path;

    // 1. `parquet_export` writes through linked `build/`.
    let pe: Value = serde_yaml::from_str("input: items\ndest: build/out.parquet").unwrap();
    resolve("parquet_export").unwrap().run(&pe, &ctx).unwrap();
    assert!(drive.join("out.parquet").is_file());

    // 2. `archive_extract` unpacks into linked `build/`.
    let zip_path = dir.join("ok.zip");
    {
        let file = std::fs::File::create(&zip_path).unwrap();
        let mut zip = zip::ZipWriter::new(file);
        zip.start_file("hello.txt", zip::write::SimpleFileOptions::default())
            .unwrap();
        zip.write_all(b"hi\n").unwrap();
        zip.finish().unwrap();
    }
    let ae: Value =
        serde_yaml::from_str("archive: ok.zip\nmembers: [hello.txt]\ndest: build/unpacked")
            .unwrap();
    resolve("archive_extract").unwrap().run(&ae, &ctx).unwrap();
    assert_eq!(
        std::fs::read_to_string(drive.join("unpacked/hello.txt")).unwrap(),
        "hi\n"
    );

    // 3. `http_fetch` and `html_link_discover` write through linked `build/`, and still
    //    refuse `build/arcform.yaml`.
    #[cfg(feature = "http-fetch")]
    {
        let (url, _) = counting_http_server("<a href='/data.csv'>data</a>");
        let hf: Value = serde_yaml::from_str(&format!("url: {url}\nout: build/data.html")).unwrap();
        resolve("http_fetch").unwrap().run(&hf, &ctx).unwrap();
        assert_eq!(
            std::fs::read_to_string(drive.join("data.html")).unwrap(),
            "<a href='/data.csv'>data</a>"
        );

        let hld: Value = serde_yaml::from_str(&format!(
            "url: {url}\npattern: 'data\\.csv'\nout: build/urls.txt"
        ))
        .unwrap();
        resolve("html_link_discover")
            .unwrap()
            .run(&hld, &ctx)
            .unwrap();
        assert!(
            std::fs::read_to_string(drive.join("urls.txt"))
                .unwrap()
                .contains("/data.csv")
        );

        let bad_hf: Value =
            serde_yaml::from_str(&format!("url: {url}\nout: build/arcform.yaml")).unwrap();
        let err = resolve("http_fetch")
            .unwrap()
            .run(&bad_hf, &ctx)
            .unwrap_err()
            .to_string();
        assert!(err.contains("is a Protocol's arcform.yaml"), "{err}");
        assert!(!drive.join("arcform.yaml").exists());
    }

    // 4. `opendal_fetch` writes through linked `build/`.
    #[cfg(feature = "opendal")]
    {
        let (url, _) = counting_http_server("col\n1\n");
        let of: Value =
            serde_yaml::from_str(&format!("from: {url}\nto: build/opendal.csv")).unwrap();
        resolve("opendal_fetch").unwrap().run(&of, &ctx).unwrap();
        assert_eq!(
            std::fs::read_to_string(drive.join("opendal.csv")).unwrap(),
            "col\n1\n"
        );
    }
}

#[cfg(feature = "http-fetch")]
#[test]
fn ducklake_write_local_fallback_refuses_protected_copies_and_extra_files() {
    let protocol = tempfile::tempdir().unwrap();
    let dir = protocol.path();
    let spec = dir.join("arcform.yaml");
    std::fs::write(&spec, "name: p\n").unwrap();
    std::fs::create_dir_all(dir.join("data/dir")).unwrap();
    std::fs::write(dir.join("data/a.txt"), "hi\n").unwrap();
    std::fs::write(dir.join("data/dir/arcform.yaml"), "hijacked\n").unwrap();

    // Unset credentials so `ducklake_write` takes the local fallback path.
    let env = HashMap::new();
    let ctx = test_ctx(dir, &env);

    // 1. `readable_copy: arcform.yaml` beside `local_catalog: test.ducklake` (folder = dir).
    let with: Value = serde_yaml::from_str(
        "public_base: https://lake.example/\ncatalog: catalog/t.ducklake\ndata_path: lake/\n\
         local_catalog: test.ducklake\ntables:\n  - table: demo.codes\n    \
         from: data/codes.parquet\n    descriptor: codes.json\n    readable_copy: arcform.yaml\n\
         credential:\n  type: r2\n  bucket: b\n  \
         env: { key_id: ARC_TEST_UNSET_K, secret: ARC_TEST_UNSET_S, account_id: ARC_TEST_UNSET_A }",
    )
    .unwrap();
    let err = resolve("ducklake_write")
        .unwrap()
        .run(&with, &ctx)
        .unwrap_err()
        .to_string();
    assert!(err.contains("is a Protocol's arcform.yaml"), "{err}");

    // 2. `files[].to: arcform.yaml` beside `local_catalog: test.ducklake`.
    let with: Value = serde_yaml::from_str(
        "public_base: https://lake.example/\ncatalog: catalog/t.ducklake\ndata_path: lake/\n\
         local_catalog: test.ducklake\ntables:\n  - table: demo.codes\n    \
         from: data/codes.parquet\n    descriptor: codes.json\n\
         files:\n  - from: data/a.txt\n    to: arcform.yaml\n\
         credential:\n  type: r2\n  bucket: b\n  \
         env: { key_id: ARC_TEST_UNSET_K, secret: ARC_TEST_UNSET_S, account_id: ARC_TEST_UNSET_A }",
    )
    .unwrap();
    let err = resolve("ducklake_write")
        .unwrap()
        .run(&with, &ctx)
        .unwrap_err()
        .to_string();
    assert!(err.contains("is a Protocol's arcform.yaml"), "{err}");

    // 3. Expanded directory `files` containing a nested `arcform.yaml` under `build/`.
    let with: Value = serde_yaml::from_str(
        "public_base: https://lake.example/\ncatalog: catalog/t.ducklake\ndata_path: lake/\n\
         local_catalog: new_lake/test.ducklake\ntables:\n  - table: demo.codes\n    \
         from: data/codes.parquet\n    descriptor: codes.json\n\
         files:\n  - from: data/dir/\n    to: sub/\n\
         credential:\n  type: r2\n  bucket: b\n  \
         env: { key_id: ARC_TEST_UNSET_K, secret: ARC_TEST_UNSET_S, account_id: ARC_TEST_UNSET_A }",
    )
    .unwrap();
    let err = resolve("ducklake_write")
        .unwrap()
        .run(&with, &ctx)
        .unwrap_err()
        .to_string();
    assert!(err.contains("is a Protocol's arcform.yaml"), "{err}");
    assert!(!dir.join("new_lake").exists());

    // 4. Symlinked spec pointing at a `readable_copy` target under `local_catalog`'s folder.
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;

        let link_dir = tempfile::tempdir().unwrap();
        let ldir = link_dir.path();
        symlink("build/demo/codes.parquet", ldir.join("arcform.yaml")).unwrap();
        let lctx = test_ctx(ldir, &env);
        let with: Value = serde_yaml::from_str(
            "public_base: https://lake.example/\ncatalog: catalog/t.ducklake\ndata_path: lake/\n\
             local_catalog: build/test.ducklake\ntables:\n  - table: demo.codes\n    \
             from: data/codes.parquet\n    descriptor: codes.json\n    \
             readable_copy: demo/codes.parquet\n\
             credential:\n  type: r2\n  bucket: b\n  \
             env: { key_id: ARC_TEST_UNSET_K, secret: ARC_TEST_UNSET_S, account_id: ARC_TEST_UNSET_A }",
        )
        .unwrap();
        let err = resolve("ducklake_write")
            .unwrap()
            .run(&with, &lctx)
            .unwrap_err()
            .to_string();
        assert!(err.contains("is a Protocol's arcform.yaml"), "{err}");
        assert!(!ldir.join("build").exists());
    }

    assert_eq!(std::fs::read_to_string(&spec).unwrap(), "name: p\n");
}

#[cfg(unix)]
#[test]
fn run_protocol_and_archive_extract_and_model_store_refuse_directory_and_inner_protected_targets() {
    use std::io::Write;
    use std::os::unix::fs::symlink;

    let protocol = tempfile::tempdir().unwrap();
    let dir = protocol.path();
    std::fs::create_dir_all(dir.join("nested")).unwrap();
    std::fs::create_dir_all(dir.join("out")).unwrap();
    std::fs::create_dir_all(dir.join("clean_out")).unwrap();
    std::fs::write(dir.join("nested/arcform.yaml"), "name: nested\n").unwrap();
    std::fs::write(dir.join("out/spec.yaml"), "name: root\n").unwrap();
    std::fs::write(dir.join("clean_out/stale.tsv"), "old\n").unwrap();
    symlink("out/spec.yaml", dir.join("arcform.yaml")).unwrap();

    let env = HashMap::new();
    let ctx = test_ctx(dir, &env);

    // 1. `run_protocol` file output (no trailing `/`) targeting an existing directory holding
    //    a nested spec, or holding the target of a protected symlink.
    for (dest, label) in [
        ("nested", "file output over nested Protocol dir"),
        ("out", "file output over symlink target dir"),
        ("out/", "dir output over symlink target dir"),
    ] {
        let with: Value = serde_yaml::from_str(&format!(
            "protocol: ./child\noutputs:\n  build/out.parquet: {dest}"
        ))
        .unwrap();
        let err = resolve("run_protocol")
            .unwrap()
            .run(&with, &ctx)
            .expect_err(label)
            .to_string();
        assert!(
            err.contains("holds a Protocol's arcform.yaml"),
            "{label}: {err}"
        );
    }

    // 2. `archive_extract` with `remove_stale: true` refuses clearing a folder holding a
    //    nested spec or a symlinked spec target, while still clearing an ordinary folder.
    let zip_path = dir.join("ok.zip");
    {
        let file = std::fs::File::create(&zip_path).unwrap();
        let mut zip = zip::ZipWriter::new(file);
        zip.start_file("ok.tsv", zip::write::SimpleFileOptions::default())
            .unwrap();
        zip.write_all(b"fresh\n").unwrap();
        zip.finish().unwrap();
    }
    for (dest, kept) in [
        ("nested", dir.join("nested/arcform.yaml")),
        ("out", dir.join("out/spec.yaml")),
    ] {
        let with: Value = serde_yaml::from_str(&format!(
            "archive: ok.zip\nmembers: [ok.tsv]\ndest: {dest}\nremove_stale: true"
        ))
        .unwrap();
        let err = resolve("archive_extract")
            .unwrap()
            .run(&with, &ctx)
            .expect_err(dest)
            .to_string();
        assert!(
            err.contains("holds a Protocol's arcform.yaml"),
            "{dest}: {err}"
        );
        assert!(kept.is_file(), "{dest} removed protected file");
        assert!(!dir.join(dest).join("ok.tsv").exists());
    }
    let clean: Value = serde_yaml::from_str(
        "archive: ok.zip\nmembers: [ok.tsv]\ndest: clean_out\nremove_stale: true",
    )
    .unwrap();
    resolve("archive_extract")
        .unwrap()
        .run(&clean, &ctx)
        .unwrap();
    assert!(!dir.join("clean_out/stale.tsv").exists());
    assert_eq!(
        std::fs::read_to_string(dir.join("clean_out/ok.tsv")).unwrap(),
        "fresh\n"
    );

    // 3. `model_store` refuses when a spec or version log links to `model.parquet` or
    //    `model.json` inside the store folder.
    let ms_dir = tempfile::tempdir().unwrap();
    let mdir = ms_dir.path();
    std::fs::create_dir_all(mdir.join("nested")).unwrap();
    symlink("build/m1/model.parquet", mdir.join("arcform.yaml")).unwrap();
    symlink(
        "../build/m2/model.json",
        mdir.join("nested/protocol-versions.jsonl"),
    )
    .unwrap();
    let mctx = test_ctx(mdir, &env);
    for (store, expected_own) in [
        ("build/m1", "arcform.yaml"),
        ("build/m2", "protocol-versions.jsonl"),
    ] {
        let with: Value = serde_yaml::from_str(&format!("table: m\nstore: {store}")).unwrap();
        let err = resolve("model_store")
            .unwrap()
            .run(&with, &mctx)
            .expect_err(store)
            .to_string();
        assert!(
            err.contains(&format!("holds a Protocol's {expected_own}")),
            "{store}: {err}"
        );
        assert!(!mdir.join("build").exists());
    }

    // 4. `ydf` and `sklearn_mlp` refuse model directories holding a nested spec or a
    //    protected symlink target (existing or dangling), while allowing a clean folder.
    let ydf_dir = tempfile::tempdir().unwrap();
    let ydir = ydf_dir.path();
    std::fs::create_dir_all(ydir.join("m_nested")).unwrap();
    std::fs::create_dir_all(ydir.join("m_link")).unwrap();
    std::fs::create_dir_all(ydir.join("m_clean")).unwrap();
    std::fs::write(ydir.join("m_nested/arcform.yaml"), "name: nested\n").unwrap();
    std::fs::write(ydir.join("m_link/data_spec.pb"), "spec\n").unwrap();
    symlink("m_link/data_spec.pb", ydir.join("arcform.yaml")).unwrap();
    symlink("m_dangling/header.pb", ydir.join("protocol-versions.jsonl")).unwrap();

    for (model, expected_own) in [
        ("m_nested", "arcform.yaml"),
        ("m_link", "arcform.yaml"),
        ("m_dangling", "protocol-versions.jsonl"),
    ] {
        let ydf_with: Value = serde_yaml::from_str(&format!(
            "train: t.parquet\nlabel: y\nout: build/out.parquet\nmodel: {model}"
        ))
        .unwrap();
        let cfg = YdfConfig::parse(&ydf_with).unwrap();
        let err = ydf_refuse_writes_outside(&cfg, ydir)
            .expect_err(&format!("ydf should refuse {model}"))
            .to_string();
        assert!(
            err.contains(&format!("holds a Protocol's {expected_own}")),
            "ydf ({model}): {err}"
        );

        let mlp_with: Value =
            serde_yaml::from_str(&format!("train: t.parquet\nlabel: y\nmodel: {model}")).unwrap();
        let mctx = test_ctx(ydir, &env);
        let err = resolve("sklearn_mlp")
            .unwrap()
            .run(&mlp_with, &mctx)
            .expect_err(&format!("sklearn_mlp should refuse {model}"))
            .to_string();
        assert!(
            err.contains(&format!("holds a Protocol's {expected_own}")),
            "sklearn_mlp ({model}): {err}"
        );
    }

    let clean_ydf: Value =
        serde_yaml::from_str("train: t.parquet\nlabel: y\nout: build/out.parquet\nmodel: m_clean")
            .unwrap();
    ydf_refuse_writes_outside(&YdfConfig::parse(&clean_ydf).unwrap(), ydir).unwrap();
}
