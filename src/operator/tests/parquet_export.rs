//! `parquet_export`: the SQL it writes, its metadata and its descriptor.

use super::*;

#[test]
fn parquet_export_declares_lineage() {
    let with: Value =
        serde_yaml::from_str("input: crosswalk_edges\ndest: build/out.parquet").unwrap();
    let assets = assets_for("parquet_export", Some(&with)).unwrap();
    assert_eq!(assets.reads, vec!["crosswalk_edges".to_string()]);
    assert_eq!(assets.produces, vec!["build/out.parquet".to_string()]);
}

#[test]
fn parquet_export_rejects_bad_config() {
    // missing required `dest`
    let with: Value = serde_yaml::from_str("input: t").unwrap();
    assert!(assets_for("parquet_export", Some(&with)).is_err());
    // unknown field
    let with: Value = serde_yaml::from_str("input: t\ndest: o.parquet\nbogus: 1").unwrap();
    assert!(assets_for("parquet_export", Some(&with)).is_err());
}

// ── parquet_export key-value metadata ────────────────────────────────────
//
// The statement tests below build the SQL and never touch a file; the three
// that follow them write real Parquet and compare bytes. Both halves are
// needed: the statement tests say what was asked for, and only the byte tests
// say what landed in the footer.

/// Config helper — parse a `with:` block into the typed config.
fn pq_cfg(yaml: &str) -> ParquetExportConfig {
    ParquetExportConfig::parse(&serde_yaml::from_str::<Value>(yaml).unwrap()).unwrap()
}

/// An export declaring no metadata emits the statement this operator
/// built before key-value metadata existed, character for character. Pinned as
/// a literal rather than rebuilt from the config, so a change to the option
/// list cannot quietly agree with itself.
#[test]
fn parquet_export_sql_without_metadata_is_unchanged() {
    const UNSTAMPED: &str = "COPY (SELECT * FROM t ORDER BY id) TO '/tmp/o.parquet' \
             (FORMAT parquet, COMPRESSION zstd, ROW_GROUP_SIZE 122880);";

    // `metadata:` absent entirely.
    let absent = pq_cfg(
        "input: t\ndest: o.parquet\ncompression: zstd\nrow_group_size: 122880\norder_by: id",
    );
    assert_eq!(
        parquet_export_sql(&absent, &absent.metadata, Path::new("/tmp/o.parquet")),
        UNSTAMPED,
        "an export with no `metadata:` must emit the pre-change statement"
    );

    // `metadata: {}` declared but empty takes the same path — and must, since
    // DuckDB rejects `KV_METADATA {}` as a syntax error.
    let empty = pq_cfg(
        "input: t\ndest: o.parquet\ncompression: zstd\nrow_group_size: 122880\norder_by: id\nmetadata: {}",
    );
    assert_eq!(
        parquet_export_sql(&empty, &empty.metadata, Path::new("/tmp/o.parquet")),
        UNSTAMPED,
        "an empty `metadata:` map must not emit a KV_METADATA option"
    );
}

/// Declared metadata reaches the statement. This is the test that
/// reddens on a version that accepts the config and drops it.
#[test]
fn parquet_export_sql_stamps_declared_metadata() {
    let cfg = pq_cfg("input: t\ndest: o.parquet\nmetadata:\n  descriptor: '{\"name\":\"x\"}'");
    let sql = parquet_export_sql(&cfg, &cfg.metadata, Path::new("/tmp/o.parquet"));
    assert_eq!(
        sql,
        "COPY (SELECT * FROM t) TO '/tmp/o.parquet' \
             (FORMAT parquet, COMPRESSION zstd, KV_METADATA {'descriptor': '{\"name\":\"x\"}'});",
        "declared metadata must reach the COPY option list"
    );
}

