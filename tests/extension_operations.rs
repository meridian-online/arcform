//! End-to-end integration tests for the extension-backed catalogue operations:
//!
//!   1. `read-columnar` (Parquet, Avro, ORC, Arrow IPC, Delta Lake, Iceberg)
//!   2. `read-elements` over HTML and XML files, and `parse-xml` (extract, extract_all, extract_elements, attributes,
//!      to_json, validate via `webbed`)
//!   3. `tokenise-text` (tokens, stem, ngrams, tfidf via core SQL and `fts`)
//!   4. `embed-text`, `train-text-classifier` and `classify-text` (`subtoken`)
//!   5. `search-text` (`fts`)
//!   6. `parse-address` (United States addresses via `us_address_standardizer`)
//!
//! and of the `databricks` extension against a stand-in for a workspace, which is how its
//! `linux_amd64` build is run (`tests/cloud_databases.rs` uses a real one, by hand).
//!
//! Offline tests run unconditionally in `cargo test --workspace` with zero
//! network access: they verify `arc operation record`, `arcform.yaml`
//! `extensions:` sequence splicing, `LOAD`-only SQL, `arc operation read`,
//! `arc sql rewrite` extension syncing, the refusal matrix, and real DuckDB
//! execution of the pure-core paths (`read-columnar` `parquet` and
//! `tokenise-text` `whitespace` / `regex` modes).
//!
//! Live tests carry `#[ignore]` and run against a DuckDB 2.0.1 CLI with
//! network access (`ARC_DUCKDB_RECORD_BIN`, falling back to `duckdb` on
//! `PATH`), wired into `.github/workflows/ci.yml`'s DuckDB 2.0.1 step.

use std::collections::BTreeSet;
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, UNIX_EPOCH};

use serde_json::Value;

const EMPTY_MANIFEST: &str = "\
name: ext_ops
engine: duckdb
db: work.duckdb

steps: []
";

struct Protocol {
    _root: tempfile::TempDir,
    dir: PathBuf,
    history: PathBuf,
    duckdb_bin: Option<PathBuf>,
}

impl Protocol {
    fn new() -> Self {
        Self::with_duckdb(None)
    }

    fn live() -> Self {
        ensure_live_extensions();
        Self::with_duckdb(Some(real_duckdb()))
    }