/// A value carrying an apostrophe must be escaped by doubling, or the statement
/// is a syntax error at best and an injection at worst.
#[test]
fn parquet_export_sql_escapes_quotes_in_keys_and_values() {
    assert_eq!(sql_string_literal("it's"), "'it''s'");
    // Backslash and double-quote are NOT escapes in a DuckDB `'…'` literal, so
    // they must pass through untouched — escaping them would corrupt JSON.
    assert_eq!(sql_string_literal(r#"{"a":"b\c"}"#), r#"'{"a":"b\c"}'"#);

    let cfg = pq_cfg("input: t\ndest: o.parquet\nmetadata:\n  \"it's\": \"o'clock\"");
    let sql = parquet_export_sql(&cfg, &cfg.metadata, Path::new("/tmp/o.parquet"));
    assert!(
        sql.contains("KV_METADATA {'it''s': 'o''clock'}"),
        "quotes must be doubled in both key and value; got: {sql}"
    );
}

/// The entries are emitted in sorted key order however the `with:` block
/// lists them. DuckDB writes the map into the footer in the order given, so an
/// unordered map would move the file's bytes between runs and destroy the
/// reproducibility `order_by` exists to provide.
///
/// Eight keys, so a map with no order (a `HashMap`) lands on the sorted order
/// about once in 40,320 runs rather than half the time, as two keys did.
#[test]
fn parquet_export_metadata_emits_in_sorted_key_order() {
    const KEYS: [&str; 8] = ["aaa", "bbb", "ccc", "ddd", "eee", "fff", "ggg", "hhh"];
    let metadata_block = |keys: &[&str]| -> String {
        keys.iter()
            .map(|k| format!("\n  {k}: '{k}'"))
            .collect::<String>()
    };
    let mut backwards = KEYS;
    backwards.reverse();
    let scrambled = ["eee", "aaa", "hhh", "ccc", "ggg", "bbb", "fff", "ddd"];
    let sorted_entries = KEYS
        .iter()
        .map(|k| format!("'{k}': '{k}'"))
        .collect::<Vec<_>>()
        .join(", ");
    let expected = format!("KV_METADATA {{{sorted_entries}}}");
    for declared in [&KEYS[..], &backwards[..], &scrambled[..]] {
        let cfg = pq_cfg(&format!(
            "input: t\ndest: o.parquet\nmetadata:{}",
            metadata_block(declared)
        ));
        let sql = parquet_export_sql(&cfg, &cfg.metadata, Path::new("/tmp/o.parquet"));
        assert!(
            sql.contains(&expected),
            "entries must be sorted by key whatever the declaration order \
                 ({declared:?}); got: {sql}"
        );
    }
}

/// A pipeline DB with a two-column table, for the byte-level tests below.
///
/// The rows are **stored out of key order** — `(i * 7919) % 1000` is a
/// permutation of `0..1000`, chosen over `hash(i)` so the scramble is fixed by
/// arithmetic rather than by a DuckDB internal. That is load-bearing, not
/// decoration: a fixture written in key order makes `order_by: id` a no-op, and
/// every claim below about the interaction between stamping and `order_by`
/// would hold vacuously. `parquet_export_stamping_moves_the_hash_but_only_the_footer`
/// asserts the scramble is real before it relies on it.
fn pq_fixture(dir: &Path) -> PathBuf {
    let db = dir.join("pipeline.duckdb");
    let conn = crate::scratch_duckdb::open(&db).unwrap();
    conn.execute_batch(
        "CREATE TABLE t AS SELECT i AS id, 'name' || i AS name \
             FROM range(1000) AS r(i) ORDER BY (i * 7919) % 1000;",
    )
    .unwrap();
    drop(conn);
    db
}

/// Run `parquet_export` with the given `with:` block against `db`, returning the
/// written file's bytes.
fn pq_run(dir: &Path, db: &Path, with_yaml: &str) -> Vec<u8> {
    let with: Value = serde_yaml::from_str(with_yaml).unwrap();
    let env = HashMap::new();
    let ctx = OpContext {
        dir,
        db_path: db,
        env: &env,
        dotenv: no_dotenv(),
        timeout: None,
        cache: None,
        packs: HashMap::new(),
        step_name: "export",
        workspace_key: None,
        source_dir: dir,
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
    ParquetExport.run(&with, &ctx).unwrap();
    let dest: String = serde_yaml::from_value::<ParquetExportConfig>(with)
        .unwrap()
        .dest;
    std::fs::read(dir.join(dest)).unwrap()
}

/// The metadata is in the written file's footer, and comes back as the
/// UTF-8 it went in as. `decode()` is the read-back, not a `VARCHAR` cast: the
/// footer map is untyped bytes, so DuckDB hands it over as `BLOB` and casting
/// that to `VARCHAR` yields an escaped rendering rather than the text.
#[test]
fn parquet_export_writes_metadata_readable_off_the_file() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let db = pq_fixture(dir);

    // A value with a quote, a brace and a non-ASCII character — the shapes a
    // real descriptor carries.
    let descriptor = r#"{"name":"café","note":"it's fine"}"#;
    pq_run(
        dir,
        &db,
        &format!(
            "input: t\ndest: out/stamped.parquet\norder_by: id\nmetadata:\n  descriptor: '{}'\n  licence: CC-BY-4.0",
            descriptor.replace('\'', "''")
        ),
    );

    let conn = crate::scratch_duckdb::open_in_memory().unwrap();
    let path = dir.join("out/stamped.parquet");
    let mut stmt = conn
        .prepare(&format!(
            "SELECT decode(key), decode(value) FROM parquet_kv_metadata('{}') ORDER BY 1",
            path.display()
        ))
        .unwrap();
    let rows: Vec<(String, String)> = stmt
        .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
        .unwrap()
        .map(|r| r.unwrap())
        .collect();

    assert_eq!(
        rows,
        vec![
            ("descriptor".to_string(), descriptor.to_string()),
            ("licence".to_string(), "CC-BY-4.0".to_string()),
        ],
        "both entries must be readable off the footer as the UTF-8 that was written"
    );
}

/// At the byte level — an export declaring no metadata produces the same
/// bytes as the statement this operator issued before the change. The reference
/// is not a checked-in golden but a COPY run through the same library in the
/// same process: the Parquet footer records the writing DuckDB's version
/// string, so a golden would pin the library, not this operator.
#[test]
fn parquet_export_without_metadata_is_byte_identical_to_the_prior_copy() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let db = pq_fixture(dir);

    // The reference: the exact statement `run` built before `metadata` existed.
    let reference_path = dir.join("reference.parquet");
    let conn = crate::scratch_duckdb::open(&db).unwrap();
    conn.execute_batch(&format!(
        "COPY (SELECT * FROM t ORDER BY id) TO '{}' (FORMAT parquet, COMPRESSION zstd, ROW_GROUP_SIZE 122880);",
        reference_path.display()
    ))
    .unwrap();
    drop(conn);
    let reference = std::fs::read(&reference_path).unwrap();

    let through_operator = pq_run(
        dir,
        &db,
        "input: t\ndest: unstamped.parquet\ncompression: zstd\nrow_group_size: 122880\norder_by: id",
    );
    assert_eq!(
        through_operator, reference,
        "an unstamped export must be byte-identical to the pre-change COPY"
    );

    // And an explicitly empty map is the same file again.
    let empty_map = pq_run(
        dir,
        &db,
        "input: t\ndest: empty.parquet\ncompression: zstd\nrow_group_size: 122880\norder_by: id\nmetadata: {}",
    );
    assert_eq!(
        empty_map, reference,
        "an empty `metadata:` map must not move the output bytes"
    );
}

/// What stamping costs, measured rather than assumed.
///
/// Three claims, each checked: a stamped export is reproducible (same config,
/// same bytes), stamping changes the file and so its hash, and the change is
/// confined to the footer — every data page is byte-identical, so `order_by`
/// still buys exactly what it bought before. Any publish step that pins the
/// hash of a stamped file has to re-pin it once, not on every run.
#[test]
fn parquet_export_stamping_moves_the_hash_but_only_the_footer() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let db = pq_fixture(dir);

    let unstamped = "input: t\ndest: u.parquet\norder_by: id\nrow_group_size: 122880";
    let stamped = "input: t\ndest: s.parquet\norder_by: id\nrow_group_size: 122880\nmetadata:\n  descriptor: DESCRIPTOR";
    let stamped_again = "input: t\ndest: s2.parquet\norder_by: id\nrow_group_size: 122880\nmetadata:\n  descriptor: DESCRIPTOR";

    let u = pq_run(dir, &db, unstamped);
    let s = pq_run(dir, &db, stamped);
    let s2 = pq_run(dir, &db, stamped_again);

    // First: `order_by` is load-bearing on this fixture. The rows are stored
    // out of key order, so the same export without the clause is a different
    // file. Without this the footer-confinement assertion below would pass on a
    // fixture where ORDER BY does nothing, and would be measuring nothing.
    let unordered = pq_run(
        dir,
        &db,
        "input: t\ndest: unordered.parquet\nrow_group_size: 122880",
    );
    assert_ne!(
        unordered, u,
        "the fixture must be stored out of key order, or `order_by` proves nothing here"
    );

    // Reproducible: the same stamp twice is the same file.
    assert_eq!(
        s, s2,
        "a stamped export must be reproducible — same config, same bytes"
    );
    // But not the same file as the unstamped one: the hash moves.
    assert_ne!(
        u, s,
        "stamping must change the file, or nothing was written to the footer"
    );

    // And the change is confined to the footer. Every byte up to the first
    // difference is shared, and the difference lands past the last data page —
    // located here as the start of the Parquet footer, which is the final
    // 8 bytes (4-byte footer length + the `PAR1` magic) plus that length.
    let footer_len = u32::from_le_bytes(u[u.len() - 8..u.len() - 4].try_into().unwrap());
    let footer_start = u.len() - 8 - footer_len as usize;
    let common = u.iter().zip(s.iter()).take_while(|(a, b)| a == b).count();
    assert!(
        common >= footer_start,
        "stamping must not touch the data pages: files diverge at byte {common}, \
             but the unstamped footer starts at {footer_start}"
    );
    assert!(
        s.len() > u.len(),
        "the stamped file must be the larger one: {} vs {}",
        s.len(),
        u.len()
    );
}

// ── parquet_export descriptor ────────────────────────────────────────────

/// A one-resource descriptor as `datapackage_describe` leaves it: `created`
/// from the wall clock, and `bytes`/`hash` measured off the staged export.
fn pq_descriptor(created: &str) -> String {
    // Literal text rather than `json!`, which would sort the keys: the order
    // here is the one the step must keep.
    format!(
        r#"{{
  "name": "t",
  "title": "Café codes",
  "created": "{created}",
  "resources": [
    {{
      "name": "t",
      "path": "t.parquet",
      "bytes": 1,
      "hash": "sha256:stale",
      "schema": {{
        "fields": [
          {{
            "name": "id"
          }},
          {{
            "name": "name"
          }}
        ]
      }}
    }}
  ]
}}
"#
    )
}

fn pq_run_output(dir: &Path, db: &Path, with_yaml: &str) -> Result<StepOutput> {
    let with: Value = serde_yaml::from_str(with_yaml).unwrap();
    let env = HashMap::new();
    let ctx = OpContext {
        dir,
        db_path: db,
        env: &env,
        dotenv: no_dotenv(),
        timeout: None,
        cache: None,
        packs: HashMap::new(),
        step_name: "export",
        workspace_key: None,
        source_dir: dir,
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
    ParquetExport.run(&with, &ctx)
}

fn footer_descriptor(path: &Path) -> Option<String> {
    let conn = crate::scratch_duckdb::open_in_memory().unwrap();
    conn.query_row(
        &format!(
            "SELECT decode(value) FROM parquet_kv_metadata('{}') WHERE decode(key) = 'datapackage.json'",
            path.display()
        ),
        [],
        |r| r.get::<_, String>(0),
    )
    .ok()
}

fn read_json(path: &Path) -> serde_json::Value {
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

const PQ_DESCRIBED: &str = "input: t\ndest: build/t.parquet\norder_by: id\n\
        descriptor: stage/described.json\ndescriptor_out: build/datapackage.json";

#[test]
fn parquet_export_descriptor_keys_must_hang_together() {
    let refused = |yaml: &str, needle: &str| {
        let with: Value = serde_yaml::from_str(yaml).unwrap();
        let err = assets_for("parquet_export", Some(&with))
            .unwrap_err()
            .to_string();
        assert!(
            err.contains(needle),
            "{yaml}: expected `{needle}` in: {err}"
        );
    };
    refused(
        "input: t\ndest: o.parquet\ndescriptor_out: d.json",
        "needs `descriptor`",
    );
    refused(
        "input: t\ndest: o.parquet\nresource: t",
        "needs `descriptor`",
    );
    refused(
        "input: t\ndest: o.parquet\ndescriptor: d.json\ncarry_created_from: p.json",
        "needs `descriptor_out`",
    );
    refused(
        "input: t\ndest: o.parquet\ndescriptor: d.json\ndescriptor_out: d.json",
        "rewrites its own input",
    );
    refused(
        "input: t\ndest: o.parquet\ndescriptor: d.json\ndescriptor_out: o.parquet",
        "both name",
    );
    refused(
        "input: t\ndest: o.parquet\ndescriptor: d.json\nmetadata:\n  datapackage.json: x",
        "drop one of them",
    );
}

#[test]
fn parquet_export_descriptor_declares_its_files() {
    let with: Value = serde_yaml::from_str(&format!(
        "{PQ_DESCRIBED}\ncarry_created_from: build/lake.json"
    ))
    .unwrap();
    let assets = assets_for("parquet_export", Some(&with)).unwrap();
    assert_eq!(
        assets.reads,
        vec!["t", "stage/described.json", "build/lake.json"]
    );
    assert_eq!(
        assets.produces,
        vec!["build/t.parquet", "build/datapackage.json"]
    );
}

/// The footer carries the descriptor less `created`, `bytes` and `hash`, and
/// the finished descriptor beside the file declares the file's own size and
/// digest.
#[test]
fn parquet_export_writes_the_descriptor_into_the_footer_and_measures_the_file() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let db = pq_fixture(dir);
    std::fs::create_dir_all(dir.join("stage")).unwrap();
    std::fs::write(
        dir.join("stage/described.json"),
        pq_descriptor("2026-01-01T00:00:00Z"),
    )
    .unwrap();

    pq_run_output(dir, &db, PQ_DESCRIBED).unwrap();

    let parquet = dir.join("build/t.parquet");
    let embedded = footer_descriptor(&parquet).expect("the footer carries datapackage.json");
    // The described text less three lines, in its own layout and key order.
    let expected: String = pq_descriptor("2026-01-01T00:00:00Z")
        .lines()
        .filter(|l| {
            !l.contains("\"created\"") && !l.contains("\"bytes\"") && !l.contains("\"hash\"")
        })
        .map(|l| format!("{l}\n"))
        .collect();
    assert_eq!(
        embedded, expected,
        "the footer copy keeps the descriptor's layout and key order"
    );
    let embedded: serde_json::Value = serde_json::from_str(&embedded).unwrap();
    assert!(embedded.get("created").is_none(), "{embedded}");
    assert!(embedded["resources"][0].get("bytes").is_none());
    assert!(embedded["resources"][0].get("hash").is_none());
    assert_eq!(
        embedded["resources"][0]["schema"]["fields"][1]["name"],
        "name"
    );

    let finished = read_json(&dir.join("build/datapackage.json"));
    let bytes = std::fs::read(&parquet).unwrap();
    let (size, hash) = measure_file(&parquet).unwrap();
    assert_eq!(finished["resources"][0]["bytes"], bytes.len() as u64);
    assert_eq!(size, bytes.len() as u64);
    assert_eq!(finished["resources"][0]["hash"], hash.as_str());
    assert_eq!(
        hash,
        format!("sha256:{}", crate::state::content_hash(&bytes)),
        "the declared hash is the whole file's sha256"
    );
    assert_eq!(finished["created"], "2026-01-01T00:00:00Z");
    // Keys keep their place: `bytes` and `hash` are rewritten where they stood.
    let text = std::fs::read_to_string(dir.join("build/datapackage.json")).unwrap();
    let expected = pq_descriptor("2026-01-01T00:00:00Z")
        .replace("\"bytes\": 1,", &format!("\"bytes\": {size},"))
        .replace("sha256:stale", &hash);
    assert_eq!(
        text, expected,
        "the finished descriptor keeps the described layout"
    );
}

/// Two runs over unchanged input write the same bytes, though describe gave
/// each a different `created`, and the second keeps the first's `created`.
#[test]
fn parquet_export_rerun_is_byte_identical_and_keeps_created() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let db = pq_fixture(dir);
    std::fs::create_dir_all(dir.join("stage")).unwrap();
    let described = dir.join("stage/described.json");

    std::fs::write(&described, pq_descriptor("2026-01-01T00:00:00Z")).unwrap();
    pq_run_output(dir, &db, PQ_DESCRIBED).unwrap();
    let first = std::fs::read(dir.join("build/t.parquet")).unwrap();

    std::fs::write(&described, pq_descriptor("2026-02-02T00:00:00Z")).unwrap();
    let output = pq_run_output(dir, &db, PQ_DESCRIBED).unwrap();
    let second = std::fs::read(dir.join("build/t.parquet")).unwrap();

    assert_eq!(first, second, "unchanged input must give the same bytes");
    let finished = read_json(&dir.join("build/datapackage.json"));
    assert_eq!(
        finished["created"], "2026-01-01T00:00:00Z",
        "an unchanged file keeps the created it was first published with"
    );
    assert!(
        output.stderr.contains("keeps created 2026-01-01T00:00:00Z"),
        "{}",
        output.stderr
    );
}