    fn with_duckdb(duckdb_bin: Option<PathBuf>) -> Self {
        let root = tempfile::tempdir().expect("tempdir");
        let dir = root.path().join("work");
        let history = root.path().join("history");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("arcform.yaml"), EMPTY_MANIFEST).unwrap();
        Protocol {
            _root: root,
            dir,
            history,
            duckdb_bin,
        }
    }

    fn write_file(&self, rel: &str, bytes: &[u8]) {
        let path = self.dir.join(rel);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, bytes).unwrap();
    }

    fn add_sql_step(&self, name: &str, sql_rel: &str, sql: &str) {
        self.write_file(sql_rel, sql.as_bytes());
        let manifest_path = self.dir.join("arcform.yaml");
        let raw = fs::read_to_string(&manifest_path).unwrap();
        let entry = format!("  - name: {name}\n    sql: {sql_rel}\n");
        let updated = if raw.contains("steps: []\n") {
            raw.replace("steps: []\n", &format!("steps:\n{entry}"))
        } else {
            format!("{raw}{entry}")
        };
        fs::write(manifest_path, updated).unwrap();
    }

    fn arc(&self, args: &[&str]) -> Output {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_arc"));
        cmd.current_dir(&self.dir)
            .env("ARCFORM_HISTORY_DIR", &self.history)
            .args(args);
        if let Some(bin) = &self.duckdb_bin {
            cmd.env("ARC_DUCKDB_BIN", bin);
        }
        cmd.output().expect("spawn arc")
    }

    fn ok(&self, args: &[&str]) -> String {
        let out = self.arc(args);
        assert!(
            out.status.success(),
            "arc {args:?} failed (code {:?}):\nstdout:\n{}\nstderr:\n{}",
            out.status.code(),
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).expect("stdout is UTF-8")
    }

    fn run_contract_paths(&self) -> BTreeSet<PathBuf> {
        let runs = self.dir.join("build/.arcform/runs");
        fs::read_dir(&runs)
            .unwrap_or_else(|e| panic!("runs dir {}: {e}", runs.display()))
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| p.extension().and_then(|x| x.to_str()) == Some("json"))
            .collect()
    }

    /// Run `arc run` again unchanged and verify via the new run contract under
    /// `build/.arcform/runs/` that every step in `expected_steps` has
    /// `status.state == "skipped"` and zero steps executed.
    fn assert_rerun_skips_all(&self, expected_steps: &[&str]) {
        let before = self.run_contract_paths();
        self.ok(&["run"]);
        let after = self.run_contract_paths();
        let new_files: Vec<&PathBuf> = after.difference(&before).collect();
        assert_eq!(
            new_files.len(),
            1,
            "expected exactly one new run contract after unchanged re-run, got {new_files:?}"
        );
        let contract: Value =
            serde_json::from_slice(&fs::read(new_files[0]).unwrap()).expect("run contract JSON");
        let steps = contract["steps"].as_array().expect("contract steps array");
        let statuses: Vec<(&str, &str)> = steps
            .iter()
            .map(|s| {
                (
                    s["name"].as_str().expect("step name"),
                    s["status"]["state"].as_str().expect("step status.state"),
                )
            })
            .collect();
        let expected: Vec<(&str, &str)> = expected_steps.iter().map(|&n| (n, "skipped")).collect();
        assert_eq!(
            statuses, expected,
            "expected every step to be skipped on unchanged re-run:\n{contract}"
        );
    }

    /// Run `arc run` expecting a column-clash failure on `target_col` when
    /// building `output_table`: assert DuckDB's duplicate/already-exists error
    /// and verify transaction rollback left no output table behind.
    fn assert_column_clash_rollback(&self, output_table: &str, target_col: &str) {
        let err = self.refuse(&["run"]);
        let lower = err.to_lowercase();
        assert!(
            (lower.contains("already exists") || lower.contains("duplicate"))
                && lower.contains(&target_col.to_lowercase()),
            "expected DuckDB duplicate/already-exists column error for `{target_col}`:\n{err}"
        );
        let db = self.db();
        let table_exists: i64 = db
            .query_row(
                "SELECT count(*) FROM information_schema.tables WHERE table_name = ?",
                [output_table],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            table_exists, 0,
            "failed column-clash transaction must roll back without creating `{output_table}`"
        );
    }

    fn refuse(&self, args: &[&str]) -> String {
        let out = self.arc(args);
        assert!(
            !out.status.success(),
            "arc {args:?} unexpectedly succeeded:\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stderr).expect("stderr is UTF-8")
    }

    fn read_op(&self, step: &str) -> Value {
        let stdout = self.ok(&["operation", "read", step]);
        serde_json::from_str(&stdout).expect("operation read json")
    }

    fn manifest(&self) -> arcform::spec::Manifest {
        arcform::spec::Manifest::load(&self.dir).expect("load manifest")
    }

    fn raw_manifest(&self) -> String {
        fs::read_to_string(self.dir.join("arcform.yaml")).unwrap()
    }

    fn step_sql(&self, name: &str) -> String {
        let manifest = self.manifest();
        let step = manifest
            .top_level_steps()
            .iter()
            .find(|s| s.name == name)
            .unwrap_or_else(|| panic!("no step named `{name}`"));
        fs::read_to_string(self.dir.join(step.sql.as_deref().unwrap())).unwrap()
    }

    fn step_extensions(&self, name: &str) -> Vec<String> {
        let manifest = self.manifest();
        let step = manifest
            .top_level_steps()
            .iter()
            .find(|s| s.name == name)
            .unwrap_or_else(|| panic!("no step named `{name}`"));
        step.extensions.clone()
    }

    fn db(&self) -> duckdb::Connection {
        duckdb::Connection::open(self.dir.join("work.duckdb")).expect("open work.duckdb")
    }

    fn columns(&self, table: &str) -> Vec<String> {
        let db = self.db();
        db.prepare(
            "SELECT column_name FROM information_schema.columns \
             WHERE table_name = ? ORDER BY ordinal_position",
        )
        .unwrap()
        .query_map([table], |row| row.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect()
    }
}

fn real_duckdb() -> PathBuf {
    if let Some(bin) = std::env::var_os("ARC_DUCKDB_RECORD_BIN") {
        return PathBuf::from(bin);
    }
    std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
        .map(|dir| dir.join("duckdb"))
        .find(|bin| bin.is_file())
        .expect("a DuckDB 2.0.1 CLI via ARC_DUCKDB_RECORD_BIN or on PATH")
}

/// Ensure every extension exercised by the live tests are installed once
/// before concurrent test threads run, avoiding parallel download races on a
/// cold CI runner while still going through `arc extensions ensure`.
fn ensure_live_extensions() {
    static READY: OnceLock<()> = OnceLock::new();
    READY.get_or_init(|| {
        let duckdb = real_duckdb();
        let out = Command::new(env!("CARGO_BIN_EXE_arc"))
            .env("ARC_DUCKDB_BIN", &duckdb)
            .args([
                "extensions",
                "ensure",
                "--ext",
                "avro",
                "--ext",
                "databricks",
                "--ext",
                "delta",
                "--ext",
                "iceberg",
                "--ext",
                "fts",
                "--ext",
                "orc",
                "--ext",
                "nanoarrow",
                "--ext",
                "subtoken",
                "--ext",
                "webbed",
                "--ext",
                "us_address_standardizer",
            ])
            .output()
            .expect("spawn arc extensions ensure");
        assert!(
            out.status.success(),
            "arc extensions ensure failed (code {:?}):\nstdout:\n{}\nstderr:\n{}",
            out.status.code(),
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    });
}

fn run_duckdb_cli(sql: &str) {
    let duckdb = real_duckdb();
    let out = Command::new(&duckdb)
        .args(["-c", sql])
        .output()
        .expect("spawn duckdb CLI");
    assert!(
        out.status.success(),
        "duckdb CLI failed (code {:?}):\nsql:\n{sql}\nstdout:\n{}\nstderr:\n{}",
        out.status.code(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

fn sql_path(path: &Path) -> String {
    path.to_str().expect("UTF-8 path").replace('\'', "''")
}

// ============================================================ Offline tests

#[test]
fn recording_splices_extensions_load_only_sql_and_round_trips_operation_read() {
    let p = Protocol::new();
    p.add_sql_step(
        "seed_docs",
        "models/00_seed_docs.sql",
        "CREATE OR REPLACE TABLE docs AS SELECT 1 AS id, '<root><v>1</v></root>' AS xml_col, 'hello world' AS body;\n",
    );

    let read_cases: &[(&str, &str, Option<&str>)] = &[
        ("pq_in", "parquet", None),
        ("avro_in", "avro", Some("avro")),
        ("orc_in", "orc", Some("orc")),
        ("arrow_in", "arrow", Some("nanoarrow")),
        ("delta_in", "delta", Some("delta")),
        ("iceberg_in", "iceberg", Some("iceberg")),
    ];

    for (step, format, expected_ext) in read_cases {
        let out_json: Value = serde_json::from_str(&p.ok(&[
            "operation",
            "record",
            "read-columnar",
            "--name",
            step,
            "--arg",
            &format!("path=data/sample.{format}"),
            "--arg",
            &format!("format={format}"),
            "--json",
        ]))
        .expect("record json");

        let expected_vec: Vec<String> = expected_ext.iter().map(|s| (*s).to_string()).collect();
        assert_eq!(p.step_extensions(step), expected_vec, "step={step}");
        if let Some(ext) = expected_ext {
            assert_eq!(out_json["extensions"], serde_json::json!([ext]));
        } else {
            assert!(
                out_json.get("extensions").is_none(),
                "parquet must omit `extensions` from record JSON: {out_json}"
            );
        }

        let sql = p.step_sql(step);
        assert!(
            !sql.contains("INSTALL"),
            "generated SQL must never emit INSTALL:\n{sql}"
        );
        if let Some(ext) = expected_ext {
            assert!(
                sql.contains(&format!("LOAD {ext};\n")),
                "expected LOAD {ext} in:\n{sql}"
            );
        } else {
            assert!(!sql.contains("LOAD "), "parquet must not emit LOAD:\n{sql}");
        }

        let read = p.read_op(step);
        assert_eq!(read["as_recorded"], true, "step={step}: {read}");
        assert_eq!(read["operation"], "read-columnar");
        assert_eq!(read["arguments"]["format"], *format);
    }

    // parse-xml always splices `webbed` and emits `LOAD webbed;`.
    p.ok(&[
        "operation",
        "record",
        "parse-xml",
        "--on",
        "docs",
        "--name",
        "parsed_xml",
        "--arg",
        "column=xml_col",
        "--arg",
        r#"fields=[{"name":"v","xpath":"//v","type":"INTEGER"}]"#,
        "--arg",
        r#"namespaces=[{"prefix":"ns","uri":"http://example.com/ns"}]"#,
    ]);
    assert_eq!(p.step_extensions("parsed_xml"), vec!["webbed"]);
    let xml_sql = p.step_sql("parsed_xml");
    assert!(xml_sql.contains("LOAD webbed;\n"), "{xml_sql}");
    assert!(!xml_sql.contains("INSTALL"), "{xml_sql}");
    let xml_read = p.read_op("parsed_xml");
    assert_eq!(xml_read["as_recorded"], true);
    assert_eq!(xml_read["operation"], "parse-xml");

    // tokenise-text pure-core (whitespace, no stemmer) omits `extensions:`.
    p.ok(&[
        "operation",
        "record",
        "tokenise-text",
        "--on",
        "docs",
        "--name",
        "tok_core",
        "--arg",
        "column=body",
        "--arg",
        "tokenizer=whitespace",
    ]);
    assert!(p.step_extensions("tok_core").is_empty());
    let core_sql = p.step_sql("tok_core");
    assert!(!core_sql.contains("LOAD "), "{core_sql}");
    assert!(!core_sql.contains("INSTALL"), "{core_sql}");
    assert_eq!(p.read_op("tok_core")["as_recorded"], true);

    // tokenise-text with default `standard` tokenizer, with `whitespace` + `stemmer`,
    // and in `stem` mode all splice `fts` and emit `LOAD fts;`.
    p.ok(&[
        "operation",
        "record",
        "tokenise-text",
        "--on",
        "docs",
        "--name",
        "tok_standard",
        "--arg",
        "column=body",
    ]);
    p.ok(&[
        "operation",
        "record",
        "tokenise-text",
        "--on",
        "docs",
        "--name",
        "tok_stemmed",
        "--arg",
        "column=body",
        "--arg",
        "tokenizer=whitespace",
        "--arg",
        "stemmer=english",
    ]);
    p.ok(&[
        "operation",
        "record",
        "tokenise-text",
        "--on",
        "docs",
        "--name",
        "tok_stem_mode",
        "--arg",
        "column=body",
        "--arg",
        "mode=stem",
        "--arg",
        "stemmer=english",
        "--arg",
        "into=stemmed",
    ]);
    for step in ["tok_standard", "tok_stemmed", "tok_stem_mode"] {
        assert_eq!(p.step_extensions(step), vec!["fts"], "step={step}");
        let sql = p.step_sql(step);
        assert!(sql.contains("LOAD fts;\n"), "step={step}:\n{sql}");
        assert!(!sql.contains("INSTALL"), "step={step}:\n{sql}");
        let read = p.read_op(step);
        assert_eq!(read["as_recorded"], true, "step={step}: {read}");
        assert_eq!(read["operation"], "tokenise-text");
    }

    // Verify raw arcform.yaml omits `extensions:` on pure-core steps and writes
    // a YAML block sequence on extension-backed steps.
    let raw = p.raw_manifest();
    assert!(
        raw.contains("  - name: pq_in\n    sql: models/01_pq_in.sql\n  - name: avro_in\n"),
        "pq_in must carry no extensions key:\n{raw}"
    );
    assert!(
        raw.contains(
            "  - name: avro_in\n    sql: models/02_avro_in.sql\n    extensions:\n      - avro\n"
        ),
        "avro_in must splice extensions sequence:\n{raw}"
    );
    assert!(
        raw.contains(
            "  - name: tok_core\n    sql: models/08_tok_core.sql\n  - name: tok_standard\n"
        ),
        "tok_core must carry no extensions key:\n{raw}"
    );
}

#[test]
fn rewrite_sql_syncs_extensions_for_recognised_operations_and_preserves_for_custom_sql() {
    let p = Protocol::new();
    p.add_sql_step(
        "seed_docs",
        "models/00_seed_docs.sql",
        "CREATE OR REPLACE TABLE docs AS SELECT 1 AS id, '<root/>' AS xml_col, 'hello world' AS body;\n",
    );

    p.ok(&[
        "operation",
        "record",
        "parse-xml",
        "--on",
        "docs",
        "--name",
        "parsed",
        "--arg",
        "column=xml_col",
        "--arg",
        "mode=validate",
        "--arg",
        "into=is_valid",
    ]);
    p.ok(&[
        "operation",
        "record",
        "tokenise-text",
        "--on",
        "docs",
        "--name",
        "stemmed",
        "--arg",
        "column=body",
        "--arg",
        "mode=stem",
        "--arg",
        "stemmer=english",
        "--arg",
        "into=body_stem",
    ]);
    assert_eq!(p.step_extensions("parsed"), vec!["webbed"]);
    assert_eq!(p.step_extensions("stemmed"), vec!["fts"]);

    // 1. Sending the exact current model back to `arc sql rewrite` is a no-op
    //    and preserves both the recorded operation header and `step.extensions`.
    let current_xml = p.step_sql("parsed");
    p.ok(&["sql", "rewrite", &current_xml, "--step", "parsed"]);
    assert_eq!(p.step_extensions("parsed"), vec!["webbed"]);
    assert_eq!(p.read_op("parsed")["as_recorded"], true);

    // 2. Add a user-declared extra extension alongside `webbed`, then rewrite
    //    `parsed` to a recognised zero-extension operation (`filter-rows`).
    //    `webbed` (contributed by `parse-xml`) must be removed while the user's
    //    extra extension stays intact.
    let with_extra = p
        .raw_manifest()
        .replace("      - webbed\n", "      - webbed\n      - textplot\n");
    fs::write(p.dir.join("arcform.yaml"), with_extra).unwrap();
    assert_eq!(p.step_extensions("parsed"), vec!["webbed", "textplot"]);

    p.ok(&[
        "sql",
        "rewrite",
        "SELECT * FROM docs WHERE id > 0",
        "--step",
        "parsed",
    ]);
    assert_eq!(p.step_extensions("parsed"), vec!["textplot"]);
    assert_eq!(p.read_op("parsed")["operation"], "filter-rows");

    // 3. Rewriting `stemmed` (which has only `fts` from `tokenise-text`) to
    //    `filter-rows` removes `extensions:` altogether.
    p.ok(&[
        "sql",
        "rewrite",
        "SELECT * FROM docs WHERE id = 1",
        "--step",
        "stemmed",
    ]);
    assert!(p.step_extensions("stemmed").is_empty());
    assert!(!p.raw_manifest().contains("- fts"));

    // 4. Rewriting an extension-backed step with arbitrary custom SQL leaves
    //    `step.extensions` untouched (the analyst owns those extensions).
    p.ok(&[
        "operation",
        "record",
        "read-columnar",
        "--name",
        "custom_avro",
        "--arg",
        "path=data/in.avro",
        "--arg",
        "format=avro",
    ]);
    assert_eq!(p.step_extensions("custom_avro"), vec!["avro"]);
    p.ok(&[
        "sql",
        "rewrite",
        "LOAD avro;\nCREATE OR REPLACE TABLE \"custom_avro\" AS SELECT 1 AS id;\n",
        "--step",
        "custom_avro",
    ]);
    assert_eq!(p.step_extensions("custom_avro"), vec!["avro"]);
    assert!(p.read_op("custom_avro")["operation"].is_null());
}

#[test]
fn refusal_matrix_for_invalid_arguments_across_all_three_operations() {
    let p = Protocol::new();
    p.add_sql_step(
        "seed_docs",
        "models/00_seed_docs.sql",
        "CREATE OR REPLACE TABLE docs AS SELECT 1 AS id, '<a/>' AS xml_col, 'hello' AS body;\n",
    );
    let manifest_before = p.raw_manifest();

    let bad_commands: &[(&[&str], &str)] = &[
        // read-columnar
        (
            &[
                "operation",
                "record",
                "read-columnar",
                "--name",
                "bad",
                "--arg",
                "path=a.orc",
                "--arg",
                "format=orc",
                "--arg",
                "filename=true",
            ],
            "takes no `filename` argument",
        ),
        (
            &[
                "operation",
                "record",
                "read-columnar",
                "--name",
                "bad",
                "--arg",
                "path=a.orc",
                "--arg",
                "format=orc",
                "--arg",
                "hive_partitioning=true",
            ],
            "takes no `hive_partitioning` argument",
        ),
        (
            &[
                "operation",
                "record",
                "read-columnar",
                "--name",
                "bad",
                "--arg",
                "path=a.orc",
                "--arg",
                "format=orc",
                "--arg",
                "union_by_name=true",
            ],
            "takes no `union_by_name` argument",
        ),
        (
            &[
                "operation",
                "record",
                "read-columnar",
                "--name",
                "bad",
                "--arg",
                "path=a.orc",
                "--arg",
                "format=orc",
                "--arg",
                "file_row_number=true",
            ],
            "takes no `file_row_number` argument",
        ),
        (
            &[
                "operation",
                "record",
                "read-columnar",
                "--name",
                "bad",
                "--arg",
                "path=a.avro",
                "--arg",
                "format=avro",
                "--arg",
                "file_row_number=true",
            ],
            "takes no `file_row_number` argument",
        ),
        (
            &[
                "operation",
                "record",
                "read-columnar",
                "--name",
                "bad",
                "--arg",
                "path=a.arrow",
                "--arg",
                "format=arrow",
                "--arg",
                "file_row_number=true",
            ],
            "takes no `file_row_number` argument",
        ),
        (
            &[
                "operation",
                "record",
                "read-columnar",
                "--name",
                "bad",
                "--arg",
                "path=i",
                "--arg",
                "format=iceberg",
                "--arg",
                "file_row_number=true",
            ],
            "takes no `file_row_number` argument",
        ),
        (
            &[
                "operation",
                "record",
                "read-columnar",
                "--name",
                "bad",
                "--arg",
                "path=a.parquet",
                "--arg",
                "format=parquet",
                "--arg",
                "version=0",
            ],
            "takes no `version` argument",
        ),
        (
            &[
                "operation",
                "record",
                "read-columnar",
                "--name",
                "bad",
                "--arg",
                "path=a.avro",
                "--arg",
                "format=avro",
                "--arg",
                "timestamp=2026-01-01T00:00:00Z",
            ],
            "takes no `timestamp` argument",
        ),
        (
            &[
                "operation",
                "record",
                "read-columnar",
                "--name",
                "bad",
                "--arg",
                "path=a.arrow",
                "--arg",
                "format=arrow",
                "--arg",
                "snapshot_id=1",
            ],
            "takes no `snapshot_id` argument",
        ),
        (
            &[
                "operation",
                "record",
                "read-columnar",
                "--name",
                "bad",
                "--arg",
                "path=a.arrow",
                "--arg",
                "format=arrow",
                "--arg",
                "allow_moved_paths=true",
            ],
            "takes no `allow_moved_paths` argument",
        ),
        (
            &[
                "operation",
                "record",
                "read-columnar",
                "--name",
                "bad",
                "--arg",
                "path=d",
                "--arg",
                "format=delta",
                "--arg",
                "snapshot_id=1",
            ],
            "takes no `snapshot_id` argument",
        ),
        (
            &[
                "operation",
                "record",
                "read-columnar",
                "--name",
                "bad",
                "--arg",
                "path=d",
                "--arg",
                "format=delta",
                "--arg",
                "allow_moved_paths=true",
            ],
            "takes no `allow_moved_paths` argument",
        ),
        (
            &[
                "operation",
                "record",
                "read-columnar",
                "--name",
                "bad",
                "--arg",
                "path=d",
                "--arg",
                "format=delta",
                "--arg",
                "version=0",
                "--arg",
                "timestamp=2026-01-01T00:00:00Z",
            ],
            "cannot combine `version` and `timestamp`",
        ),
        (
            &[
                "operation",
                "record",
                "read-columnar",
                "--name",
                "bad",
                "--arg",
                "path=d",
                "--arg",
                "format=delta",
                "--arg",
                "timestamp=   ",
            ],
            "the argument `timestamp` of `read-columnar` is empty or blank",
        ),
        (
            &[
                "operation",
                "record",
                "read-columnar",
                "--name",
                "bad",
                "--arg",
                "path=i",
                "--arg",
                "format=iceberg",
                "--arg",
                "version=0",
            ],
            "takes no `version` argument",
        ),
        (
            &[
                "operation",
                "record",
                "read-columnar",
                "--name",
                "bad",
                "--arg",
                "path=i",
                "--arg",
                "format=iceberg",
                "--arg",
                "snapshot_id=1",
                "--arg",
                "timestamp=2026-01-01T00:00:00Z",
            ],
            "cannot combine `snapshot_id` and `timestamp`",
        ),
        (
            &[
                "operation",
                "record",
                "read-columnar",
                "--name",
                "bad",
                "--arg",
                "path=h",
                "--arg",
                "format=hudi",
            ],
            "hudi",
        ),
        // parse-xml
        (
            &[
                "operation",
                "record",
                "parse-xml",
                "--on",
                "docs",
                "--name",
                "bad",
                "--arg",
                "column=xml_col",
            ],
            "needs the argument `xpath`",
        ),
        (
            &[
                "operation",
                "record",
                "parse-xml",
                "--on",
                "docs",
                "--name",
                "bad",
                "--arg",
                "column=xml_col",
                "--arg",
                "xpath=//a",
            ],
            "needs the argument `into`",
        ),
        (
            &[
                "operation",
                "record",
                "parse-xml",
                "--on",
                "docs",
                "--name",
                "bad",
                "--arg",
                "column=xml_col",
                "--arg",
                "into=a",
            ],
            "needs the argument `xpath`",
        ),
        (
            &[
                "operation",
                "record",
                "parse-xml",
                "--on",
                "docs",
                "--name",
                "bad",
                "--arg",
                "column=xml_col",
                "--arg",
                "xpath=//a",
                "--arg",
                "into=a",
                "--arg",
                r#"fields=[{"name":"b","xpath":"//b"}]"#,
            ],
            "takes no `xpath` argument",
        ),
        (
            &[
                "operation",
                "record",
                "parse-xml",
                "--on",
                "docs",
                "--name",
                "bad",
                "--arg",
                "column=xml_col",
                "--arg",
                r#"fields=[{"name":"Dup","xpath":"//a"},{"name":"dup","xpath":"//b"}]"#,
            ],
            "is in `fields` of `parse-xml` twice",
        ),
        (
            &[
                "operation",
                "record",
                "parse-xml",
                "--on",
                "docs",
                "--name",
                "bad",
                "--arg",
                "column=xml_col",
                "--arg",
                "mode=extract_all",
                "--arg",
                "xpath=//a",
                "--arg",
                "into=a",
                "--arg",
                "type=INTEGER",
            ],
            "takes no `type` argument",
        ),
        (
            &[
                "operation",
                "record",
                "parse-xml",
                "--on",
                "docs",
                "--name",
                "bad",
                "--arg",
                "column=xml_col",
                "--arg",
                "mode=to_json",
                "--arg",
                "into=j",
                "--arg",
                "xpath=//a",
            ],
            "takes no `xpath` argument",
        ),
        (
            &[
                "operation",
                "record",
                "parse-xml",
                "--on",
                "docs",
                "--name",
                "bad",
                "--arg",
                "column=xml_col",
                "--arg",
                "mode=validate",
                "--arg",
                "into=v",
                "--arg",
                r#"namespaces=[{"prefix":"ns","uri":"http://example.com"}]"#,
            ],
            "takes no `namespaces` argument",
        ),
        (
            &[
                "operation",
                "record",
                "parse-xml",
                "--on",
                "docs",
                "--name",
                "bad",
                "--arg",
                "column=xml_col",
                "--arg",
                "xpath=//a",
                "--arg",
                "into=a",
                "--arg",
                r#"namespaces=[{"prefix":"ns","uri":"http://a"},{"prefix":"ns","uri":"http://b"}]"#,
            ],
            "namespace prefix `ns` is in `namespaces` of `parse-xml` twice",
        ),
        // tokenise-text
        (
            &[
                "operation",
                "record",
                "tokenise-text",
                "--on",
                "docs",
                "--name",
                "bad",
                "--arg",
                "column=body",
                "--arg",
                "tokenizer=regex",
            ],
            "needs the argument `pattern`",
        ),
        (
            &[
                "operation",
                "record",
                "tokenise-text",
                "--on",
                "docs",
                "--name",
                "bad",
                "--arg",
                "column=body",
                "--arg",
                "tokenizer=whitespace",
                "--arg",
                "pattern=[a-z]+",
            ],
            "takes no `pattern` argument",
        ),
        (
            &[
                "operation",
                "record",
                "tokenise-text",
                "--on",
                "docs",
                "--name",
                "bad",
                "--arg",
                "column=body",
                "--arg",
                "mode=tokens",
                "--arg",
                "n=2",
            ],
            "takes no `n` argument",
        ),
        (
            &[
                "operation",
                "record",
                "tokenise-text",
                "--on",
                "docs",
                "--name",
                "bad",
                "--arg",
                "column=body",
                "--arg",
                "mode=tokens",
                "--arg",
                "token_column=tok",
                "--arg",
                "position_column=TOK",
            ],
            "must differ",
        ),
        (
            &[
                "operation",
                "record",
                "tokenise-text",
                "--on",
                "docs",
                "--name",
                "bad",
                "--arg",
                "column=body",
                "--arg",
                "mode=stem",
                "--arg",
                "into=s",
            ],
            "needs the argument `stemmer`",
        ),
        (
            &[
                "operation",
                "record",
                "tokenise-text",
                "--on",
                "docs",
                "--name",
                "bad",
                "--arg",
                "column=body",
                "--arg",
                "mode=stem",
                "--arg",
                "into=s",
                "--arg",
                "stemmer=none",
            ],
            "other than `none`",
        ),
        (
            &[
                "operation",
                "record",
                "tokenise-text",
                "--on",
                "docs",
                "--name",
                "bad",
                "--arg",
                "column=body",
                "--arg",
                "mode=stem",
                "--arg",
                "into=s",
                "--arg",
                "stemmer=english",
                "--arg",
                "tokenizer=whitespace",
            ],
            "takes no `tokenizer` argument",
        ),
        (
            &[
                "operation",
                "record",
                "tokenise-text",
                "--on",
                "docs",
                "--name",
                "bad",
                "--arg",
                "column=body",
                "--arg",
                "mode=tfidf",
            ],
            "needs the argument `id_column`",
        ),
        (
            &[
                "operation",
                "record",
                "tokenise-text",
                "--on",
                "docs",
                "--name",
                "bad",
                "--arg",
                "column=body",
                "--arg",
                "mode=tfidf",
                "--arg",
                "id_column=id",
                "--arg",
                "position_column=pos",
            ],
            "takes no `position_column` argument",
        ),
        (
            &[
                "operation",
                "record",
                "tokenise-text",
                "--on",
                "docs",
                "--name",
                "bad",
                "--arg",
                "column=body",
                "--arg",
                "mode=tfidf",
                "--arg",
                "id_column=id",
                "--arg",
                "keep_empty=true",
            ],
            "takes no `keep_empty` argument",
        ),
        (
            &[
                "operation",
                "record",
                "tokenise-text",
                "--on",
                "docs",
                "--name",
                "bad",
                "--arg",
                "column=body",
                "--arg",
                "mode=tfidf",
                "--arg",
                "id_column=id",
                "--arg",
                "token_column=ID",
            ],
            "cannot match `id_column`",
        ),
        (
            &[
                "operation",
                "record",
                "tokenise-text",
                "--on",
                "docs",
                "--name",
                "bad",
                "--arg",
                "column=body",
                "--arg",
                "mode=tfidf",
                "--arg",
                "id_column=id",
                "--arg",
                "token_column=tfidf",
            ],
            "clashes with the fixed metric column `tfidf`",
        ),
        (
            &[
                "operation",
                "record",
                "tokenise-text",
                "--on",
                "docs",
                "--name",
                "bad",
                "--arg",
                "column=body",
                "--arg",
                "mode=tfidf",
                "--arg",
                "id_column=df",
            ],
            "clashes with the fixed metric column `df`",
        ),
        (
            &[
                "operation",
                "record",
                "tokenise-text",
                "--on",
                "docs",
                "--name",
                "bad",
                "--arg",
                "column=body",
                "--arg",
                "mode=ngrams",
                "--arg",
                "n=1",
            ],
            "`n`",
        ),
        (
            &[
                "operation",
                "record",
                "tokenise-text",
                "--on",
                "docs",
                "--name",
                "bad",
                "--arg",
                "column=body",
                "--arg",
                "min_length=0",
            ],
            "`min_length`",
        ),
    ];

    for (cmd, expected) in bad_commands {
        let err = p.refuse(cmd);
        assert!(
            err.contains(expected),
            "arc {cmd:?} refusal did not mention {expected:?}:\n{err}"
        );
    }
    assert_eq!(
        p.raw_manifest(),
        manifest_before,
        "refused recordings must leave arcform.yaml untouched"
    );
}

#[test]
fn read_columnar_parquet_runs_end_to_end_with_options_and_globs() {
    let p = Protocol::new();
    let single = p.dir.join("data/single.parquet");
    let part_au = p.dir.join("data/hive/region=au/part.parquet");
    let part_nz = p.dir.join("data/hive/region=nz/part.parquet");
    fs::create_dir_all(part_au.parent().unwrap()).unwrap();
    fs::create_dir_all(part_nz.parent().unwrap()).unwrap();

    let writer = duckdb::Connection::open_in_memory().unwrap();
    writer
        .execute_batch(&format!(
            "COPY (SELECT 1::INTEGER AS id, 'alpha' AS label UNION ALL SELECT 2, 'beta') \
             TO '{}' (FORMAT parquet);\n\
             COPY (SELECT 10::INTEGER AS id, 'sydney' AS city) \
             TO '{}' (FORMAT parquet);\n\
             COPY (SELECT 20::INTEGER AS id, 'auckland' AS city, 99::INTEGER AS extra) \
             TO '{}' (FORMAT parquet);",
            sql_path(&single),
            sql_path(&part_au),
            sql_path(&part_nz),
        ))
        .unwrap();

    p.ok(&[
        "operation",
        "record",
        "read-columnar",
        "--name",
        "pq_single",
        "--arg",
        "path=data/single.parquet",
        "--arg",
        "format=parquet",
        "--arg",
        "filename=true",
        "--arg",
        "file_row_number=true",
    ]);
    p.ok(&[
        "operation",
        "record",
        "read-columnar",
        "--name",
        "pq_hive",
        "--arg",
        "path=data/hive/*/*.parquet",
        "--arg",
        "format=parquet",
        "--arg",
        "filename=true",
        "--arg",
        "hive_partitioning=true",
        "--arg",
        "union_by_name=true",
        "--arg",
        "file_row_number=true",
    ]);

    assert!(p.step_extensions("pq_single").is_empty());
    assert!(p.step_extensions("pq_hive").is_empty());

    p.ok(&["run"]);

    let db = p.db();
    let single_rows: Vec<(i32, String, i64, String)> = db
        .prepare("SELECT id, label, file_row_number, filename FROM pq_single ORDER BY id")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(single_rows.len(), 2);
    assert_eq!(
        (
            single_rows[0].0,
            single_rows[0].1.as_str(),
            single_rows[0].2
        ),
        (1, "alpha", 0)
    );
    assert_eq!(
        (
            single_rows[1].0,
            single_rows[1].1.as_str(),
            single_rows[1].2
        ),
        (2, "beta", 1)
    );
    assert!(single_rows[0].3.ends_with("single.parquet"));

    let hive_rows: Vec<(i32, String, Option<i32>, String, i64, String)> = db
        .prepare(
            "SELECT id, city, extra, region, file_row_number, filename \
             FROM pq_hive ORDER BY id",
        )
        .unwrap()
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
        .map(Result::unwrap)
        .collect();
    assert_eq!(hive_rows.len(), 2);
    assert_eq!(
        (
            hive_rows[0].0,
            hive_rows[0].1.as_str(),
            hive_rows[0].2,
            hive_rows[0].3.as_str(),
            hive_rows[0].4,
        ),
        (10, "sydney", None, "au", 0)
    );
    assert_eq!(
        (
            hive_rows[1].0,
            hive_rows[1].1.as_str(),
            hive_rows[1].2,
            hive_rows[1].3.as_str(),
            hive_rows[1].4,
        ),
        (20, "auckland", Some(99), "nz", 0)
    );
    assert!(hive_rows[0].5.contains("region=au"));
    assert!(hive_rows[1].5.contains("region=nz"));
    drop(db);

    // Second unchanged run skips both steps.
    p.assert_rerun_skips_all(&["pq_single", "pq_hive"]);
}

#[test]
fn tokenise_text_core_sql_tokens_ngrams_tfidf_and_column_clash() {
    let p = Protocol::new();
    p.add_sql_step(
        "seed_docs",
        "models/00_seed_docs.sql",
        "\
CREATE OR REPLACE TABLE docs AS
SELECT * FROM (VALUES
    (1, 'Café für été   Running!'),
    (2, 'alpha beta gamma alpha'),
    (2, 'beta delta'),
    (3, ''),
    (4, NULL::VARCHAR),
    (NULL::INTEGER, 'orphan text')
) AS t(doc_id, body);
",
    );

    // 1. whitespace tokens with lowercase, strip_accents, accented stop_words, min_length.
    p.ok(&[
        "operation",
        "record",
        "tokenise-text",
        "--on",
        "docs",
        "--name",
        "tok_ws",
        "--arg",
        "column=body",
        "--arg",
        "tokenizer=whitespace",
        "--arg",
        "lowercase=true",
        "--arg",
        "strip_accents=true",
        "--arg",
        "stop_words=für,été",
        "--arg",
        "min_length=4",
    ]);

    // 2. regex tokens with keep_empty=true preserving empty string and NULL rows.
    p.ok(&[
        "operation",
        "record",
        "tokenise-text",
        "--on",
        "docs",
        "--name",
        "tok_regex_keep",
        "--arg",
        "column=body",
        "--arg",
        "tokenizer=regex",
        "--arg",
        "pattern=[a-z]+",
        "--arg",
        "strip_accents=true",
        "--arg",
        "keep_empty=true",
        "--arg",
        "token_column=word",
        "--arg",
        "position_column=pos",
    ]);

    // 3. ngrams (bigrams with keep_empty=false and trigrams with keep_empty=true).
    p.ok(&[
        "operation",
        "record",
        "tokenise-text",
        "--on",
        "docs",
        "--name",
        "ng_bi",
        "--arg",
        "column=body",
        "--arg",
        "mode=ngrams",
        "--arg",
        "tokenizer=whitespace",
        "--arg",
        "n=2",
    ]);
    p.ok(&[
        "operation",
        "record",
        "tokenise-text",
        "--on",
        "docs",
        "--name",
        "ng_tri_keep",
        "--arg",
        "column=body",
        "--arg",
        "mode=ngrams",
        "--arg",
        "tokenizer=whitespace",
        "--arg",
        "n=3",
        "--arg",
        "keep_empty=true",
    ]);

    // 4. tfidf with regex tokenizer.
    p.ok(&[
        "operation",
        "record",
        "tokenise-text",
        "--on",
        "docs",
        "--name",
        "doc_tfidf",
        "--arg",
        "column=body",
        "--arg",
        "mode=tfidf",
        "--arg",
        "tokenizer=regex",
        "--arg",
        "pattern=[a-z]+",
        "--arg",
        "strip_accents=true",
        "--arg",
        "id_column=doc_id",
        "--arg",
        "token_column=term",
    ]);

    for step in [
        "tok_ws",
        "tok_regex_keep",
        "ng_bi",
        "ng_tri_keep",
        "doc_tfidf",
    ] {
        assert!(
            p.step_extensions(step).is_empty(),
            "core-SQL step `{step}` must declare no extensions"
        );
    }

    p.ok(&["run"]);

    let db = p.db();

    // Accented stop words ("für", "été") must be dropped after lower(strip_accents(...));
    // doc 1 yields only "cafe" (pos 1) and "running!" (pos 2). Empty/NULL docs 3 & 4 dropped.
    let doc1_ws: Vec<(i64, String)> = db
        .prepare("SELECT position, token FROM tok_ws WHERE doc_id = 1 ORDER BY position")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(
        doc1_ws,
        vec![(1, "cafe".to_string()), (2, "running!".to_string())]
    );
    let empty_count: i64 = db
        .query_row(
            "SELECT count(*) FROM tok_ws WHERE doc_id IN (3, 4)",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(empty_count, 0);

    // keep_empty=true preserves docs 3 (empty) and 4 (NULL) with NULL pos and word.
    let kept_empty: Vec<(i32, Option<i64>, Option<String>)> = db
        .prepare(
            "SELECT doc_id, pos, word FROM tok_regex_keep WHERE doc_id IN (3, 4) ORDER BY doc_id",
        )
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(kept_empty, vec![(3, None, None), (4, None, None)]);

    // Bigrams on doc 2 ("alpha beta gamma alpha" and "beta delta").
    let doc2_bi: Vec<(String, i64, String)> = db
        .prepare("SELECT body, position, token FROM ng_bi WHERE doc_id = 2 ORDER BY body, position")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(
        doc2_bi,
        vec![
            (
                "alpha beta gamma alpha".to_string(),
                1,
                "alpha beta".to_string()
            ),
            (
                "alpha beta gamma alpha".to_string(),
                2,
                "beta gamma".to_string()
            ),
            (
                "alpha beta gamma alpha".to_string(),
                3,
                "gamma alpha".to_string()
            ),
            ("beta delta".to_string(), 1, "beta delta".to_string()),
        ]
    );

    // Trigrams with keep_empty=true: "beta delta" has only 2 tokens (< 3), so it
    // survives with (NULL, NULL) alongside empty/NULL docs.
    let short_tri: Vec<(Option<i64>, Option<String>)> = db
        .prepare("SELECT position, token FROM ng_tri_keep WHERE body = 'beta delta'")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(short_tri, vec![(None, None)]);

    // TF-IDF: 4 distinct non-null doc_ids (1, 2, 3, 4); NULL doc_id excluded.
    let null_ids: i64 = db
        .query_row(
            "SELECT count(*) FROM doc_tfidf WHERE doc_id IS NULL",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(null_ids, 0);

    // Doc 2 combines both rows ("alpha beta gamma alpha" + "beta delta"): 6 tokens total,
    // alpha=2, beta=2, delta=1, gamma=1. Each appears in df=1 of total_docs=4.
    let doc2_tfidf: Vec<(String, i64, f64, i64, f64, f64)> = db
        .prepare(
            "SELECT term, term_count, tf, df, idf, tfidf \
             FROM doc_tfidf WHERE doc_id = 2 ORDER BY term",
        )
        .unwrap()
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
        .map(Result::unwrap)
        .collect();
    let expected_idf = (4.0_f64 / 1.0_f64).ln();
    let expected_terms = [
        ("alpha", 2_i64, 2.0 / 6.0),
        ("beta", 2_i64, 2.0 / 6.0),
        ("delta", 1_i64, 1.0 / 6.0),
        ("gamma", 1_i64, 1.0 / 6.0),
    ];
    assert_eq!(doc2_tfidf.len(), expected_terms.len());
    for ((term, cnt, tf, df, idf, tfidf), (e_term, e_cnt, e_tf)) in
        doc2_tfidf.iter().zip(expected_terms.iter())
    {
        assert_eq!(term, e_term);
        assert_eq!(cnt, e_cnt);
        assert_eq!(*df, 1);
        assert!((tf - e_tf).abs() < 1e-12, "tf mismatch for {term}: {tf}");
        assert!(
            (idf - expected_idf).abs() < 1e-12,
            "idf mismatch for {term}: {idf}"
        );
        assert!(
            (tfidf - e_tf * expected_idf).abs() < 1e-12,
            "tfidf mismatch for {term}: {tfidf}"
        );
    }

    // Column-clash refusal: if the source table already has a `token` column,
    // `ALTER TABLE ... RENAME COLUMN __arc_tok_val TO token` fails cleanly and
    // rolls back instead of silently suffixing `token_1`.
    let clash = Protocol::new();
    clash.add_sql_step(
        "seed_clash",
        "models/00_seed_clash.sql",
        "CREATE OR REPLACE TABLE clash_src AS SELECT 'already' AS token, 'a b' AS body;\n",
    );
    clash.ok(&[
        "operation",
        "record",
        "tokenise-text",
        "--on",
        "clash_src",
        "--name",
        "clash_out",
        "--arg",
        "column=body",
        "--arg",
        "tokenizer=whitespace",
    ]);
    clash.assert_column_clash_rollback("clash_out", "token");
}

// ============================================================ Live DuckDB v2.0.1 tests

#[test]
#[ignore = "needs a DuckDB 2.0.1 CLI with network access; ci.yml's test-duckdb-lineage job runs it"]
fn live_read_columnar_avro_orc_and_arrow() {
    let p = Protocol::live();
    let avro_path = p.dir.join("data/items.avro");
    let orc_path = p.dir.join("data/items.orc");
    let arrow_file = p.dir.join("data/single.arrow");
    let arrow_stream = p.dir.join("data/stream.arrows");
    let arrow_y1 = p.dir.join("data/arrow_hive/yr=2025/a.arrow");
    let arrow_y2 = p.dir.join("data/arrow_hive/yr=2026/b.arrow");
    fs::create_dir_all(arrow_y1.parent().unwrap()).unwrap();
    fs::create_dir_all(arrow_y2.parent().unwrap()).unwrap();

    run_duckdb_cli(&format!(
        "LOAD avro; LOAD orc; LOAD nanoarrow;\n\
         COPY (SELECT 1::INTEGER AS id, 'alpha' AS label UNION ALL SELECT 2, 'beta') TO '{}' (FORMAT avro);\n\
         COPY (SELECT 10::INTEGER AS id, 'orc_a' AS label UNION ALL SELECT 20, 'orc_b') TO '{}' (FORMAT orc);\n\
         COPY (SELECT 100::INTEGER AS id, 'ipc_file' AS label) TO '{}' (FORMAT arrow);\n\
         COPY (SELECT 200::INTEGER AS id, 'ipc_stream' AS label) TO '{}' (FORMAT arrows);\n\
         COPY (SELECT 1::INTEGER AS id, 'first' AS tag) TO '{}' (FORMAT arrow);\n\
         COPY (SELECT 2::INTEGER AS id, 'second' AS tag) TO '{}' (FORMAT arrow);",
        sql_path(&avro_path),
        sql_path(&orc_path),
        sql_path(&arrow_file),
        sql_path(&arrow_stream),
        sql_path(&arrow_y1),
        sql_path(&arrow_y2),
    ));

    p.ok(&[
        "operation",
        "record",
        "read-columnar",
        "--name",
        "avro_tbl",
        "--arg",
        "path=data/items.avro",
        "--arg",
        "format=avro",
        "--arg",
        "filename=true",
    ]);
    p.ok(&[
        "operation",
        "record",
        "read-columnar",
        "--name",
        "orc_tbl",
        "--arg",
        "path=data/items.orc",
        "--arg",
        "format=orc",
    ]);
    p.ok(&[
        "operation",
        "record",
        "read-columnar",
        "--name",
        "arrow_file_tbl",
        "--arg",
        "path=data/single.arrow",
        "--arg",
        "format=arrow",
    ]);
    p.ok(&[
        "operation",
        "record",
        "read-columnar",
        "--name",
        "arrow_stream_tbl",
        "--arg",
        "path=data/stream.arrows",
        "--arg",
        "format=arrow",
    ]);
    p.ok(&[
        "operation",
        "record",
        "read-columnar",
        "--name",
        "arrow_hive_tbl",
        "--arg",
        "path=data/arrow_hive/*/*.arrow",
        "--arg",
        "format=arrow",
        "--arg",
        "hive_partitioning=true",
        "--arg",
        "filename=true",
    ]);

    p.ok(&["run"]);

    let db = p.db();

    let avro_rows: Vec<(i32, String, String)> = db
        .prepare("SELECT id, label, filename FROM avro_tbl ORDER BY id")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(avro_rows.len(), 2);
    assert_eq!((avro_rows[0].0, avro_rows[0].1.as_str()), (1, "alpha"));
    assert_eq!((avro_rows[1].0, avro_rows[1].1.as_str()), (2, "beta"));
    assert!(avro_rows[0].2.ends_with("items.avro"));

    // ORC writer in duckdb_orc writes positional columns (column_0, column_1).
    let orc_rows: Vec<(i32, String)> = db
        .prepare("SELECT * FROM orc_tbl ORDER BY 1")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(
        orc_rows,
        vec![(10, "orc_a".to_string()), (20, "orc_b".to_string())]
    );

    let arrow_file_row: (i32, String) = db
        .query_row("SELECT id, label FROM arrow_file_tbl", [], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .unwrap();
    assert_eq!(arrow_file_row, (100, "ipc_file".to_string()));

    let arrow_stream_row: (i32, String) = db
        .query_row("SELECT id, label FROM arrow_stream_tbl", [], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .unwrap();
    assert_eq!(arrow_stream_row, (200, "ipc_stream".to_string()));

    let arrow_hive_rows: Vec<(i32, String, i64, String)> = db
        .prepare("SELECT id, tag, yr::BIGINT, filename FROM arrow_hive_tbl ORDER BY id")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(arrow_hive_rows.len(), 2);
    assert_eq!(
        (
            arrow_hive_rows[0].0,
            arrow_hive_rows[0].1.as_str(),
            arrow_hive_rows[0].2
        ),
        (1, "first", 2025)
    );
    assert_eq!(
        (
            arrow_hive_rows[1].0,
            arrow_hive_rows[1].1.as_str(),
            arrow_hive_rows[1].2
        ),
        (2, "second", 2026)
    );
    assert!(arrow_hive_rows[0].3.contains("yr=2025"));
}

#[test]
#[ignore = "needs a DuckDB 2.0.1 CLI with network access; ci.yml's test-duckdb-lineage job runs it"]
fn live_read_columnar_delta_time_travel_and_incremental_skip() {
    let p = Protocol::live();
    let delta_dir = p.dir.join("data/delta_tbl");
    let log_dir = delta_dir.join("_delta_log");
    fs::create_dir_all(&log_dir).unwrap();

    let part0 = delta_dir.join("part-0.parquet");
    let part1 = delta_dir.join("part-1.parquet");
    run_duckdb_cli(&format!(
        "COPY (SELECT 1::INTEGER AS id, 'v0_row' AS label) TO '{}' (FORMAT parquet);\n\
         COPY (SELECT 2::INTEGER AS id, 'v1_row' AS label) TO '{}' (FORMAT parquet);",
        sql_path(&part0),
        sql_path(&part1),
    ));

    let s0 = fs::metadata(&part0).unwrap().len();
    let s1 = fs::metadata(&part1).unwrap().len();
    let schema_str = serde_json::json!({
        "type": "struct",
        "fields": [
            {"name": "id", "type": "integer", "nullable": true, "metadata": {}},
            {"name": "label", "type": "string", "nullable": true, "metadata": {}},
        ]
    })
    .to_string();

    let commit0 = [
        serde_json::json!({"commitInfo": {"timestamp": 1_700_000_000_000_i64, "operation": "WRITE"}})
            .to_string(),
        serde_json::json!({"protocol": {"minReaderVersion": 1, "minWriterVersion": 2}}).to_string(),
        serde_json::json!({
            "metaData": {
                "id": "delta-test-table",
                "format": {"provider": "parquet", "options": {}},
                "schemaString": schema_str,
                "partitionColumns": [],
                "configuration": {},
                "createdTime": 1_700_000_000_000_i64,
            }
        })
        .to_string(),
        serde_json::json!({
            "add": {
                "path": "part-0.parquet",
                "partitionValues": {},
                "size": s0,
                "modificationTime": 1_700_000_000_000_i64,
                "dataChange": true,
            }
        })
        .to_string(),
    ]
    .join("\n")
        + "\n";

    let commit1 = [
        serde_json::json!({"commitInfo": {"timestamp": 1_750_000_000_000_i64, "operation": "WRITE"}})
            .to_string(),
        serde_json::json!({
            "add": {
                "path": "part-1.parquet",
                "partitionValues": {},
                "size": s1,
                "modificationTime": 1_750_000_000_000_i64,
                "dataChange": true,
            }
        })
        .to_string(),
    ]
    .join("\n")
        + "\n";

    let log0 = log_dir.join("00000000000000000000.json");
    let log1 = log_dir.join("00000000000000000001.json");
    fs::write(&log0, commit0).unwrap();
    fs::write(&log1, commit1).unwrap();
    File::open(&log0)
        .unwrap()
        .set_modified(UNIX_EPOCH + Duration::from_secs(1_700_000_000))
        .unwrap();
    File::open(&log1)
        .unwrap()
        .set_modified(UNIX_EPOCH + Duration::from_secs(1_750_000_000))
        .unwrap();

    p.ok(&[
        "operation",
        "record",
        "read-columnar",
        "--name",
        "delta_cur",
        "--arg",
        "path=data/delta_tbl",
        "--arg",
        "format=delta",
        "--arg",
        "filename=true",
        "--arg",
        "file_row_number=true",
    ]);
    p.ok(&[
        "operation",
        "record",
        "read-columnar",
        "--name",
        "delta_v0",
        "--arg",
        "path=data/delta_tbl",
        "--arg",
        "format=delta",
        "--arg",
        "version=0",
    ]);
    p.ok(&[
        "operation",
        "record",
        "read-columnar",
        "--name",
        "delta_ts",
        "--arg",
        "path=data/delta_tbl",
        "--arg",
        "format=delta",
        "--arg",
        "timestamp=2024-01-01T00:00:00Z",
    ]);

    p.ok(&["run"]);

    let db = p.db();
    let query_rows = |table: &str| -> Vec<(i32, String)> {
        db.prepare(&format!("SELECT id, label FROM {table} ORDER BY id"))
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    };

    assert_eq!(
        query_rows("delta_cur"),
        vec![(1, "v0_row".to_string()), (2, "v1_row".to_string())]
    );
    let delta_meta: Vec<(i32, i64, String)> = db
        .prepare("SELECT id, file_row_number, filename FROM delta_cur ORDER BY id")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(delta_meta.len(), 2);
    assert_eq!((delta_meta[0].0, delta_meta[0].1), (1, 0));
    assert_eq!((delta_meta[1].0, delta_meta[1].1), (2, 0));
    assert!(delta_meta[0].2.ends_with("part-0.parquet"));
    assert!(delta_meta[1].2.ends_with("part-1.parquet"));
    assert_eq!(query_rows("delta_v0"), vec![(1, "v0_row".to_string())]);
    assert_eq!(query_rows("delta_ts"), vec![(1, "v0_row".to_string())]);
    drop(db);

    // Unchanged second run skips all three steps (directory hashing works).
    p.assert_rerun_skips_all(&["delta_cur", "delta_v0", "delta_ts"]);
}

#[test]
#[ignore = "needs a DuckDB 2.0.1 CLI with network access; ci.yml's test-duckdb-lineage job runs it"]
fn live_read_columnar_iceberg_moved_paths_and_snapshot_time_travel() {
    let p = Protocol::live();
    let stage = tempfile::tempdir().unwrap();
    let ice1 = stage.path().join("ice1");
    let ice2 = stage.path().join("ice2");

    run_duckdb_cli(&format!(
        "LOAD iceberg;\n\
         COPY (SELECT 1::INTEGER AS id, 'snap1' AS label) TO '{}' (FORMAT iceberg);\n\
         COPY (SELECT 1::INTEGER AS id, 'snap1' AS label UNION ALL SELECT 2, 'snap2') TO '{}' (FORMAT iceberg);",
        sql_path(&ice1),
        sql_path(&ice2),
    ));

    let find_metadata_json = |dir: &Path| -> PathBuf {
        fs::read_dir(dir.join("metadata"))
            .unwrap()
            .map(|e| e.unwrap().path())
            .find(|p| p.to_string_lossy().ends_with(".metadata.json"))
            .expect("iceberg metadata.json")
    };
    let meta1_path = find_metadata_json(&ice1);
    let meta2_path = find_metadata_json(&ice2);

    // Copy snapshot 1's data and avro manifest files into ice2, then combine
    // both snapshots in ice2's metadata JSON with deterministic IDs & times.
    for entry in fs::read_dir(ice1.join("data")).unwrap() {
        let src = entry.unwrap().path();
        fs::copy(&src, ice2.join("data").join(src.file_name().unwrap())).unwrap();
    }
    for entry in fs::read_dir(ice1.join("metadata")).unwrap() {
        let src = entry.unwrap().path();
        if src.extension().and_then(|e| e.to_str()) == Some("avro") {
            fs::copy(&src, ice2.join("metadata").join(src.file_name().unwrap())).unwrap();
        }
    }

    let j1: Value = serde_json::from_str(&fs::read_to_string(&meta1_path).unwrap()).unwrap();
    let mut j2: Value = serde_json::from_str(&fs::read_to_string(&meta2_path).unwrap()).unwrap();

    let mut snap1 = j1["snapshots"][0].clone();
    snap1["snapshot-id"] = serde_json::json!(1001_i64);
    snap1["timestamp-ms"] = serde_json::json!(1_700_000_000_000_i64);
    let ml1 = snap1["manifest-list"]
        .as_str()
        .unwrap()
        .replace("/ice1/", "/ice2/");
    snap1["manifest-list"] = serde_json::json!(ml1);

    let mut snap2 = j2["snapshots"][0].clone();
    snap2["snapshot-id"] = serde_json::json!(2002_i64);
    snap2["timestamp-ms"] = serde_json::json!(1_750_000_000_000_i64);
    snap2["sequence-number"] = serde_json::json!(2);
    snap2["parent-snapshot-id"] = serde_json::json!(1001_i64);

    j2["current-snapshot-id"] = serde_json::json!(2002_i64);
    j2["last-sequence-number"] = serde_json::json!(2);
    j2["snapshots"] = serde_json::json!([snap1, snap2]);
    j2["snapshot-log"] = serde_json::json!([
        {"timestamp-ms": 1_700_000_000_000_i64, "snapshot-id": 1001_i64},
        {"timestamp-ms": 1_750_000_000_000_i64, "snapshot-id": 2002_i64},
    ]);
    j2["refs"] = serde_json::json!({"main": {"snapshot-id": 2002_i64, "type": "branch"}});
    fs::write(&meta2_path, serde_json::to_string_pretty(&j2).unwrap()).unwrap();

    // Relocate the Iceberg directory into the protocol under a brand-new path
    // so `allow_moved_paths = true` is genuinely exercised.
    let dest = p.dir.join("data/ice_moved");
    copy_dir_recursive(&ice2, &dest);

    p.ok(&[
        "operation",
        "record",
        "read-columnar",
        "--name",
        "ice_cur",
        "--arg",
        "path=data/ice_moved",
        "--arg",
        "format=iceberg",
        "--arg",
        "allow_moved_paths=true",
    ]);
    p.ok(&[
        "operation",
        "record",
        "read-columnar",
        "--name",
        "ice_snap1",
        "--arg",
        "path=data/ice_moved",
        "--arg",
        "format=iceberg",
        "--arg",
        "snapshot_id=1001",
        "--arg",
        "allow_moved_paths=true",
    ]);
    p.ok(&[
        "operation",
        "record",
        "read-columnar",
        "--name",
        "ice_ts1",
        "--arg",
        "path=data/ice_moved",
        "--arg",
        "format=iceberg",
        "--arg",
        "timestamp=2024-01-01T00:00:00Z",
        "--arg",
        "allow_moved_paths=true",
    ]);

    p.ok(&["run"]);

    let db = p.db();
    let query_rows = |table: &str| -> Vec<(i32, String)> {
        db.prepare(&format!("SELECT id, label FROM {table} ORDER BY id"))
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    };

    assert_eq!(
        query_rows("ice_cur"),
        vec![(1, "snap1".to_string()), (2, "snap2".to_string())]
    );
    assert_eq!(query_rows("ice_snap1"), vec![(1, "snap1".to_string())]);
    assert_eq!(query_rows("ice_ts1"), vec![(1, "snap1".to_string())]);
    drop(db);

    p.assert_rerun_skips_all(&["ice_cur", "ice_snap1", "ice_ts1"]);
}

fn copy_dir_recursive(src: &Path, dst: &Path) {
    fs::create_dir_all(dst).unwrap();
    for entry in fs::read_dir(src).unwrap() {
        let entry = entry.unwrap();
        let path = entry.path();
        let target = dst.join(entry.file_name());
        if path.is_dir() {
            copy_dir_recursive(&path, &target);
        } else {
            fs::copy(&path, &target).unwrap();
        }
    }
}

/// `read-elements` over a page a browser would mend, over namespaced XML whose declaration
/// names an encoding, and over a file that is not XML, which must fail.
#[test]
#[ignore = "needs a DuckDB 2.0.1 CLI with network access; ci.yml's test-duckdb-lineage job runs it"]
fn live_read_elements_reads_pages_and_documents_in_order() {
    let p = Protocol::live();
    p.write_file(
        "page.html",
        "<table><tr><th>Beer<tr class=r><td>Ale &amp; co<td><a href='/ale'>3</a>\
         <tr class=r><td>Stout<td></table><p>unclosed"
            .as_bytes(),
    );
    // More than nine rows, so an order kept as text would show.
    let items: String = (1..=11)
        .map(|n| format!("<item id=\"{n}\"><name>caf\u{e9} {n}</name></item>"))
        .collect();
    p.write_file(
        "docs/a.xml",
        format!("\u{feff}<?xml version=\"1.0\" encoding=\"ISO-8859-1\"?>\n<list xmlns=\"urn:x\">{items}</list>").as_bytes(),
    );
    p.write_file(
        "docs/b.xml",
        "<list xmlns=\"urn:x\"><item id=\"12\"/></list>".as_bytes(),
    );
    // The text is not what these declarations say it is, in ways a parser would refuse.
    for (id, encoding) in [(13, "US-ASCII"), (14, "UTF-16")] {
        p.write_file(
            &format!("docs/c{id}.xml"),
            format!("<?xml version=\"1.0\" encoding=\"{encoding}\"?>\n<list xmlns=\"urn:x\"><item id=\"{id}\"><name>caf\u{e9} {id}</name></item></list>").as_bytes(),
        );
    }
    p.write_file("bad.xml", b"<list><item>");
    let record = |name: &str, args: &[&str]| {
        let mut all = vec!["operation", "record", "read-elements", "--name", name];
        for arg in args {
            all.extend(["--arg", arg]);
        }
        p.ok(&all);
    };
    record(
        "beers",
        &[
            "path=page.html",
            "format=html",
            "rows=//tr[@class=\"r\"]",
            r#"fields=[{"name":"it's","path":"td[1]"},{"name":"link","path":"td[2]/a/@href"},{"name":"price","path":"td[2]","type":"INTEGER"}]"#,
        ],
    );
    record(
        "items",
        &[
            "path=docs/*.xml",
            "format=xml",
            "rows=//x:item",
            r#"fields=[{"name":"id","path":"@id","type":"INTEGER"},{"name":"name","path":"x:name"}]"#,
            r#"namespaces=[{"prefix":"x","uri":"urn:x"}]"#,
        ],
    );
    p.ok(&["run"]);

    let db = p.db();
    let beers: Vec<(String, Option<String>, Option<i32>)> = db
        .prepare("SELECT * FROM beers")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(
        beers,
        [
            ("Ale & co".to_string(), Some("/ale".to_string()), Some(3)),
            ("Stout".to_string(), None, None),
        ]
    );
    let items: Vec<(i32, Option<String>)> = db
        .prepare("SELECT * FROM items")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    let mut expected: Vec<(i32, Option<String>)> = (1..=11)
        .map(|n| (n, Some(format!("caf\u{e9} {n}"))))
        .collect();
    expected.push((12, None));
    expected.extend([13, 14].map(|n| (n, Some(format!("caf\u{e9} {n}")))));
    assert_eq!(items, expected);
    drop(db);

    record(
        "broken",
        &[
            "path=bad.xml",
            "format=xml",
            "rows=//item",
            r#"fields=[{"name":"a","path":"."}]"#,
        ],
    );
    for bad in [
        "<list><item>",
        "<?xml versoin=\"1.0\" encoding=\"UTF-8\"?><list><item>a</item></list>",
    ] {
        p.write_file("bad.xml", bad.as_bytes());
        let out = p.arc(&["run"]);
        assert!(!out.status.success(), "{bad}");
        let said = String::from_utf8_lossy(&out.stdout).into_owned()
            + &String::from_utf8_lossy(&out.stderr);
        assert!(said.contains("is not well-formed XML"), "{said}");
    }
}

#[test]
#[ignore = "needs a DuckDB 2.0.1 CLI with network access; ci.yml's test-duckdb-lineage job runs it"]
fn live_parse_xml_all_six_modes_namespaces_nulls_and_clash_rollback() {
    let p = Protocol::live();
    p.add_sql_step(
        "seed_xml",
        "models/00_seed_xml.sql",
        "\
CREATE OR REPLACE TABLE raw_xml AS
SELECT * FROM (VALUES
    (1, '<order id=\"o1\"><title>Widget</title><qty>3</qty><tag>sale</tag><tag>new</tag><item sku=\"A\" color=\"red\"/></order>'),
    (2, '<ns:order xmlns:ns=\"http://example.com/ns\"><ns:title>Gadget</ns:title><ns:qty>7</ns:qty></ns:order>'),
    (3, '<broken><unclosed>'),
    (4, NULL::VARCHAR),
    (5, '<order><title>EmptyQty</title><qty></qty></order>')
) AS t(id, payload);
",
    );

    // 1a. extract single untyped
    p.ok(&[
        "operation",
        "record",
        "parse-xml",
        "--on",
        "raw_xml",
        "--name",
        "xml_extract_single",
        "--arg",
        "column=payload",
        "--arg",
        "xpath=//title",
        "--arg",
        "into=title",
    ]);

    // 1b. extract single typed INTEGER (empty <qty></qty> becomes NULL, not cast error)
    p.ok(&[
        "operation",
        "record",
        "parse-xml",
        "--on",
        "raw_xml",
        "--name",
        "xml_extract_typed",
        "--arg",
        "column=payload",
        "--arg",
        "xpath=//qty",
        "--arg",
        "into=qty",
        "--arg",
        "type=INTEGER",
    ]);

    // 1c. extract multi-fields + namespaces + keep_source=false
    p.ok(&[
        "operation",
        "record",
        "parse-xml",
        "--on",
        "raw_xml",
        "--name",
        "xml_extract_ns",
        "--arg",
        "column=payload",
        "--arg",
        r#"fields=[{"name":"ns_title","xpath":"//ns:title"},{"name":"ns_qty","xpath":"//ns:qty","type":"INTEGER"}]"#,
        "--arg",
        r#"namespaces=[{"prefix":"ns","uri":"http://example.com/ns"}]"#,
        "--arg",
        "keep_source=false",
    ]);

    // 2. extract_all
    p.ok(&[
        "operation",
        "record",
        "parse-xml",
        "--on",
        "raw_xml",
        "--name",
        "xml_extract_all",
        "--arg",
        "column=payload",
        "--arg",
        "mode=extract_all",
        "--arg",
        "xpath=//tag",
        "--arg",
        "into=tags",
    ]);

    // 3. extract_elements
    p.ok(&[
        "operation",
        "record",
        "parse-xml",
        "--on",
        "raw_xml",
        "--name",
        "xml_elements",
        "--arg",
        "column=payload",
        "--arg",
        "mode=extract_elements",
        "--arg",
        "xpath=//item",
        "--arg",
        "into=item_xml",
    ]);

    // 4. attributes
    p.ok(&[
        "operation",
        "record",
        "parse-xml",
        "--on",
        "raw_xml",
        "--name",
        "xml_attrs",
        "--arg",
        "column=payload",
        "--arg",
        "mode=attributes",
        "--arg",
        "xpath=//item",
        "--arg",
        "into=attrs",
    ]);

    // 5. to_json
    p.ok(&[
        "operation",
        "record",
        "parse-xml",
        "--on",
        "raw_xml",
        "--name",
        "xml_json",
        "--arg",
        "column=payload",
        "--arg",
        "mode=to_json",
        "--arg",
        "into=as_json",
    ]);

    // 6. validate
    p.ok(&[
        "operation",
        "record",
        "parse-xml",
        "--on",
        "raw_xml",
        "--name",
        "xml_valid_tbl",
        "--arg",
        "column=payload",
        "--arg",
        "mode=validate",
        "--arg",
        "into=is_valid",
    ]);

    p.ok(&["run"]);

    let db = p.db();

    // 1a. extract single untyped
    let titles: Vec<(i32, Option<String>)> = db
        .prepare("SELECT id, title FROM xml_extract_single ORDER BY id")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(
        titles,
        vec![
            (1, Some("Widget".to_string())),
            (2, None),
            (3, None),
            (4, None),
            (5, Some("EmptyQty".to_string())),
        ]
    );

    // 1b. extract single typed INTEGER
    let qtys: Vec<(i32, Option<i32>)> = db
        .prepare("SELECT id, qty FROM xml_extract_typed ORDER BY id")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(
        qtys,
        vec![(1, Some(3)), (2, None), (3, None), (4, None), (5, None)]
    );

    // 1c. multi-fields + namespaces + keep_source=false
    assert_eq!(
        p.columns("xml_extract_ns"),
        vec!["id", "ns_title", "ns_qty"]
    );
    let ns_rows: Vec<(i32, Option<String>, Option<i32>)> = db
        .prepare("SELECT id, ns_title, ns_qty FROM xml_extract_ns ORDER BY id")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(
        ns_rows,
        vec![
            (1, None, None),
            (2, Some("Gadget".to_string()), Some(7)),
            (3, None, None),
            (4, None, None),
            (5, None, None),
        ]
    );

    // 2. extract_all (row 1 = 'sale,new', row 4 = NULL)
    let all_tags: Vec<(i32, Option<String>)> = db
        .prepare(
            "SELECT id, CASE WHEN tags IS NULL THEN NULL ELSE array_to_string(tags, ',') END \
             FROM xml_extract_all ORDER BY id",
        )
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(all_tags[0], (1, Some("sale,new".to_string())));
    assert_eq!(all_tags[3], (4, None));

    // 3. extract_elements (row 1 contains `<item`, rows 2/3/4/5 are NULL)
    let elems: Vec<(i32, Option<String>)> = db
        .prepare("SELECT id, item_xml FROM xml_elements ORDER BY id")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert!(elems[0].1.as_deref().is_some_and(|s| s.contains("<item")));
    assert_eq!(elems[1].1, None);
    assert_eq!(elems[2].1, None);
    assert_eq!(elems[3].1, None);
    assert_eq!(elems[4].1, None);

    // 4. attributes (row 1 has sku=A and color=red; row 4 is NULL)
    let attrs: Vec<(i32, Option<String>)> = db
        .prepare(
            "SELECT id, CASE WHEN attrs IS NULL THEN NULL ELSE \
             array_to_string(list_transform(attrs, lambda a: a.attribute_name || '=' || a.attribute_value), ',') END \
             FROM xml_attrs ORDER BY id",
        )
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    let row1_attrs = attrs[0].1.as_deref().expect("row 1 attributes");
    assert!(
        row1_attrs.contains("sku=A") && row1_attrs.contains("color=red"),
        "row1_attrs={row1_attrs}"
    );
    assert_eq!(attrs[3], (4, None));

    // 5. to_json (row 1 valid JSON containing Widget, malformed row 3 -> NULL, NULL row 4 -> NULL)
    let jsons: Vec<(i32, Option<String>)> = db
        .prepare("SELECT id, as_json FROM xml_json ORDER BY id")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    let row1_json: Value = serde_json::from_str(jsons[0].1.as_deref().expect("row 1 json"))
        .expect("valid JSON from xml_to_json");
    assert!(row1_json.to_string().contains("Widget"), "{row1_json}");
    assert_eq!(jsons[2], (3, None), "malformed XML must produce NULL");
    assert_eq!(jsons[3], (4, None), "NULL XML must produce NULL");

    // 6. validate (valid -> true, malformed -> false, NULL -> NULL)
    let valids: Vec<(i32, Option<bool>)> = db
        .prepare("SELECT id, is_valid FROM xml_valid_tbl ORDER BY id")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(
        valids,
        vec![
            (1, Some(true)),
            (2, Some(true)),
            (3, Some(false)),
            (4, None),
            (5, Some(true)),
        ]
    );

    // Column-clash rollback: target `into` clashes with existing `title` column.
    let clash = Protocol::live();
    clash.add_sql_step(
        "seed_clash",
        "models/00_seed_clash.sql",
        "CREATE OR REPLACE TABLE xml_clash_src AS SELECT 'existing' AS title, '<root><title>x</title></root>' AS payload;\n",
    );
    clash.ok(&[
        "operation",
        "record",
        "parse-xml",
        "--on",
        "xml_clash_src",
        "--name",
        "xml_clash_out",
        "--arg",
        "column=payload",
        "--arg",
        "xpath=//title",
        "--arg",
        "into=title",
    ]);
    clash.assert_column_clash_rollback("xml_clash_out", "title");
}

#[test]
#[ignore = "needs a DuckDB 2.0.1 CLI with network access; ci.yml's test-duckdb-lineage job runs it"]
fn live_tokenise_text_fts_tokens_stem_ngrams_and_tfidf() {
    let p = Protocol::live();
    p.add_sql_step(
        "seed_docs",
        "models/00_seed_docs.sql",
        "\
CREATE OR REPLACE TABLE docs AS
SELECT * FROM (VALUES
    (1, 'The runners were running, and jumped quickly!'),
    (2, 'Running quickly through the park'),
    (3, ''),
    (4, NULL::VARCHAR)
) AS t(doc_id, body);
CREATE OR REPLACE TABLE words_fr AS
SELECT * FROM (VALUES
    (1, 'Les étés étaient merveilleux'),
    (2, 'running'),
    (3, ''),
    (4, NULL::VARCHAR)
) AS t(id, word);
",
    );

    // 1. standard tokens + English stemmer + stop_words + min_length + keep_empty=true
    p.ok(&[
        "operation",
        "record",
        "tokenise-text",
        "--on",
        "docs",
        "--name",
        "fts_tokens_en",
        "--arg",
        "column=body",
        "--arg",
        "tokenizer=standard",
        "--arg",
        "stemmer=english",
        "--arg",
        "stop_words=the,and,were",
        "--arg",
        "min_length=4",
        "--arg",
        "keep_empty=true",
    ]);

    // 2. standard tokens + French stemmer + strip_accents
    p.ok(&[
        "operation",
        "record",
        "tokenise-text",
        "--on",
        "words_fr",
        "--name",
        "fts_tokens_fr",
        "--arg",
        "column=word",
        "--arg",
        "tokenizer=standard",
        "--arg",
        "stemmer=french",
        "--arg",
        "strip_accents=true",
        "--arg",
        "stop_words=les",
    ]);

    // 3. stem mode: english (keep_source=false) and porter
    p.ok(&[
        "operation",
        "record",
        "tokenise-text",
        "--on",
        "words_fr",
        "--name",
        "fts_stem_en",
        "--arg",
        "column=word",
        "--arg",
        "mode=stem",
        "--arg",
        "stemmer=english",
        "--arg",
        "into=stemmed_en",
        "--arg",
        "keep_source=false",
    ]);
    p.ok(&[
        "operation",
        "record",
        "tokenise-text",
        "--on",
        "words_fr",
        "--name",
        "fts_stem_porter",
        "--arg",
        "column=word",
        "--arg",
        "mode=stem",
        "--arg",
        "stemmer=porter",
        "--arg",
        "into=stemmed_porter",
    ]);

    // 4. ngrams (bigrams + English stemmer)
    p.ok(&[
        "operation",
        "record",
        "tokenise-text",
        "--on",
        "docs",
        "--name",
        "fts_ngrams",
        "--arg",
        "column=body",
        "--arg",
        "mode=ngrams",
        "--arg",
        "tokenizer=standard",
        "--arg",
        "stemmer=english",
        "--arg",
        "stop_words=the,and,were,through",
        "--arg",
        "n=2",
    ]);

    // 5. tfidf (standard + English stemmer)
    p.ok(&[
        "operation",
        "record",
        "tokenise-text",
        "--on",
        "docs",
        "--name",
        "fts_tfidf",
        "--arg",
        "column=body",
        "--arg",
        "mode=tfidf",
        "--arg",
        "tokenizer=standard",
        "--arg",
        "stemmer=english",
        "--arg",
        "stop_words=the,and,were,through",
        "--arg",
        "id_column=doc_id",
        "--arg",
        "token_column=term",
    ]);

    p.ok(&["run"]);

    let db = p.db();

    // 1. doc 1 tokens: runners->runner, running->run, jumped->jump, quickly->quick
    let doc1: Vec<(i64, String)> = db
        .prepare("SELECT position, token FROM fts_tokens_en WHERE doc_id = 1 ORDER BY position")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(
        doc1,
        vec![
            (1, "runner".to_string()),
            (2, "run".to_string()),
            (3, "jump".to_string()),
            (4, "quick".to_string()),
        ]
    );
    // keep_empty=true kept docs 3 & 4 with NULL token and position
    let empty_docs: Vec<(i32, Option<i64>, Option<String>)> = db
        .prepare(
            "SELECT doc_id, position, token FROM fts_tokens_en WHERE doc_id IN (3, 4) ORDER BY doc_id",
        )
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(empty_docs, vec![(3, None, None), (4, None, None)]);

    // 2. French stemmed tokens on row 1 ("Les étés étaient merveilleux" -> drop "les")
    let fr_tokens: Vec<String> = db
        .prepare("SELECT token FROM fts_tokens_fr WHERE id = 1 ORDER BY position")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(fr_tokens.len(), 3, "fr_tokens={fr_tokens:?}");
    assert!(!fr_tokens.contains(&"les".to_string()));

    // 3. stem mode: keep_source=false drops `word`, preserves '' -> '' and NULL -> NULL
    assert_eq!(p.columns("fts_stem_en"), vec!["id", "stemmed_en"]);
    let stem_en: Vec<(i32, Option<String>)> = db
        .prepare("SELECT id, stemmed_en FROM fts_stem_en WHERE id IN (2, 3, 4) ORDER BY id")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(
        stem_en,
        vec![
            (2, Some("run".to_string())),
            (3, Some(String::new())),
            (4, None),
        ]
    );
    let stem_porter: String = db
        .query_row(
            "SELECT stemmed_porter FROM fts_stem_porter WHERE id = 2",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(stem_porter, "run");

    // 4. stemmed bigrams on doc 2 ("Running quickly through the park" -> ["run", "quick", "park"])
    let doc2_ngrams: Vec<(i64, String)> = db
        .prepare("SELECT position, token FROM fts_ngrams WHERE doc_id = 2 ORDER BY position")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(
        doc2_ngrams,
        vec![(1, "run quick".to_string()), (2, "quick park".to_string()),]
    );

    // 5. stemmed TF-IDF: total_docs = 4 (docs 1, 2, 3, 4).
    //    "run" and "quick" appear in both doc 1 and doc 2 (df = 2), while "park"
    //    appears only in doc 2 (df = 1). Doc 2 has 3 terms ("run", "quick", "park").
    let (run_cnt, run_tf, run_df, run_idf, run_tfidf): (i64, f64, i64, f64, f64) = db
        .query_row(
            "SELECT term_count, tf, df, idf, tfidf FROM fts_tfidf WHERE doc_id = 2 AND term = 'run'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )
        .unwrap();
    let expected_tf = 1.0 / 3.0;
    let expected_idf = (4.0_f64 / 2.0_f64).ln();
    assert_eq!(run_cnt, 1);
    assert_eq!(run_df, 2);
    assert!((run_tf - expected_tf).abs() < 1e-12);
    assert!((run_idf - expected_idf).abs() < 1e-12);
    assert!((run_tfidf - expected_tf * expected_idf).abs() < 1e-12);

    // Stem mode column-clash rollback.
    let clash = Protocol::live();
    clash.add_sql_step(
        "seed_clash",
        "models/00_seed_clash.sql",
        "CREATE OR REPLACE TABLE stem_clash_src AS SELECT 'running' AS word, 'exists' AS stemmed;\n",
    );
    clash.ok(&[
        "operation",
        "record",
        "tokenise-text",
        "--on",
        "stem_clash_src",
        "--name",
        "stem_clash_out",
        "--arg",
        "column=word",
        "--arg",
        "mode=stem",
        "--arg",
        "stemmer=english",
        "--arg",
        "into=stemmed",
    ]);
    clash.assert_column_clash_rollback("stem_clash_out", "stemmed");
}

/// Texts whose subject is plain, with the two a model cannot place: no text, and
/// text holding no word.
const HEADLINES: &str = "\
CREATE OR REPLACE TABLE headlines AS
SELECT * FROM (VALUES
    (1, 'The goalkeeper saved a penalty in extra time'),
    (2, 'The bank raised its mortgage rates again'),
    (3, ''),
    (4, NULL::VARCHAR),
    (5, 'The striker scored twice before half time'),
    (6, 'Shares fell as investors sold their stocks')
) AS t(id, body);
CREATE OR REPLACE TABLE labelled AS
SELECT * FROM (VALUES
    ('The match ended two goals to one', 10),
    ('The team won the football league', 10),
    ('The market closed lower on interest rates', 20),
    ('Investors bought shares in the bank', 20),
    ('A text nobody labelled', NULL::INTEGER),
    ('', 20),
    (NULL::VARCHAR, 10)
) AS t(example, topic);
";

impl Protocol {
    fn rows(&self, sql: &str) -> Vec<String> {
        let db = self.db();
        let mut statement = db.prepare(sql).unwrap();
        statement
            .query_map([], |row| row.get::<_, String>(0))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    }

    fn record(&self, operation: &str, on: &str, name: &str, rest: &[&str]) {
        let mut args = vec!["operation", "record", operation, "--on", on, "--name", name];
        args.extend(rest);
        self.ok(&args);
    }
}

#[test]
#[ignore = "needs a DuckDB 2.0.1 CLI with network access; ci.yml's test-duckdb-lineage job runs it"]
fn live_embed_text_places_texts_by_meaning_and_keeps_every_row() {
    let p = Protocol::live();
    p.add_sql_step("seed", "models/00_seed.sql", HEADLINES);
    p.record(
        "embed-text",
        "headlines",
        "vectors",
        &["--arg", "column=body", "--arg", "model_column=made_by"],
    );
    p.ok(&["run"]);

    assert_eq!(p.columns("vectors"), ["id", "body", "embedding", "made_by"]);
    assert_eq!(
        p.rows(
            "SELECT concat_ws('|', id, coalesce(len(embedding)::VARCHAR, 'null'), \
             coalesce((list_dot_product(embedding, embedding) > 0)::VARCHAR, 'null')) \
             FROM vectors ORDER BY id"
        ),
        [
            "1|256|true",
            "2|256|true",
            "3|256|false",
            "4|null|null",
            "5|256|true",
            "6|256|true",
        ]
    );
    assert_eq!(
        p.rows(
            "SELECT DISTINCT concat_ws('|', typeof(embedding), length(made_by)) \
             FROM vectors WHERE embedding IS NOT NULL"
        ),
        ["FLOAT[]|64"]
    );
    // Each text's nearest other text is the one on its own subject.
    assert_eq!(
        p.rows(
            "SELECT a.id || '>' || arg_max(b.id, list_cosine_similarity(a.embedding, b.embedding)) \
             FROM vectors a JOIN vectors b ON a.id <> b.id \
             WHERE a.id IN (1, 2, 5, 6) AND b.id IN (1, 2, 5, 6) GROUP BY a.id ORDER BY a.id"
        ),
        ["1>5", "2>6", "5>1", "6>2"]
    );
    p.assert_rerun_skips_all(&["seed", "vectors"]);
}

#[test]
#[ignore = "needs a DuckDB 2.0.1 CLI with network access; ci.yml's test-duckdb-lineage job runs it"]
fn live_classify_text_learns_from_labels_and_from_typed_categories() {
    let p = Protocol::live();
    p.add_sql_step("seed", "models/00_seed.sql", HEADLINES);
    p.record(
        "train-text-classifier",
        "labelled",
        "topics",
        &["--arg", "column=example", "--arg", "label_column=topic"],
    );
    p.record(
        "classify-text",
        "headlines",
        "by_model",
        &["--read", "model=topics", "--arg", "column=body"],
    );
    p.record(
        "classify-text",
        "headlines",
        "by_name",
        &[
            "--arg",
            "column=body",
            "--arg",
            "categories=football,finance",
            "--arg",
            "into=subject",
            "--arg",
            "score_column=closeness",
        ],
    );
    p.ok(&["run"]);

    assert_eq!(
        p.rows(
            "SELECT concat_ws('|', label, examples, len(centroid), length(model_id)) \
             FROM topics ORDER BY label"
        ),
        ["10|2|256|64", "20|2|256|64"]
    );
    // A label keeps the type it was given.
    assert_eq!(
        p.rows("SELECT DISTINCT typeof(category) FROM by_model"),
        ["INTEGER"]
    );
    assert_eq!(p.columns("by_model"), ["id", "body", "category", "score"]);
    assert_eq!(
        p.rows(
            "SELECT concat_ws('|', id, coalesce(category::VARCHAR, 'null'), \
             coalesce((score BETWEEN 0 AND 1)::VARCHAR, 'null')) FROM by_model"
        ),
        [
            "1|10|true",
            "2|20|true",
            "3|null|null",
            "4|null|null",
            "5|10|true",
            "6|20|true",
        ]
    );
    assert_eq!(p.columns("by_name"), ["id", "body", "subject", "closeness"]);
    assert_eq!(
        p.rows("SELECT id || '|' || coalesce(subject, 'null') FROM by_name"),
        [
            "1|football",
            "2|finance",
            "3|null",
            "4|null",
            "5|football",
            "6|finance",
        ]
    );
    p.assert_rerun_skips_all(&["seed", "topics", "by_model", "by_name"]);
}

/// A model with nothing in it, one another embedding model made, and a category
/// no vector stands for each stop the step, and leave no table behind, whether or
/// not there is a text to classify.
#[test]
#[ignore = "needs a DuckDB 2.0.1 CLI with network access; ci.yml's test-duckdb-lineage job runs it"]
fn live_classify_text_refuses_a_model_it_cannot_compare_with() {
    for (model, categories, said) in [
        (
            Some("SELECT 1 AS label, [1.0::FLOAT] AS centroid, 'x' AS model_id WHERE false"),
            "",
            "the model table topics holds no label",
        ),
        (
            Some("SELECT 1 AS label, [1.0::FLOAT] AS centroid, 'x' AS model_id"),
            "",
            "was trained with another version of the embedding model",
        ),
        (
            None,
            "categories=football,🦜",
            "knows no word of the category 🦜",
        ),
    ] {
        for texts in ["", "DELETE FROM headlines;\n"] {
            let p = Protocol::live();
            p.add_sql_step("seed", "models/00_seed.sql", &format!("{HEADLINES}{texts}"));
            if let Some(model) = model {
                p.add_sql_step(
                    "topics",
                    "models/01_topics.sql",
                    &format!("CREATE OR REPLACE TABLE topics AS {model};\n"),
                );
                p.record(
                    "classify-text",
                    "headlines",
                    "tagged",
                    &["--read", "model=topics", "--arg", "column=body"],
                );
            } else {
                p.record(
                    "classify-text",
                    "headlines",
                    "tagged",
                    &["--arg", "column=body", "--arg", categories],
                );
            }
            let error = p.refuse(&["run"]);
            assert!(error.contains(said), "expected {said:?}:\n{error}");
            assert!(p.columns("tagged").is_empty(), "{said}: a table was left");
        }
    }
}

#[test]
#[ignore = "needs a DuckDB 2.0.1 CLI with network access; ci.yml's test-duckdb-lineage job runs it"]
fn live_text_operations_refuse_a_table_holding_a_column_they_use_themselves() {
    for (operation, args, column) in [
        ("embed-text", vec!["column=body"], "__arc_vector"),
        (
            "classify-text",
            vec!["column=body", "categories=sport,money"],
            "__arc_rn",
        ),
        (
            "search-text",
            vec!["columns=body", "query=goal"],
            "__arc_id",
        ),
        (
            "search-text",
            vec!["columns=body", "query=goal"],
            "__arc_score",
        ),
    ] {
        let args: Vec<&str> = args.into_iter().flat_map(|arg| ["--arg", arg]).collect();
        for (held, clashes) in [("note", false), (column, true)] {
            let p = Protocol::live();
            p.add_sql_step(
                "seed",
                "models/00_seed.sql",
                &format!(
                    "CREATE OR REPLACE TABLE docs AS SELECT 'A late goal' AS body, 'kept' AS {held};\n"
                ),
            );
            p.record(operation, "docs", "out", &args);
            let run = p.arc(&["run"]);
            let said = String::from_utf8_lossy(&[run.stdout, run.stderr].concat()).into_owned();
            assert_eq!(
                run.status.success(),
                !clashes,
                "{operation} on {held}: {said}"
            );
            if clashes {
                assert!(said.contains(&format!("called {column},")), "{said}");
            }
        }
    }
}

#[test]
#[ignore = "needs a DuckDB 2.0.1 CLI with network access; ci.yml's test-duckdb-lineage job runs it"]
fn live_search_text_ranks_matches_and_leaves_no_index() {
    let p = Protocol::live();
    p.add_sql_step(
        "seed",
        "models/00_seed.sql",
        "\
CREATE OR REPLACE TABLE notes AS
SELECT * FROM (VALUES
    ('a', 'Penalties decided the final', 'Cup report', 1),
    ('b', 'The final was dull', NULL, 2),
    ('a', 'One penalty, then another penalty', 'penalty', 3),
    (NULL, 'Flight 370 left 東京 late', 'Travel', 4),
    ('e', NULL, NULL, 5)
) AS t(code, body, \"the title\", n);
",
    );
    p.record(
        "search-text",
        "notes",
        "any-word",
        &[
            "--arg",
            "columns=body,the title",
            "--arg",
            "query=penalty final",
        ],
    );
    p.record(
        "search-text",
        "notes",
        "every_word",
        &[
            "--arg",
            "columns=body",
            "--arg",
            "query=penalty final",
            "--arg",
            "match_all=true",
            "--arg",
            "score_column=rank",
        ],
    );
    p.record(
        "search-text",
        "notes",
        "as_written",
        &[
            "--arg",
            "columns=body",
            "--arg",
            "query=penalties the",
            "--arg",
            "stemmer=none",
            "--arg",
            "stop_words=none",
        ],
    );
    p.record(
        "search-text",
        "notes",
        "numbers",
        &["--arg", "columns=body", "--arg", "query=370"],
    );
    p.record(
        "search-text",
        "notes",
        "other_script",
        &["--arg", "columns=body", "--arg", "query=東京"],
    );
    p.record(
        "search-text",
        "notes",
        "best",
        &[
            "--arg",
            "columns=body,the title",
            "--arg",
            "query=penalty final",
            "--arg",
            "limit=1",
        ],
    );
    // The table each search indexes is its own scratch: no asset, and no output of the run.
    let reading: Value =
        serde_json::from_str(&p.ok(&["protocol", "read", "--json"])).expect("protocol read json");
    assert!(
        reading.to_string().contains("any-word") && !reading.to_string().contains("table:__arc"),
        "{reading}"
    );
    let assets = reading["assets"].as_array().expect("assets");
    assert!(
        assets
            .iter()
            .all(|a| !a["name"].as_str().unwrap_or_default().starts_with("__arc")),
        "{reading}"
    );
    let ran = p.ok(&["run"]);
    assert!(!ran.contains("__arc_search"), "{ran}");
    for contract in p.run_contract_paths() {
        let contract = fs::read_to_string(contract).unwrap();
        assert!(!contract.contains("table:__arc_search"), "{contract}");
    }

    assert_eq!(
        p.columns("any-word"),
        ["code", "body", "the title", "n", "score"]
    );
    let found = |table: &str| p.rows(&format!("SELECT n::VARCHAR FROM \"{table}\""));
    // Two rows share the code `a` and one has none, and each is still found once.
    let mut any = found("any-word");
    assert_eq!(found("best"), any[..1]);
    any.sort();
    assert_eq!(any, ["1", "2", "3"]);
    assert_eq!(
        p.rows("SELECT (list(score) = list_reverse_sort(list(score)))::VARCHAR FROM \"any-word\""),
        ["true"],
        "the matches are not best first"
    );
    assert_eq!(found("every_word"), ["1"]);
    let mut as_written = found("as_written");
    as_written.sort();
    assert_eq!(as_written, ["1", "2"]);
    assert_eq!(found("numbers"), ["4"]);
    assert_eq!(found("other_script"), ["4"]);

    assert_eq!(
        p.rows("SELECT schema_name FROM duckdb_schemas() WHERE schema_name LIKE 'fts%'"),
        Vec::<String>::new(),
        "a search left its index in the database"
    );
    p.assert_rerun_skips_all(&[
        "seed",
        "any-word",
        "every_word",
        "as_written",
        "numbers",
        "other_script",
        "best",
    ]);
}

#[test]
#[ignore = "needs a DuckDB 2.0.1 CLI with network access; ci.yml's test-duckdb-lineage job runs it"]
fn live_parse_address_splits_us_addresses_and_survives_nulls() {
    let p = Protocol::live();
    p.add_sql_step(
        "seed_offices",
        "models/00_seed_offices.sql",
        "\
CREATE OR REPLACE TABLE offices AS
SELECT * FROM (VALUES
    (1, '350 5th Ave Apt 7B, New York, NY 10118-0110'),
    (2, NULL::VARCHAR),
    (3, '1600 Pennsylvania Avenue NW, Washington, DC 20500'),
    (4, 'PO Box 1234, Austin, TX 78701'),
    (5, '500 N. Michigan Ave., Suite 600, Chicago, Illinois 60611'),
    (6, ''),
    (7, NULL::VARCHAR)
) AS t(id, addr);
",
    );
    p.ok(&[
        "operation",
        "record",
        "parse-address",
        "--on",
        "offices",
        "--name",
        "offices_split",
        "--arg",
        "column=addr",
        "--arg",
        "keep_source=false",
    ]);
    p.ok(&["run"]);

    let columns = p.columns("offices_split");
    assert_eq!(columns.len(), 16, "{columns:?}");
    assert_eq!(columns[..2], ["id", "address_street_number"]);
    let db = p.db();
    let mut stmt = db
        .prepare(
            "SELECT concat_ws('|', address_street_number, address_pre_direction, \
             address_street_name, address_suffix, address_post_direction, address_unit_type, \
             address_unit, address_po_box, address_city, address_state, address_zip) \
             FROM offices_split ORDER BY id",
        )
        .unwrap();
    let rows: Vec<String> = stmt
        .query_map([], |row| row.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(
        rows,
        [
            "350|FIFTH|AVENUE|APT|7B|NEW YORK|NY|10118-0110",
            "",
            "1600|PENNSYLVANIA|AVENUE|NW|WASHINGTON|DC|20500",
            "PO BOX 1234|AUSTIN|TX|78701",
            "500|N|MICHIGAN|AVENUE|SUITE|600|CHICAGO|IL|60611",
            "",
            "",
        ]
    );

    // The table's own column would be read as the parsed address.
    let clash = Protocol::live();
    clash.add_sql_step(
        "seed",
        "models/00_seed.sql",
        "CREATE OR REPLACE TABLE offices AS SELECT '1 Main St, Austin, TX' AS addr, 'kept' AS __arc_address;\n",
    );
    clash.ok(&[
        "operation",
        "record",
        "parse-address",
        "--on",
        "offices",
        "--name",
        "out",
        "--arg",
        "column=addr",
    ]);
    let run = clash.arc(&["run"]);
    let said = String::from_utf8_lossy(&[run.stdout, run.stderr].concat()).into_owned();
    assert!(!run.status.success(), "{said}");
    assert!(
        said.contains("the table offices already has a column called __arc_address,"),
        "{said}"
    );
}

/// What a Databricks workspace answers the `databricks` extension: an `INLINE` statement
/// with the rows of a catalogue that holds the empty schema `shop`, and any other with a
/// link to `chunk`. Gives the port it listens on, and the statements it was sent.
fn stand_in_workspace(chunk: Vec<u8>) -> (u16, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let sent = Arc::new(Mutex::new(Vec::new()));
    let heard = Arc::clone(&sent);
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = BufReader::new(stream.unwrap());
            let (mut first, mut length, mut signed) = (String::new(), 0, false);
            stream.read_line(&mut first).unwrap();
            loop {
                let mut line = String::new();
                stream.read_line(&mut line).unwrap();
                let line = line.trim();
                if line.is_empty() {
                    break;
                }
                let (name, value) = line.split_once(':').unwrap();
                match name.to_ascii_lowercase().as_str() {
                    "content-length" => length = value.trim().parse().unwrap(),
                    "authorization" => signed = value.trim() == "Bearer a-token",
                    _ => {}
                }
            }
            let mut body = vec![0; length];
            stream.read_exact(&mut body).unwrap();
            let answer = if first.starts_with("GET /chunk ") {
                chunk.clone()
            } else {
                let asked: Value = serde_json::from_slice(&body).unwrap();
                let sql = asked["statement"].as_str().unwrap();
                assert!(signed, "{sql} came without the token");
                assert_eq!(asked["warehouse_id"], "a-warehouse");
                heard.lock().unwrap().push(sql.to_string());
                let (columns, result) = if asked["disposition"] != "INLINE" {
                    (
                        vec![("id", "INT"), ("name", "STRING")],
                        serde_json::json!({"external_links": [{
                            "chunk_index": 0,
                            "external_link": format!("http://127.0.0.1:{port}/chunk"),
                            "expiration": "2099-01-01T00:00:00Z",
                        }]}),
                    )
                } else if sql.contains("information_schema.tables") {
                    let columns = [
                        "table_name",
                        "table_comment",
                        "column_name",
                        "full_data_type",
                        "is_nullable",
                        "column_comment",
                    ];
                    (
                        columns.map(|name| (name, "STRING")).to_vec(),
                        serde_json::json!({"data_array": []}),
                    )
                } else {
                    (
                        vec![("schema_name", "STRING"), ("comment", "STRING")],
                        serde_json::json!({"data_array": [["shop", null]]}),
                    )
                };
                let columns: Vec<Value> = columns
                    .iter()
                    .map(|(name, ty)| serde_json::json!({"name": name, "type_text": ty}))
                    .collect();
                serde_json::json!({
                    "statement_id": "one",
                    "status": {"state": "SUCCEEDED"},
                    "manifest": {"total_chunk_count": 1, "schema": {"columns": columns}},
                    "result": result,
                })
                .to_string()
                .into_bytes()
            };
            let stream = stream.get_mut();
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                answer.len()
            )
            .unwrap();
            stream.write_all(&answer).unwrap();
        }
    });
    (port, sent)
}

#[test]
#[ignore = "needs a DuckDB 2.0.1 CLI with network access; ci.yml's test-duckdb-lineage job runs it"]
fn live_databricks_reads_and_writes_through_a_stand_in_workspace() {
    let p = Protocol::live();
    let chunk = p.dir.join("chunk.arrows");
    run_duckdb_cli(&format!(
        "LOAD nanoarrow; COPY (SELECT 1::INTEGER AS id, 'ann' AS name UNION ALL SELECT 2, NULL) \
         TO '{}' (FORMAT arrows);",
        sql_path(&chunk)
    ));
    let (port, sent) = stand_in_workspace(fs::read(&chunk).unwrap());
    let read = p.dir.join("read.csv");
    // arc refuses a host that is not reached by https, so DuckDB is given this one.
    run_duckdb_cli(&format!(
        "LOAD databricks; SET dbx_http_retries = 0; \
         CREATE TEMP SECRET s (TYPE databricks, HOST 'http://127.0.0.1:{port}', \
         WAREHOUSE_ID 'a-warehouse', TOKEN 'a-token'); \
         ATTACH 'sales' AS dbx (TYPE databricks, SECRET s); \
         COPY (SELECT * FROM databricks_query('dbx', 'SELECT id, name FROM people') ORDER BY id) \
         TO '{}' (HEADER); \
         CREATE TABLE dbx.shop.made AS SELECT 7 AS id, 'it''s' AS name;",
        sql_path(&read)
    ));
    assert_eq!(
        fs::read_to_string(&read).unwrap(),
        "id,name\n1,ann\n2,\n",
        "the rows the workspace answered"
    );
    let sent = sent.lock().unwrap();
    let wrote = |start: &str| {
        sent.iter()
            .find(|sql| sql.starts_with(start))
            .unwrap_or_else(|| panic!("no {start} among {sent:?}"))
    };
    wrote("CREATE TABLE `sales`.`shop`.`made` (`id` INT, `name` STRING)");
    let insert = wrote("INSERT INTO `sales`.`shop`.`made`");
    assert!(insert.ends_with(r"VALUES (7, 'it\'s')"), "{insert}");
}