/// Changed rows make a different file, which takes describe's fresh `created`.
#[test]
fn parquet_export_changed_data_takes_the_fresh_created() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let db = pq_fixture(dir);
    std::fs::create_dir_all(dir.join("stage")).unwrap();
    let described = dir.join("stage/described.json");

    std::fs::write(&described, pq_descriptor("2026-01-01T00:00:00Z")).unwrap();
    pq_run_output(dir, &db, PQ_DESCRIBED).unwrap();

    crate::scratch_duckdb::open(&db)
        .unwrap()
        .execute_batch("INSERT INTO t VALUES (1000, 'name1000');")
        .unwrap();
    std::fs::write(&described, pq_descriptor("2026-02-02T00:00:00Z")).unwrap();
    let output = pq_run_output(dir, &db, PQ_DESCRIBED).unwrap();

    let finished = read_json(&dir.join("build/datapackage.json"));
    assert_eq!(finished["created"], "2026-02-02T00:00:00Z");
    assert!(output.stderr.is_empty(), "{}", output.stderr);
}

/// `carry_created_from` names the published copy's descriptor: its `created`
/// is kept when its hash is the written file's, and absent it is no error.
#[test]
fn parquet_export_carries_created_from_a_named_descriptor() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let db = pq_fixture(dir);
    std::fs::create_dir_all(dir.join("stage")).unwrap();
    std::fs::write(
        dir.join("stage/described.json"),
        pq_descriptor("2026-03-03T00:00:00Z"),
    )
    .unwrap();
    let with = format!("{PQ_DESCRIBED}\ncarry_created_from: lake/t.json");

    // A first publish: nothing to carry from.
    pq_run_output(dir, &db, &with).unwrap();
    let finished = read_json(&dir.join("build/datapackage.json"));
    assert_eq!(finished["created"], "2026-03-03T00:00:00Z");

    // The lake holds this very file, published earlier.
    let mut lake = finished.clone();
    lake["created"] = "2025-12-25T00:00:00Z".into();
    std::fs::create_dir_all(dir.join("lake")).unwrap();
    std::fs::write(dir.join("lake/t.json"), lake.to_string()).unwrap();
    pq_run_output(dir, &db, &with).unwrap();
    assert_eq!(
        read_json(&dir.join("build/datapackage.json"))["created"],
        "2025-12-25T00:00:00Z"
    );

    // A lake copy with another hash vouches for nothing.
    lake["resources"][0]["hash"] = "sha256:other".into();
    std::fs::write(dir.join("lake/t.json"), lake.to_string()).unwrap();
    pq_run_output(dir, &db, &with).unwrap();
    assert_eq!(
        read_json(&dir.join("build/datapackage.json"))["created"],
        "2026-03-03T00:00:00Z"
    );
}

/// A descriptor of several resources must say which one `dest` is.
#[test]
fn parquet_export_descriptor_with_several_resources_needs_resource() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let db = pq_fixture(dir);
    std::fs::create_dir_all(dir.join("stage")).unwrap();
    let mut two: serde_json::Value =
        serde_json::from_str(&pq_descriptor("2026-01-01T00:00:00Z")).unwrap();
    let mut other = two["resources"][0].clone();
    other["name"] = "u".into();
    two["resources"].as_array_mut().unwrap().push(other);
    std::fs::write(dir.join("stage/described.json"), two.to_string()).unwrap();

    let err = pq_run_output(dir, &db, PQ_DESCRIBED)
        .unwrap_err()
        .to_string();
    assert!(err.contains("2 resources (t, u)"), "{err}");

    pq_run_output(dir, &db, &format!("{PQ_DESCRIBED}\nresource: u")).unwrap();
    let finished = read_json(&dir.join("build/datapackage.json"));
    assert!(finished["resources"][0]["hash"] == "sha256:stale");
    assert!(
        finished["resources"][1]["hash"]
            .as_str()
            .unwrap()
            .starts_with("sha256:")
    );
    assert_ne!(finished["resources"][1]["hash"], "sha256:stale");
}

/// A descriptor, or a previous copy's, that is not a descriptor fails the step,
/// naming the key: read as empty, the footer would carry nothing and the
/// previous copy's `created` would be lost without a word.
#[test]
fn parquet_export_refuses_a_descriptor_that_is_not_one() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let db = pq_fixture(dir);
    std::fs::write(dir.join("not.json"), "not json").unwrap();
    let refused = pq_run_output(dir, &db, "input: t\ndest: o.parquet\ndescriptor: not.json")
        .err()
        .map(|e| e.to_string());
    assert!(
        refused
            .as_deref()
            .is_some_and(|e| e.contains("`descriptor`")),
        "{refused:?}"
    );

    std::fs::create_dir_all(dir.join("stage")).unwrap();
    std::fs::write(
        dir.join("stage/described.json"),
        pq_descriptor("2026-01-01T00:00:00Z"),
    )
    .unwrap();
    let refused = pq_run_output(
        dir,
        &db,
        &format!("{PQ_DESCRIBED}\ncarry_created_from: not.json"),
    )
    .err()
    .map(|e| e.to_string());
    assert!(
        refused
            .as_deref()
            .is_some_and(|e| e.contains("`carry_created_from`")),
        "{refused:?}"
    );
}

/// Without `descriptor_out` the step only embeds; the descriptor is unchanged.
#[test]
fn parquet_export_descriptor_alone_only_embeds() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let db = pq_fixture(dir);
    let described = pq_descriptor("2026-01-01T00:00:00Z");
    std::fs::write(dir.join("d.json"), &described).unwrap();
    pq_run_output(dir, &db, "input: t\ndest: o.parquet\ndescriptor: d.json").unwrap();
    assert!(footer_descriptor(&dir.join("o.parquet")).is_some());
    assert_eq!(
        std::fs::read_to_string(dir.join("d.json")).unwrap(),
        described
    );
}
