//! End-to-end integration tests for top-level `inputs:`, `arc run --input`,
//! `op: run_protocol@1`, isolated workspaces, transitive staleness, check bubbling,
//! clean environment/secrets, cycles/registry refusal, directory hand-back, and
//! `arc test` subflow support against the real `arc` binary and DuckDB 2.0 CLI.

#[allow(dead_code)]
use crate::common;

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::Command;

#[cfg(unix)]
use std::os::unix::fs::MetadataExt;

fn write_files(root: &Path, files: &[(&str, &str)]) {
    for (rel, body) in files {
        let full = root.join(rel);
        if let Some(parent) = full.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(full, body).unwrap();
    }
}

fn run_arc(
    dir: &Path,
    db_dir: &Path,
    args: &[&str],
    envs: &[(&str, &str)],
    remove_envs: &[&str],
) -> (Option<i32>, String, String) {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_arc"));
    cmd.current_dir(dir)
        .env("NO_COLOR", "1")
        .env("ARCFORM_DB_DIR", db_dir)
        .args(args);
    for key in remove_envs {
        cmd.env_remove(key);
    }
    for (key, val) in envs {
        cmd.env(key, val);
    }
    let out = cmd.output().expect("spawn arc");
    (
        out.status.code(),
        common::strip_ansi(&String::from_utf8_lossy(&out.stdout)),
        common::strip_ansi(&String::from_utf8_lossy(&out.stderr)),
    )
}

fn run_log_paths(protocol_dir: &Path) -> Vec<PathBuf> {
    let runs_dir = protocol_dir.join("build/.arcform/runs");
    let Ok(entries) = std::fs::read_dir(&runs_dir) else {
        return Vec::new();
    };
    let mut paths: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("json"))
        .collect();
    paths.sort();
    paths
}

fn read_run_logs(protocol_dir: &Path) -> Vec<serde_json::Value> {
    run_log_paths(protocol_dir)
        .into_iter()
        .map(|p| {
            let text = std::fs::read_to_string(&p).unwrap();
            serde_json::from_str(&text).unwrap()
        })
        .collect()
}

fn step_entry<'a>(record: &'a serde_json::Value, name: &str) -> &'a serde_json::Value {
    record["steps"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["name"] == name)
        .unwrap_or_else(|| panic!("missing step '{name}' in run log:\n{record}"))
}

fn subflow_work_dir(parent_dir: &Path, step_name: &str) -> PathBuf {
    let subflows = parent_dir.join("build/.arcform/subflows");
    let mut slug = String::new();
    let mut prev_dash = false;
    for ch in step_name.chars() {
        if ch.is_ascii_alphanumeric() {
            slug.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !slug.is_empty() && !prev_dash {
            slug.push('-');
            prev_dash = true;
        }
    }
    let slug = slug.trim_matches('-');
    let mut matches: Vec<PathBuf> = std::fs::read_dir(&subflows)
        .unwrap_or_else(|e| panic!("cannot read {}: {e}", subflows.display()))
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.is_dir()
                && p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with(&format!("{slug}-")))
        })
        .collect();
    matches.sort();
    assert_eq!(
        matches.len(),
        1,
        "expected exactly 1 subflow workspace for '{step_name}' under {}, found {matches:?}",
        subflows.display()
    );
    matches.pop().unwrap().join("work")
}

fn read_parquet_rows(path: &Path, sql_select: &str) -> Vec<Vec<String>> {
    let conn = duckdb::Connection::open_in_memory().unwrap();
    let escaped = path.to_string_lossy().replace('\'', "''");
    let query = format!("SELECT {sql_select} FROM read_parquet('{escaped}')");
    let mut stmt = conn.prepare(&query).unwrap();
    let col_count = stmt.column_count();
    let mut rows = stmt.query([]).unwrap();
    let mut out = Vec::new();
    while let Some(row) = rows.next().unwrap() {
        let mut cells = Vec::with_capacity(col_count);
        for idx in 0..col_count {
            let val: duckdb::types::Value = row.get(idx).unwrap();
            let text = match val {
                duckdb::types::Value::Text(s) => s,
                duckdb::types::Value::Int(n) => n.to_string(),
                duckdb::types::Value::BigInt(n) => n.to_string(),
                duckdb::types::Value::Double(f) => f.to_string(),
                duckdb::types::Value::Boolean(b) => b.to_string(),
                duckdb::types::Value::Null => "NULL".to_string(),
                other => format!("{other:?}"),
            };
            cells.push(text);
        }
        out.push(cells);
    }
    out
}

#[test]
fn standalone_input_flag_links_sets_env_falls_back_and_skips_same_file() {
    let root = tempfile::tempdir().unwrap();
    let db_dir = root.path().join("arc-db");
    let proto = root.path().join("consumer");
    let ext = root.path().join("external");
    let ext_file = ext.join("raw.csv");
    let ext_parts = ext.join("parts");

    write_files(
        &ext,
        &[
            ("raw.csv", "id,val\n1,one\n2,two\n"),
            ("parts/a.txt", "part-a\n"),
        ],
    );

    let manifest = "\
name: consumer
inputs:
  raw:
    path: build/raw.csv
  notes:
    path: data/notes.txt
    required: false
  parts:
    path: build/parts/
    required: false
    kind: directory
steps:
  - name: load
    sql: models/load.sql
  - name: inspect_env
    command: \"printf '%s|%s|%s' \\\"${ARC_INPUT_RAW:-}\\\" \\\"${ARC_INPUT_NOTES:-absent}\\\" \\\"${ARC_INPUT_PARTS:-absent}\\\" > build/env_seen.txt\"
    depends_on: [build/raw.csv]
    produces: [build/env_seen.txt]
";
    write_files(
        &proto,
        &[
            ("arcform.yaml", manifest),
            (
                "models/load.sql",
                "CREATE OR REPLACE TABLE loaded AS SELECT * FROM read_csv('build/raw.csv', all_varchar = true);\n\
                 COPY (SELECT count(*) AS n FROM loaded) TO 'build/count.parquet' (FORMAT parquet);\n",
            ),
        ],
    );

    // 1. Supply --input for required file and optional directory; verify hardlink inode, symlink, and ARC_INPUT_*.
    let raw_arg = format!("raw={}", ext_file.display());
    let parts_arg = format!("parts={}", ext_parts.display());
    let (code, stdout, stderr) = run_arc(
        &proto,
        &db_dir,
        &["run", "--input", &raw_arg, "--input", &parts_arg],
        &[],
        &[],
    );
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");

    let staged_raw = proto.join("build/raw.csv");
    let staged_parts = proto.join("build/parts");
    assert!(staged_raw.is_file());
    assert!(staged_parts.is_dir());

    #[cfg(unix)]
    {
        let ext_meta = std::fs::metadata(&ext_file).unwrap();
        let staged_meta = std::fs::metadata(&staged_raw).unwrap();
        assert_eq!(
            (ext_meta.dev(), ext_meta.ino()),
            (staged_meta.dev(), staged_meta.ino()),
            "expected hardlink sharing inode with external file"
        );
        let link_meta = std::fs::symlink_metadata(&staged_parts).unwrap();
        assert!(link_meta.file_type().is_symlink());
    }

    let canon_proto = std::fs::canonicalize(&proto).unwrap();
    let seen = std::fs::read_to_string(proto.join("build/env_seen.txt")).unwrap();
    assert_eq!(
        seen,
        format!(
            "{}|absent|{}",
            canon_proto.join("build/raw.csv").display(),
            canon_proto.join("build/parts").display()
        )
    );

    // 2. Same-file --input raw=build/raw.csv preserves contents and inode without unlinking.
    let same_proto = root.path().join("same_file");
    write_files(
        &same_proto,
        &[
            ("arcform.yaml", manifest),
            (
                "models/load.sql",
                "CREATE OR REPLACE TABLE loaded AS SELECT * FROM read_csv('build/raw.csv', all_varchar = true);\n",
            ),
            ("build/raw.csv", "id,val\n42,keep_me\n"),
        ],
    );
    let same_path = same_proto.join("build/raw.csv");
    #[cfg(unix)]
    let before_ino = std::fs::metadata(&same_path).unwrap().ino();

    let (code, stdout, stderr) = run_arc(
        &same_proto,
        &db_dir,
        &["run", "--input", "raw=build/raw.csv"],
        &[],
        &[],
    );
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert_eq!(
        std::fs::read_to_string(&same_path).unwrap(),
        "id,val\n42,keep_me\n"
    );
    #[cfg(unix)]
    assert_eq!(
        std::fs::metadata(&same_path).unwrap().ino(),
        before_ino,
        "same-file --input must not unlink and re-link the file"
    );

    // 3. Omitting --input falls back to existing file at <dir>/<input.path> and sets ARC_INPUT_RAW.
    let fallback_proto = root.path().join("fallback");
    write_files(
        &fallback_proto,
        &[
            ("arcform.yaml", manifest),
            (
                "models/load.sql",
                "CREATE OR REPLACE TABLE loaded AS SELECT * FROM read_csv('build/raw.csv', all_varchar = true);\n",
            ),
            ("build/raw.csv", "id,val\n99,existing\n"),
        ],
    );
    let (code, stdout, stderr) = run_arc(&fallback_proto, &db_dir, &["run"], &[], &[]);
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    let canon_fallback = std::fs::canonicalize(&fallback_proto).unwrap();
    let seen_fb = std::fs::read_to_string(fallback_proto.join("build/env_seen.txt")).unwrap();
    assert_eq!(
        seen_fb,
        format!(
            "{}|absent|absent",
            canon_fallback.join("build/raw.csv").display()
        )
    );

    // 4. Missing required input fails before any step runs, leaving no run log.
    let missing_proto = root.path().join("missing_req");
    write_files(
        &missing_proto,
        &[
            ("arcform.yaml", manifest),
            (
                "models/load.sql",
                "CREATE OR REPLACE TABLE loaded AS SELECT * FROM read_csv('build/raw.csv', all_varchar = true);\n",
            ),
        ],
    );
    let (code, stdout, stderr) = run_arc(&missing_proto, &db_dir, &["run"], &[], &[]);
    assert_ne!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(
        stderr.contains("raw") && stderr.contains("build/raw.csv"),
        "expected missing slot and path in stderr:\n{stderr}"
    );
    assert!(run_log_paths(&missing_proto).is_empty());

    // 5. Undeclared --input slot fails cleanly before any step runs.
    let bad_arg = format!("bogus={}", ext_file.display());
    let (code, stdout, stderr) = run_arc(
        &missing_proto,
        &db_dir,
        &["run", "--input", &bad_arg],
        &[],
        &[],
    );
    assert_ne!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(
        stderr.contains("bogus"),
        "expected undeclared input name in stderr:\n{stderr}"
    );
    assert!(run_log_paths(&missing_proto).is_empty());
}

#[test]
fn standalone_input_protects_user_files_allows_restaging_and_subflow_overrides_sample_inputs() {
    let root = tempfile::tempdir().unwrap();
    let db_dir = root.path().join("arc-db");
    let ext = root.path().join("ext");
    write_files(
        &ext,
        &[
            ("notes_1.csv", "id,note\n1,ext1\n"),
            ("notes_2.csv", "id,note\n2,ext2\n"),
            ("parts_1/p.txt", "ext-part-1\n"),
            ("parts_2/p.txt", "ext-part-2\n"),
        ],
    );

    // 1. Pre-existing real directory (data/parts/keep.txt) AND pre-existing real file (data/notes.csv)
    //    cause `arc run --input` to REFUSE and leave both untouched on disk.
    let user_proto = root.path().join("user_proto");
    write_files(
        &user_proto,
        &[
            (
                "arcform.yaml",
                "\
name: user_proto
inputs:
  notes:
    path: data/notes.csv
  parts:
    path: data/parts/
    kind: directory
steps:
  - name: s
    command: echo ran > build/ran.txt
    produces: [build/ran.txt]
",
            ),
            ("data/notes.csv", "id,note\n0,user-keep\n"),
            ("data/parts/keep.txt", "user-dir-keep\n"),
        ],
    );
    let notes_arg = format!("notes={}", ext.join("notes_1.csv").display());
    let parts_arg = format!("parts={}", ext.join("parts_1").display());
    let (code, stdout, stderr) = run_arc(
        &user_proto,
        &db_dir,
        &["run", "--input", &notes_arg, "--input", &parts_arg],
        &[],
        &[],
    );
    assert_ne!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(stderr.contains("notes.csv"), "stderr:\n{stderr}");
    assert!(!user_proto.join("build/ran.txt").exists());
    assert_eq!(
        std::fs::read_to_string(user_proto.join("data/notes.csv")).unwrap(),
        "id,note\n0,user-keep\n"
    );
    assert_eq!(
        std::fs::read_to_string(user_proto.join("data/parts/keep.txt")).unwrap(),
        "user-dir-keep\n"
    );

    // Even when `notes` matches its own in-place path, `parts` still refuses and leaves `data/parts/keep.txt` intact.
    let (code, stdout, stderr) = run_arc(
        &user_proto,
        &db_dir,
        &[
            "run",
            "--input",
            "notes=data/notes.csv",
            "--input",
            &parts_arg,
        ],
        &[],
        &[],
    );
    assert_ne!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(stderr.contains("data/parts"), "stderr:\n{stderr}");
    assert_eq!(
        std::fs::read_to_string(user_proto.join("data/parts/keep.txt")).unwrap(),
        "user-dir-keep\n"
    );

    // 2. Previously arc-staged file (hardlink) AND directory (symlink) CAN be re-staged on a second run.
    let staged_proto = root.path().join("staged_proto");
    write_files(
        &staged_proto,
        &[(
            "arcform.yaml",
            "\
name: staged_proto
inputs:
  notes:
    path: data/notes.csv
  parts:
    path: data/parts/
    kind: directory
steps:
  - name: s
    command: \"cat data/notes.csv data/parts/p.txt > build/seen.txt\"
    depends_on: [data/notes.csv, data/parts/]
    produces: [build/seen.txt]
",
        )],
    );
    let (code, stdout, stderr) = run_arc(
        &staged_proto,
        &db_dir,
        &["run", "--input", &notes_arg, "--input", &parts_arg],
        &[],
        &[],
    );
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert_eq!(
        std::fs::read_to_string(staged_proto.join("build/seen.txt")).unwrap(),
        "id,note\n1,ext1\next-part-1\n"
    );

    let notes_arg2 = format!("notes={}", ext.join("notes_2.csv").display());
    let parts_arg2 = format!("parts={}", ext.join("parts_2").display());
    let (code, stdout, stderr) = run_arc(
        &staged_proto,
        &db_dir,
        &["run", "--input", &notes_arg2, "--input", &parts_arg2],
        &[],
        &[],
    );
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert_eq!(
        std::fs::read_to_string(staged_proto.join("build/seen.txt")).unwrap(),
        "id,note\n2,ext2\next-part-2\n"
    );
    assert_eq!(
        std::fs::read_to_string(ext.join("notes_1.csv")).unwrap(),
        "id,note\n1,ext1\n"
    );

    // 3. `run_protocol@1` overriding a child that keeps checked-in sample file & dir at its
    //    `inputs:` paths succeeds, feeds the parent's data, and leaves child source_dir untouched.
    let child = root.path().join("child_with_samples");
    let parent = root.path().join("parent_overriding_samples");
    write_files(
        &child,
        &[
            (
                "arcform.yaml",
                "\
name: child_with_samples
inputs:
  raw:
    path: data/raw.csv
  parts:
    path: data/parts/
    kind: directory
    required: false
outputs:
  - build/child_seen.txt
steps:
  - name: read_inputs
    command: \"cat data/raw.csv > build/child_seen.txt; if [ -f data/parts/p.txt ]; then cat data/parts/p.txt >> build/child_seen.txt; fi\"
    depends_on: [data/raw.csv, data/parts/]
    produces: [build/child_seen.txt]
",
            ),
            ("data/raw.csv", "child-sample-csv\n"),
            ("data/parts/sample.txt", "child-sample-dir\n"),
        ],
    );
    write_files(
        &parent,
        &[
            (
                "arcform.yaml",
                "\
name: parent_overriding_samples
steps:
  - name: call_child
    op: run_protocol@1
    with:
      protocol: ../child_with_samples
      inputs:
        raw: data/parent_raw.csv
        parts: data/parent_parts/
      outputs:
        build/child_seen.txt: build/parent_seen.txt
",
            ),
            ("data/parent_raw.csv", "parent-real-csv\n"),
            ("data/parent_parts/p.txt", "parent-real-dir\n"),
        ],
    );
    let (code, stdout, stderr) = run_arc(&parent, &db_dir, &["run"], &[], &[]);
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert_eq!(
        std::fs::read_to_string(parent.join("build/parent_seen.txt")).unwrap(),
        "parent-real-csv\nparent-real-dir\n"
    );
    assert_eq!(
        std::fs::read_to_string(child.join("data/raw.csv")).unwrap(),
        "child-sample-csv\n"
    );
    assert_eq!(
        std::fs::read_to_string(child.join("data/parts/sample.txt")).unwrap(),
        "child-sample-dir\n"
    );
}

#[test]
fn local_subflow_exchanges_files_is_incremental_and_leaves_source_untouched() {
    let root = tempfile::tempdir().unwrap();
    let db_dir = root.path().join("arc-db");
    let child = root.path().join("child");
    let parent = root.path().join("parent");

    write_files(
        &child,
        &[
            (
                "arcform.yaml",
                "\
name: child_transform
params:
  tag:
    default: v0
inputs:
  src_csv:
    path: build/in.csv
outputs:
  - build/out.parquet
steps:
  - name: load_src
    sql: models/load_src.sql
  - name: export_out
    sql: models/export_out.sql
",
            ),
            (
                "models/load_src.sql",
                "CREATE OR REPLACE TABLE src_tbl AS SELECT id, val FROM read_csv('build/in.csv', all_varchar = true);\n",
            ),
            (
                "models/export_out.sql",
                "COPY (SELECT id, getenv('ARC_PARAM_TAG') || ':' || val AS labeled FROM src_tbl ORDER BY id) TO 'build/out.parquet' (FORMAT parquet);\n",
            ),
        ],
    );

    write_files(
        &parent,
        &[
            (
                "arcform.yaml",
                "\
name: parent_pipeline
steps:
  - name: run_child
    op: run_protocol@1
    with:
      protocol: ../child
      params:
        tag: alpha
      inputs:
        src_csv: data/parent_in.csv
      outputs:
        build/out.parquet: build/parent_out.parquet
  - name: downstream
    sql: models/downstream.sql
",
            ),
            ("data/parent_in.csv", "id,val\n1,one\n2,two\n"),
            (
                "models/downstream.sql",
                "CREATE OR REPLACE TABLE final_tbl AS SELECT * FROM read_parquet('build/parent_out.parquet');\n",
            ),
        ],
    );

    // Run 1: executes child, exchanges files zero-copy, and leaves child source untouched.
    let (code, stdout1, stderr1) = run_arc(&parent, &db_dir, &["run"], &[], &[]);
    assert_eq!(code, Some(0), "stdout:\n{stdout1}\nstderr:\n{stderr1}");
    assert_eq!(common::step_outcome(&stdout1, "run_child"), "ran");

    let parent_out = parent.join("build/parent_out.parquet");
    assert!(parent_out.is_file());
    assert_eq!(
        read_parquet_rows(&parent_out, "id, labeled"),
        vec![
            vec!["1".to_string(), "alpha:one".to_string()],
            vec!["2".to_string(), "alpha:two".to_string()],
        ]
    );
    assert!(
        !child.join("build").exists(),
        "child source_dir must not get a build/ directory"
    );
    let child_entries: BTreeSet<String> = std::fs::read_dir(&child)
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(
        child_entries,
        BTreeSet::from(["arcform.yaml".to_string(), "models".to_string()])
    );

    let work_dir = subflow_work_dir(&parent, "run_child");
    assert!(
        !work_dir.join("build/out.parquet").exists(),
        "zero-copy hand-back moves output out of work/"
    );
    #[cfg(unix)]
    {
        let src_meta = std::fs::metadata(parent.join("data/parent_in.csv")).unwrap();
        let child_in_meta = std::fs::metadata(work_dir.join("build/in.csv")).unwrap();
        assert_eq!(
            (src_meta.dev(), src_meta.ino()),
            (child_in_meta.dev(), child_in_meta.ino()),
            "expected zero-copy hardlink into child work directory"
        );
    }

    let parent_logs = read_run_logs(&parent);
    assert_eq!(parent_logs.len(), 1);
    let child_run = &step_entry(&parent_logs[0], "run_child")["child_run"];
    assert_eq!(child_run["protocol"], "../child");
    assert_eq!(child_run["protocol_name"], "child_transform");
    assert_eq!(child_run["outcome"], "success");
    assert_eq!(run_log_paths(&work_dir).len(), 1);

    // Run 2: unchanged re-run skips run_child as hash_clean without spawning child.
    let (code, stdout2, stderr2) = run_arc(&parent, &db_dir, &["run"], &[], &[]);
    assert_eq!(code, Some(0), "stdout:\n{stdout2}\nstderr:\n{stderr2}");
    assert_eq!(
        common::step_outcome(&stdout2, "run_child"),
        "skip: hash_clean"
    );
    assert_eq!(run_log_paths(&work_dir).len(), 1);

    // Run 3: edit child SQL without --force -> invalidates parent step and incrementally skips unchanged child step.
    std::fs::write(
        child.join("models/export_out.sql"),
        "COPY (SELECT id, getenv('ARC_PARAM_TAG') || '/' || val AS labeled FROM src_tbl ORDER BY id) TO 'build/out.parquet' (FORMAT parquet);\n",
    )
    .unwrap();
    let (code, stdout3, stderr3) = run_arc(&parent, &db_dir, &["run"], &[], &[]);
    assert_eq!(code, Some(0), "stdout:\n{stdout3}\nstderr:\n{stderr3}");
    assert_eq!(common::step_outcome(&stdout3, "run_child"), "ran");
    assert_eq!(
        read_parquet_rows(&parent_out, "id, labeled"),
        vec![
            vec!["1".to_string(), "alpha/one".to_string()],
            vec!["2".to_string(), "alpha/two".to_string()],
        ]
    );
    let child_logs = read_run_logs(&work_dir);
    assert_eq!(child_logs.len(), 2);
    assert_eq!(
        step_entry(&child_logs[1], "load_src")["status"]["state"],
        "skipped"
    );
    assert_eq!(
        step_entry(&child_logs[1], "export_out")["status"]["state"],
        "success"
    );

    // Run 4: --force propagates to child, forcing load_src as well as export_out.
    let (code, stdout4, stderr4) = run_arc(&parent, &db_dir, &["run", "--force"], &[], &[]);
    assert_eq!(code, Some(0), "stdout:\n{stdout4}\nstderr:\n{stderr4}");
    assert_eq!(common::step_outcome(&stdout4, "run_child"), "ran");
    let child_logs = read_run_logs(&work_dir);
    assert_eq!(child_logs.len(), 3);
    assert_eq!(
        step_entry(&child_logs[2], "load_src")["status"]["state"],
        "success"
    );
    assert_eq!(
        step_entry(&child_logs[2], "export_out")["status"]["state"],
        "success"
    );
}

#[test]
fn three_level_nested_subflow_invalidates_both_parent_and_middle_on_leaf_edit() {
    let root = tempfile::tempdir().unwrap();
    let db_dir = root.path().join("arc-db");
    let dir_a = root.path().join("a");
    let dir_b = dir_a.join("b");
    let dir_c = dir_a.join("c");

    write_files(
        &dir_c,
        &[
            (
                "arcform.yaml",
                "\
name: leaf_c
outputs:
  - build/c.parquet
steps:
  - name: emit_c
    sql: models/emit_c.sql
",
            ),
            (
                "models/emit_c.sql",
                "COPY (SELECT 'v1' AS ver) TO 'build/c.parquet' (FORMAT parquet);\n",
            ),
        ],
    );

    write_files(
        &dir_b,
        &[
            (
                "arcform.yaml",
                "\
name: middle_b
outputs:
  - build/b.parquet
steps:
  - name: call_c
    op: run_protocol@1
    with:
      protocol: ../c
      outputs:
        build/c.parquet: build/from_c.parquet
  - name: wrap_b
    sql: models/wrap_b.sql
",
            ),
            (
                "models/wrap_b.sql",
                "COPY (SELECT 'b:' || ver AS ver FROM read_parquet('build/from_c.parquet')) TO 'build/b.parquet' (FORMAT parquet);\n",
            ),
        ],
    );

    write_files(
        &dir_a,
        &[(
            "arcform.yaml",
            "\
name: top_a
outputs:
  - build/a.parquet
steps:
  - name: call_b
    op: run_protocol@1
    with:
      protocol: ./b
      outputs:
        build/b.parquet: build/a.parquet
",
        )],
    );

    // Run 1: A -> B -> C resolves ../c from B's --source-dir and returns b:v1.
    let (code, stdout1, stderr1) = run_arc(&dir_a, &db_dir, &["run"], &[], &[]);
    assert_eq!(code, Some(0), "stdout:\n{stdout1}\nstderr:\n{stderr1}");
    assert_eq!(
        read_parquet_rows(&dir_a.join("build/a.parquet"), "ver"),
        vec![vec!["b:v1".to_string()]]
    );

    let b_work = subflow_work_dir(&dir_a, "call_b");
    let c_work = subflow_work_dir(&b_work, "call_c");
    assert_eq!(run_log_paths(&b_work).len(), 1);
    assert_eq!(run_log_paths(&c_work).len(), 1);

    // Run 2: unchanged re-run skips call_b without running B or C.
    let (code, stdout2, stderr2) = run_arc(&dir_a, &db_dir, &["run"], &[], &[]);
    assert_eq!(code, Some(0), "stdout:\n{stdout2}\nstderr:\n{stderr2}");
    assert_eq!(common::step_outcome(&stdout2, "call_b"), "skip: hash_clean");
    assert_eq!(run_log_paths(&b_work).len(), 1);

    // Edit C's SQL and re-run A WITHOUT --force: both A's call_b and B's call_c must invalidate.
    std::fs::write(
        dir_c.join("models/emit_c.sql"),
        "COPY (SELECT 'v2' AS ver) TO 'build/c.parquet' (FORMAT parquet);\n",
    )
    .unwrap();
    let (code, stdout3, stderr3) = run_arc(&dir_a, &db_dir, &["run"], &[], &[]);
    assert_eq!(code, Some(0), "stdout:\n{stdout3}\nstderr:\n{stderr3}");
    assert_eq!(common::step_outcome(&stdout3, "call_b"), "ran");
    assert_eq!(
        read_parquet_rows(&dir_a.join("build/a.parquet"), "ver"),
        vec![vec!["b:v2".to_string()]]
    );

    let b_logs = read_run_logs(&b_work);
    assert_eq!(b_logs.len(), 2);
    assert_eq!(
        step_entry(&b_logs[1], "call_c")["status"]["state"],
        "success"
    );
    assert_eq!(
        step_entry(&b_logs[1], "wrap_b")["status"]["state"],
        "success"
    );
    assert_eq!(run_log_paths(&c_work).len(), 2);
    assert!(!dir_b.join("build").exists());
    assert!(!dir_c.join("build").exists());
}

#[test]
fn explicit_child_db_stays_isolated_and_incremental_across_reruns() {
    let root = tempfile::tempdir().unwrap();
    let db_dir = root.path().join("arc-db");
    let child = root.path().join("child");
    let parent = root.path().join("parent");

    write_files(
        &child,
        &[
            (
                "arcform.yaml",
                "\
name: db_child
db: local.duckdb
outputs:
  - build/out.parquet
steps:
  - name: seed_tbl
    sql: models/seed_tbl.sql
  - name: emit_out
    sql: models/emit_out.sql
",
            ),
            (
                "models/seed_tbl.sql",
                "CREATE OR REPLACE TABLE base_vals AS SELECT 10 AS n;\n",
            ),
            (
                "models/emit_out.sql",
                "COPY (SELECT n AS val FROM base_vals) TO 'build/out.parquet' (FORMAT parquet);\n",
            ),
            ("local.duckdb", "sentinel-source-db-do-not-touch"),
            ("local.duckdb.wal", "sentinel-source-wal"),
        ],
    );

    write_files(
        &parent,
        &[(
            "arcform.yaml",
            "\
name: parent
steps:
  - name: sub
    op: run_protocol@1
    with:
      protocol: ../child
      outputs:
        build/out.parquet: build/out.parquet
",
        )],
    );

    // Run 1: DB is isolated under parent/build/.arcform/subflows/<key>/db/db_child.duckdb.
    let (code, stdout1, stderr1) = run_arc(&parent, &db_dir, &["run"], &[], &[]);
    assert_eq!(code, Some(0), "stdout:\n{stdout1}\nstderr:\n{stderr1}");
    assert_eq!(
        read_parquet_rows(&parent.join("build/out.parquet"), "val"),
        vec![vec!["10".to_string()]]
    );

    let work_dir = subflow_work_dir(&parent, "sub");
    let isolated_db = work_dir.parent().unwrap().join("db/db_child.duckdb");
    assert!(
        isolated_db.is_file(),
        "expected isolated child DB at {}",
        isolated_db.display()
    );
    assert_eq!(
        std::fs::read_to_string(child.join("local.duckdb")).unwrap(),
        "sentinel-source-db-do-not-touch"
    );
    assert_eq!(
        std::fs::read_to_string(child.join("local.duckdb.wal")).unwrap(),
        "sentinel-source-wal"
    );
    assert!(!work_dir.join("local.duckdb").exists());
    assert!(!work_dir.join("local.duckdb.wal").exists());
    let db_dir_entries: Vec<_> = std::fs::read_dir(&db_dir)
        .ok()
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().contains("db_child"))
        .collect();
    assert!(
        db_dir_entries.is_empty(),
        "child DB must not land in ARCFORM_DB_DIR: {db_dir_entries:?}"
    );

    // Editing child's excluded source local.duckdb does NOT invalidate parent.
    std::fs::write(child.join("local.duckdb"), "sentinel-source-db-modified").unwrap();
    let (code_skip, stdout_skip, stderr_skip) = run_arc(&parent, &db_dir, &["run"], &[], &[]);
    assert_eq!(
        code_skip,
        Some(0),
        "stdout:\n{stdout_skip}\nstderr:\n{stderr_skip}"
    );
    assert_eq!(
        common::step_outcome(&stdout_skip, "sub"),
        "skip: hash_clean"
    );

    // Run 2 after editing emit_out only: seed_tbl skips cleanly and emit_out reads base_vals from the persisted isolated DB.
    std::fs::write(
        child.join("models/emit_out.sql"),
        "COPY (SELECT n * 2 AS val FROM base_vals) TO 'build/out.parquet' (FORMAT parquet);\n",
    )
    .unwrap();
    let (code, stdout2, stderr2) = run_arc(&parent, &db_dir, &["run"], &[], &[]);
    assert_eq!(code, Some(0), "stdout:\n{stdout2}\nstderr:\n{stderr2}");
    assert_eq!(
        read_parquet_rows(&parent.join("build/out.parquet"), "val"),
        vec![vec!["20".to_string()]]
    );

    let child_logs = read_run_logs(&work_dir);
    assert_eq!(child_logs.len(), 2);
    assert_eq!(
        step_entry(&child_logs[1], "seed_tbl")["status"]["state"],
        "skipped"
    );
    assert_eq!(
        step_entry(&child_logs[1], "emit_out")["status"]["state"],
        "success"
    );
    assert_eq!(
        std::fs::read_to_string(child.join("local.duckdb")).unwrap(),
        "sentinel-source-db-modified"
    );
    assert!(!work_dir.join("local.duckdb").exists());
}

#[test]
fn check_only_subflow_always_runs_bubbles_checks_across_all_surfaces_and_halts_without_retry() {
    let root = tempfile::tempdir().unwrap();
    let db_dir = root.path().join("arc-db");
    let contracts = root.path().join("contracts");
    let parent = root.path().join("parent");

    write_files(
        &contracts,
        &[
            (
                "arcform.yaml",
                "\
name: shared_contracts
inputs:
  data:
    path: build/data.parquet
steps:
  - name: pass_chk
    check: checks/pass_chk.sql
    risk: negative ids present
  - name: warn_chk
    check: checks/warn_chk.sql
    risk: optional note is missing
    severity: warn
  - name: err_chk
    check: checks/err_chk.sql
    risk: duplicate codes published
",
            ),
            (
                "checks/pass_chk.sql",
                "SELECT code FROM read_parquet('build/data.parquet') WHERE code = 'NEVER';\n",
            ),
            (
                "checks/warn_chk.sql",
                "SELECT code, note FROM read_parquet('build/data.parquet') WHERE note = 'warn' ORDER BY code;\n",
            ),
            (
                "checks/err_chk.sql",
                "SELECT code, count(*) AS copies FROM read_parquet('build/data.parquet') GROUP BY code HAVING count(*) > 1 ORDER BY code;\n",
            ),
        ],
    );

    write_files(
        &parent,
        &[
            (
                "arcform.yaml",
                "\
name: parent_checked
defaults:
  retry:
    max_attempts: 3
    backoff_sec: 0
steps:
  - name: build_data
    sql: models/build_data.sql
  - name: verify
    op: run_protocol@1
    with:
      protocol: ../contracts
      inputs:
        data: build/data.parquet
  - name: after
    command: \"touch build/after_ran\"
",
            ),
            (
                "models/build_data.sql",
                "COPY (SELECT * FROM (VALUES ('c1', 'ok'), ('c2', 'warn')) t(code, note)) TO 'build/data.parquet' (FORMAT parquet);\n",
            ),
        ],
    );

    // Run 1 & Run 2: check-only subflow always runs even when nothing changed, and bubbles warn checks + stderr warnings.
    let (code1, stdout1, stderr1) = run_arc(&parent, &db_dir, &["run"], &[], &[]);
    assert_eq!(code1, Some(0), "stdout:\n{stdout1}\nstderr:\n{stderr1}");
    assert_eq!(common::step_outcome(&stdout1, "verify"), "ran");
    assert!(
        stderr1.contains("warn_chk") && stderr1.contains("optional note is missing"),
        "expected child warning to surface on parent stderr:\n{stderr1}"
    );

    let (code2, stdout2, stderr2) = run_arc(&parent, &db_dir, &["run"], &[], &[]);
    assert_eq!(code2, Some(0), "stdout:\n{stdout2}\nstderr:\n{stderr2}");
    assert_eq!(
        common::step_outcome(&stdout2, "verify"),
        "ran",
        "check-only subflow must always run on unchanged re-run"
    );

    // Run 3: fail error check inside child -> halts immediately without retry, bubbles counts and samples everywhere.
    std::fs::write(
        parent.join("models/build_data.sql"),
        "COPY (SELECT * FROM (VALUES ('c1', 'warn'), ('dup_a', 'ok'), ('dup_a', 'ok'), ('dup_b', 'ok'), ('dup_b', 'ok')) t(code, note)) TO 'build/data.parquet' (FORMAT parquet);\n",
    )
    .unwrap();
    let _ = std::fs::remove_file(parent.join("build/after_ran"));

    let (code3, stdout3, stderr3) = run_arc(&parent, &db_dir, &["run"], &[], &[]);
    assert_eq!(code3, Some(2), "stdout:\n{stdout3}\nstderr:\n{stderr3}");
    assert!(
        !parent.join("build/after_ran").exists(),
        "step after failed child check must not execute"
    );

    // 1. Terminal stdout & stderr surface check counts, prefixed names, risk, and child log path.
    assert!(
        stdout3.contains("Checks: 1 passed, 1 warned, 1 failed"),
        "stdout:\n{stdout3}"
    );
    assert!(
        stdout3.contains("verify/warn_chk (warn): warned, 1 row"),
        "stdout:\n{stdout3}"
    );
    assert!(
        stdout3.contains("verify/err_chk (error): failed, 2 rows"),
        "stdout:\n{stdout3}"
    );
    assert!(
        stdout3.contains("duplicate codes published"),
        "stdout:\n{stdout3}"
    );
    assert!(
        stderr3.contains("shared_contracts")
            && stderr3.contains("err_chk")
            && stderr3.contains("duplicate codes published")
            && stderr3.contains("build/.arcform/subflows/"),
        "stderr:\n{stderr3}"
    );

    // 2. Parent run log records 1 attempt (not retried), step.child_run, and folded run.checks.
    let logs = read_run_logs(&parent);
    let latest = logs.last().unwrap();
    let run_id = latest["run"]["run_id"].as_str().unwrap();
    assert_eq!(latest["run"]["outcome"], "partial", "{latest}");
    assert_eq!(
        latest["run"]["checks"],
        serde_json::json!({"passed": 1, "warned": 1, "failed": 1}),
        "{latest}"
    );
    let verify_step = step_entry(latest, "verify");
    assert_eq!(verify_step["status"]["state"], "failed", "{verify_step}");
    assert_eq!(
        verify_step["attempts"], 1,
        "child check failure must not retry under defaults.retry: {verify_step}"
    );
    let child_run = &verify_step["child_run"];
    assert_eq!(child_run["failed_step"], "err_chk", "{child_run}");
    assert_eq!(
        child_run["checks"],
        serde_json::json!({"passed": 1, "warned": 1, "failed": 1}),
        "{child_run}"
    );
    let flagged = child_run["flagged_checks"].as_array().unwrap();
    assert_eq!(flagged.len(), 2, "{child_run}");
    assert_eq!(flagged[0]["name"], "warn_chk");
    assert_eq!(flagged[1]["name"], "err_chk");

    // 3. `arc runs show` and `arc runs show --checks` agree.
    let (brief_code, brief_text, brief_err) =
        run_arc(&parent, &db_dir, &["runs", "show"], &[], &[]);
    assert_eq!(brief_code, Some(0), "{brief_err}");
    assert!(
        brief_text.contains(&format!("run       {run_id}")),
        "{brief_text}"
    );
    assert!(
        brief_text.contains("outcome   partial (failed)"),
        "{brief_text}"
    );
    assert!(
        brief_text.contains("checks    1 passed, 1 warned, 1 failed"),
        "{brief_text}"
    );

    let (show_code, show_text, show_err) = run_arc(
        &parent,
        &db_dir,
        &["runs", "show", run_id, "--checks"],
        &[],
        &[],
    );
    assert_eq!(show_code, Some(0), "{show_err}");
    assert!(
        show_text.contains("checks    1 passed, 1 warned, 1 failed"),
        "{show_text}"
    );
    assert!(
        show_text.contains("verify/warn_chk (warn): warned, 1 row"),
        "{show_text}"
    );
    assert!(
        show_text.contains("verify/err_chk (error): failed, 2 rows"),
        "{show_text}"
    );

    // 4. `arc runs show --checks --json` agrees on counts and prefixed checks.
    let (json_code, show_json_str, json_err) = run_arc(
        &parent,
        &db_dir,
        &["runs", "show", "--checks", "--json"],
        &[],
        &[],
    );
    assert_eq!(json_code, Some(0), "{json_err}");
    let show_json: serde_json::Value = serde_json::from_str(&show_json_str).unwrap();
    assert_eq!(show_json["run_id"], run_id);
    assert_eq!(
        show_json["checks_summary"],
        serde_json::json!({"passed": 1, "warned": 1, "failed": 1})
    );
    let json_checks = show_json["checks"].as_array().unwrap();
    let names: Vec<&str> = json_checks
        .iter()
        .map(|c| c["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, vec!["verify/warn_chk", "verify/err_chk"]);

    // 5. `arc mcp` `run_checks` agrees identically with `arc runs show --checks --json`.
    #[cfg(feature = "mcp")]
    {
        let lines = common::mcp_session_env(
            &parent,
            &[
                serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "t", "version": "0"}}}),
                serde_json::json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {"name": "run_checks", "arguments": {"dir": parent}}}),
            ],
            &[("ARCFORM_DB_DIR", db_dir.as_path())],
        );
        let reply: serde_json::Value = lines
            .iter()
            .map(|l| serde_json::from_str::<serde_json::Value>(l).unwrap())
            .find(|m| m["id"] == 2)
            .expect("reply to run_checks");
        assert_eq!(reply["result"]["isError"], false, "{reply}");
        assert_eq!(reply["result"]["structuredContent"], show_json);
    }
}

#[test]
fn allow_publish_controls_child_publishing_and_suppresses_child_notify() {
    let root = tempfile::tempdir().unwrap();
    let db_dir = root.path().join("arc-db");
    let child = root.path().join("child");
    let parent = root.path().join("parent");
    let local_catalog = root.path().join("child_lake/catalog.ducklake");

    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let webhook_url = format!("http://{}/child-hook", listener.local_addr().unwrap());

    write_files(
        &child,
        &[
            (
                "arcform.yaml",
                &format!(
                    "\
name: child_pub
outputs:
  - build/items.parquet
notify:
  webhook: CHILD_WEBHOOK_URL
  on: [pass, warn, fail]
steps:
  - name: build
    sql: models/build.sql
  - name: publish
    op: ducklake_write@1
    with:
      public_base: https://lake.example/
      catalog: catalog/test.ducklake
      data_path: lake/
      local_catalog: {}
      tables:
        - table: demo.items
          from: build/items.parquet
          descriptor: items.datapackage.json
      credential:
        type: r2
        bucket: test-bucket
        env:
          key_id: ARC_TEST_CHILD_KEY_ID
          secret: ARC_TEST_CHILD_SECRET
          account_id: ARC_TEST_CHILD_ACCOUNT
",
                    local_catalog.display()
                ),
            ),
            (
                "models/build.sql",
                "COPY (SELECT 1 AS id, 'one' AS name) TO 'build/items.parquet' (FORMAT parquet);\n",
            ),
            (
                "items.datapackage.json",
                "{\"name\": \"items\", \"resources\": [{\"name\": \"items\", \"path\": \"build/items.parquet\", \"format\": \"parquet\", \"schema\": {\"fields\": [{\"name\": \"id\", \"type\": \"integer\", \"description\": \"ID.\"}, {\"name\": \"name\", \"type\": \"string\", \"description\": \"Name.\"}], \"primaryKey\": [\"id\"]}}]}\n",
            ),
        ],
    );

    let parent_manifest = |allow_publish: bool| {
        format!(
            "\
name: parent_pub
steps:
  - name: call_child
    op: run_protocol@1
    with:
      protocol: ../child
      allow_publish: {allow_publish}
      secrets:
        - CHILD_WEBHOOK_URL
      outputs:
        build/items.parquet: build/items.parquet
"
        )
    };
    write_files(&parent, &[("arcform.yaml", &parent_manifest(false))]);

    let remove_creds = [
        "ARC_TEST_CHILD_KEY_ID",
        "ARC_TEST_CHILD_SECRET",
        "ARC_TEST_CHILD_ACCOUNT",
    ];

    // 1. allow_publish: false with `arc run --publish` skips child publish (`child_publish_disabled`) and suppresses child notify.
    let (code, stdout, stderr) = run_arc(
        &parent,
        &db_dir,
        &["run", "--publish"],
        &[("CHILD_WEBHOOK_URL", &webhook_url)],
        &remove_creds,
    );
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(
        !local_catalog.exists(),
        "local catalog must not be written when allow_publish is false"
    );

    let work_dir = subflow_work_dir(&parent, "call_child");
    let logs = read_run_logs(&work_dir);
    assert_eq!(logs.len(), 1);
    let pub_step = step_entry(&logs[0], "publish");
    assert_eq!(pub_step["status"]["state"], "skipped", "{pub_step}");
    assert_eq!(
        pub_step["status"]["skip_reason"], "child_publish_disabled",
        "{pub_step}"
    );
    assert!(
        logs[0]["run"].get("notify").is_none(),
        "child notify must be suppressed"
    );
    assert!(
        listener.accept().is_err(),
        "child notify webhook must not fire"
    );

    // 2. allow_publish: true with plain `arc run` executes child publish to local_catalog, runs every time, and suppresses notify.
    std::fs::write(parent.join("arcform.yaml"), parent_manifest(true)).unwrap();
    let (code, stdout2, stderr2) = run_arc(
        &parent,
        &db_dir,
        &["run"],
        &[("CHILD_WEBHOOK_URL", &webhook_url)],
        &remove_creds,
    );
    assert_eq!(code, Some(0), "stdout:\n{stdout2}\nstderr:\n{stderr2}");
    assert!(
        local_catalog.exists(),
        "local catalog must be created when allow_publish is true"
    );
    let logs = read_run_logs(&work_dir);
    assert_eq!(logs.len(), 2);
    let pub_step2 = step_entry(&logs[1], "publish");
    assert_eq!(pub_step2["status"]["state"], "success", "{pub_step2}");
    assert_eq!(pub_step2["report"]["committed"], true, "{pub_step2}");
    assert!(logs[1]["run"].get("notify").is_none());
    assert!(listener.accept().is_err());

    // Re-running plain `arc run` unchanged must still invoke child because allow_publish: true sets always_runs_for.
    let (code, stdout3, stderr3) = run_arc(
        &parent,
        &db_dir,
        &["run"],
        &[("CHILD_WEBHOOK_URL", &webhook_url)],
        &remove_creds,
    );
    assert_eq!(code, Some(0), "stdout:\n{stdout3}\nstderr:\n{stderr3}");
    assert_eq!(common::step_outcome(&stdout3, "call_child"), "ran");
    assert_eq!(run_log_paths(&work_dir).len(), 3);

    // 3. allow_publish: true with `arc run --publish` forwards `--publish` to child, failing on missing live credentials.
    let (code4, stdout4, stderr4) = run_arc(
        &parent,
        &db_dir,
        &["run", "--publish"],
        &[("CHILD_WEBHOOK_URL", &webhook_url)],
        &remove_creds,
    );
    assert_ne!(code4, Some(0), "stdout:\n{stdout4}\nstderr:\n{stderr4}");
    assert!(
        stderr4.contains("ARC_TEST_CHILD_KEY_ID"),
        "expected forwarded --publish to trigger child missing credential failure:\n{stderr4}"
    );
    assert!(listener.accept().is_err());
}

#[test]
fn clean_env_blocks_parent_dotenv_and_forwards_explicit_secrets_only() {
    let root = tempfile::tempdir().unwrap();
    let db_dir = root.path().join("arc-db");
    let child = root.path().join("child");
    let parent = root.path().join("parent");

    write_files(
        &child,
        &[
            (
                "arcform.yaml",
                "\
name: child_env
secrets:
  api:
    type: bearer
    env:
      token: FWD_PROC_SECRET
outputs:
  - build/unrequested_dump.txt
  - build/env_dump.txt
  - build/sql_secret_count.txt
steps:
  - name: dump_unrequested
    command: \"printf '%s|%s|%s|%s' \\\"${PARENT_DOTENV_SECRET:-unset}\\\" \\\"${UNLISTED_PROC_VAR:-unset}\\\" \\\"${FWD_DOTENV_SECRET:-unset}\\\" \\\"${FWD_PROC_SECRET:-unset}\\\" > build/unrequested_dump.txt\"
    produces: [build/unrequested_dump.txt]
  - name: dump_requested
    command: \"printf '%s|%s|%s|%s' \\\"${PARENT_DOTENV_SECRET:-unset}\\\" \\\"${UNLISTED_PROC_VAR:-unset}\\\" \\\"${FWD_DOTENV_SECRET:-unset}\\\" \\\"${FWD_PROC_SECRET:-unset}\\\" > build/env_dump.txt\"
    secrets: [FWD_DOTENV_SECRET, FWD_PROC_SECRET]
    produces: [build/env_dump.txt]
  - name: check_sql_secret
    sql: models/check_secret.sql
    secrets: [api]
",
            ),
            (
                "models/check_secret.sql",
                "COPY (SELECT count(*) AS n FROM duckdb_secrets() WHERE name = 'api') TO 'build/sql_secret_count.txt' (FORMAT csv, HEADER false);\n",
            ),
        ],
    );

    let parent_manifest = |secrets: &str| {
        format!(
            "\
name: parent_env
dotenv: [.env]
steps:
  - name: call_child
    op: run_protocol@1
    with:
      protocol: ../child
      secrets:
{secrets}
      outputs:
        build/unrequested_dump.txt: build/unrequested_dump.txt
        build/env_dump.txt: build/env_dump.txt
        build/sql_secret_count.txt: build/sql_secret_count.txt
"
        )
    };
    write_files(
        &parent,
        &[
            (
                "arcform.yaml",
                &parent_manifest("        - FWD_DOTENV_SECRET\n        - FWD_PROC_SECRET"),
            ),
            (
                ".env",
                "PARENT_DOTENV_SECRET=secret_from_parent_dotenv_do_not_leak\nFWD_DOTENV_SECRET=dotenv_val_ok\n",
            ),
        ],
    );

    let (code, stdout, stderr) = run_arc(
        &parent,
        &db_dir,
        &["run"],
        &[
            ("UNLISTED_PROC_VAR", "proc_secret_do_not_leak"),
            ("FWD_PROC_SECRET", "proc_val_ok"),
        ],
        &[],
    );
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    // Unrelated command step does NOT see parent dotenv, unlisted process vars, or forwarded secrets.
    let unrequested = std::fs::read_to_string(parent.join("build/unrequested_dump.txt")).unwrap();
    assert_eq!(unrequested, "unset|unset|unset|unset");
    // Step explicitly declaring secrets receives forwarded secrets from --secrets-stdin, never parent dotenv/unlisted vars.
    let dumped = std::fs::read_to_string(parent.join("build/env_dump.txt")).unwrap();
    assert_eq!(dumped, "unset|unset|dotenv_val_ok|proc_val_ok");
    // DuckDB SQL step declaring secrets: [api] materialises TEMP SECRET from --secrets-stdin.
    let sql_cnt = std::fs::read_to_string(parent.join("build/sql_secret_count.txt")).unwrap();
    assert_eq!(sql_cnt.trim(), "1");

    // Child's own run log and .jsonl stream never leak forwarded secrets.
    let work_dir = subflow_work_dir(&parent, "call_child");
    let child_logs = run_log_paths(&work_dir);
    assert_eq!(child_logs.len(), 1);
    let child_json = std::fs::read_to_string(&child_logs[0]).unwrap();
    assert!(
        !child_json.contains("dotenv_val_ok") && !child_json.contains("proc_val_ok"),
        "child run log leaked secret:\n{child_json}"
    );
    let child_jsonl = std::fs::read_to_string(child_logs[0].with_extension("jsonl")).unwrap();
    assert!(
        !child_jsonl.contains("dotenv_val_ok") && !child_jsonl.contains("proc_val_ok"),
        "child .jsonl stream leaked secret:\n{child_jsonl}"
    );

    // Missing listed secret fails before spawning child, naming only the variable name.
    let logs_before = run_log_paths(&work_dir).len();
    std::fs::write(
        parent.join("arcform.yaml"),
        parent_manifest(
            "        - FWD_DOTENV_SECRET\n        - FWD_PROC_SECRET\n        - MISSING_SECRET_XYZ",
        ),
    )
    .unwrap();
    let (code, stdout, stderr) = run_arc(
        &parent,
        &db_dir,
        &["run"],
        &[("FWD_PROC_SECRET", "proc_val_ok")],
        &["MISSING_SECRET_XYZ"],
    );
    assert_ne!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(stderr.contains("MISSING_SECRET_XYZ"), "stderr:\n{stderr}");
    assert!(
        !stderr.contains("dotenv_val_ok") && !stderr.contains("proc_val_ok"),
        "secret values must never appear in error output:\n{stderr}"
    );
    assert_eq!(
        run_log_paths(&work_dir).len(),
        logs_before,
        "child must not be spawned when a required secret is missing"
    );
}

#[test]
fn cycle_detection_and_registry_ref_refusal() {
    let root = tempfile::tempdir().unwrap();
    let db_dir = root.path().join("arc-db");
    let dir_a = root.path().join("a");
    let dir_b = root.path().join("b");
    let dir_reg = root.path().join("reg_caller");

    write_files(
        &dir_a,
        &[(
            "arcform.yaml",
            "\
name: cycle_a
steps:
  - name: to_b
    op: run_protocol@1
    with:
      protocol: ../b
",
        )],
    );
    write_files(
        &dir_b,
        &[(
            "arcform.yaml",
            "\
name: cycle_b
steps:
  - name: to_a
    op: run_protocol@1
    with:
      protocol: ../a
",
        )],
    );

    let (code, stdout, stderr) = run_arc(&dir_a, &db_dir, &["run"], &[], &[]);
    assert_eq!(code, Some(1), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(
        stderr.contains("subflow cycle detected"),
        "expected cycle diagnostic in stderr:\n{stderr}"
    );
    let canon_a = std::fs::canonicalize(&dir_a).unwrap();
    let canon_b = std::fs::canonicalize(&dir_b).unwrap();
    assert!(
        stderr.contains(&*canon_a.to_string_lossy())
            && stderr.contains(&*canon_b.to_string_lossy()),
        "expected A and B canonical paths in cycle diagnostic:\n{stderr}"
    );

    // Registry ref parses cleanly and fails with structured not-enabled error.
    write_files(
        &dir_reg,
        &[(
            "arcform.yaml",
            "\
name: reg_caller
steps:
  - name: call_reg
    op: run_protocol@1
    with:
      protocol: acme/shared_checks@latest
",
        )],
    );
    let (code, stdout, stderr) = run_arc(&dir_reg, &db_dir, &["run"], &[], &[]);
    assert_ne!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(
        stderr.contains("acme/shared_checks@latest") && stderr.contains("not yet enabled"),
        "expected structured registry refusal in stderr:\n{stderr}"
    );
}

#[test]
fn directory_output_hand_back_replaces_existing_non_empty_directory_on_rerun() {
    let root = tempfile::tempdir().unwrap();
    let db_dir = root.path().join("arc-db");
    let child = root.path().join("child_dir");
    let parent = root.path().join("parent_dir");

    write_files(
        &child,
        &[
            (
                "arcform.yaml",
                "\
name: dir_producer
params:
  ver:
    default: v1
outputs:
  - build/out_dir/
steps:
  - name: emit_dir
    command: \"if [ \\\"$ARC_PARAM_VER\\\" = v1 ]; then mkdir -p build/out_dir/sub && printf 'v1-a' > build/out_dir/a.txt && printf 'v1-sub' > build/out_dir/sub/nested.txt; else mkdir -p build/out_dir && printf 'v2-a' > build/out_dir/a.txt && printf 'v2-b' > build/out_dir/b.txt; fi\"
    produces: [build/out_dir/]
",
            ),
        ],
    );

    write_files(
        &parent,
        &[(
            "arcform.yaml",
            "\
name: parent_dir_consumer
params:
  ver:
    default: v1
steps:
  - name: make_dir
    op: run_protocol@1
    with:
      protocol: ../child_dir
      params:
        ver: v1
      outputs:
        build/out_dir/: build/out_dir/
",
        )],
    );

    // Run 1 produces non-empty directory build/out_dir/ with nested file.
    let (code, stdout1, stderr1) = run_arc(&parent, &db_dir, &["run"], &[], &[]);
    assert_eq!(code, Some(0), "stdout:\n{stdout1}\nstderr:\n{stderr1}");
    assert_eq!(
        std::fs::read_to_string(parent.join("build/out_dir/a.txt")).unwrap(),
        "v1-a"
    );
    assert_eq!(
        std::fs::read_to_string(parent.join("build/out_dir/sub/nested.txt")).unwrap(),
        "v1-sub"
    );

    // Run 2 switches to v2 and re-runs with --force over the non-empty existing directory.
    let v2_manifest = std::fs::read_to_string(parent.join("arcform.yaml"))
        .unwrap()
        .replace("ver: v1", "ver: v2");
    std::fs::write(parent.join("arcform.yaml"), v2_manifest).unwrap();

    let (code, stdout2, stderr2) = run_arc(&parent, &db_dir, &["run", "--force"], &[], &[]);
    assert_eq!(code, Some(0), "stdout:\n{stdout2}\nstderr:\n{stderr2}");
    assert_eq!(
        std::fs::read_to_string(parent.join("build/out_dir/a.txt")).unwrap(),
        "v2-a"
    );
    assert_eq!(
        std::fs::read_to_string(parent.join("build/out_dir/b.txt")).unwrap(),
        "v2-b"
    );
    assert!(
        !parent.join("build/out_dir/sub").exists(),
        "stale nested directory must be removed when directory output is replaced"
    );
}

#[test]
fn arc_test_supports_inputs_parquet_break_fixtured_subflow_and_live_subflow() {
    let root = tempfile::tempdir().unwrap();
    let db_dir = root.path().join("arc-db");

    // Part A: standalone child with inputs: + Parquet break: test.
    let standalone = root.path().join("standalone_child");
    std::fs::create_dir_all(standalone.join("testdata")).unwrap();
    let parquet_path = standalone.join("testdata/items.parquet");
    {
        let conn = duckdb::Connection::open_in_memory().unwrap();
        let escaped = parquet_path.to_string_lossy().replace('\'', "''");
        conn.execute_batch(&format!(
            "COPY (SELECT * FROM (VALUES ('k1', 10), ('k2', 20)) t(code, qty)) TO '{escaped}' (FORMAT parquet);"
        ))
        .unwrap();
    }
    write_files(
        &standalone,
        &[
            (
                "arcform.yaml",
                "\
name: standalone_child
inputs:
  items:
    path: build/in/items.parquet
outputs:
  - build/summary.parquet
steps:
  - name: check_and_sum
    sql: models/sum.sql
",
            ),
            (
                "models/sum.sql",
                "CREATE OR REPLACE TABLE items_tbl AS FROM read_parquet('build/in/items.parquet');\n\
                 SELECT CASE WHEN count(*) = 0 THEN error('empty parquet input') END AS guard FROM items_tbl;\n\
                 COPY (SELECT count(*) AS n, sum(qty) AS total FROM items_tbl) TO 'build/summary.parquet' (FORMAT parquet);\n",
            ),
            (
                "tests.yaml",
                "\
- name: parquet input loads and sums
  risk: input rows drop silently
  fixtures:
    items: testdata/items.parquet
  checks:
    - SELECT total FROM read_parquet('build/summary.parquet') WHERE total <> 30

- name: empty parquet input is refused
  risk: empty parquet passes silently
  fixtures:
    build/in/items.parquet: testdata/items.parquet
  break:
    build/in/items.parquet: DELETE FROM fixture
  expect:
    fails_with: empty parquet input
",
            ),
        ],
    );

    let (code, stdout, stderr) = run_arc(&standalone, &db_dir, &["test"], &[], &[]);
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(
        stdout.contains("Passed parquet input loads and sums in "),
        "stdout:\n{stdout}"
    );
    assert!(
        stdout.contains("Passed empty parquet input is refused in "),
        "stdout:\n{stdout}"
    );

    // Part B: parent with fixtured http-fetch child and live child declaring allow_publish: true.
    let fetch_child = root.path().join("fetch_child");
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let dead_url = format!("http://{}/never", listener.local_addr().unwrap());
    write_files(
        &fetch_child,
        &[(
            "arcform.yaml",
            &format!(
                "\
name: fetch_child
outputs:
  - build/fetched.parquet
steps:
  - name: fetch
    op: http_fetch@1
    with:
      url: {dead_url}
      out: build/fetched.parquet
"
            ),
        )],
    );

    let live_child = root.path().join("live_child");
    let child_lake = root.path().join("live_child_lake/test.ducklake");
    write_files(
        &live_child,
        &[
            (
                "arcform.yaml",
                &format!(
                    "\
name: live_child
inputs:
  raw:
    path: build/in/raw.parquet
outputs:
  - build/norm.parquet
steps:
  - name: norm
    sql: models/norm.sql
  - name: publish
    op: ducklake_write@1
    with:
      public_base: https://lake.example/
      catalog: catalog/test.ducklake
      data_path: lake/
      local_catalog: {}
      tables:
        - table: demo.norm
          from: build/norm.parquet
          descriptor: norm.datapackage.json
      credential:
        type: r2
        bucket: test-bucket
        env:
          key_id: ARC_TEST_LAKE_KEY_ID
          secret: ARC_TEST_LAKE_SECRET
          account_id: ARC_TEST_LAKE_ACCOUNT_ID
",
                    child_lake.display()
                ),
            ),
            (
                "models/norm.sql",
                "COPY (SELECT upper(code) AS code, qty FROM read_parquet('build/in/raw.parquet')) TO 'build/norm.parquet' (FORMAT parquet);\n",
            ),
            (
                "norm.datapackage.json",
                "{\"name\": \"norm\", \"resources\": [{\"name\": \"norm\", \"path\": \"build/norm.parquet\", \"format\": \"parquet\", \"schema\": {\"fields\": [{\"name\": \"code\", \"type\": \"string\", \"description\": \"Code.\"}, {\"name\": \"qty\", \"type\": \"integer\", \"description\": \"Quantity.\"}], \"primaryKey\": [\"code\"]}}]}\n",
            ),
        ],
    );

    let parent = root.path().join("parent_suite");
    std::fs::create_dir_all(parent.join("testdata")).unwrap();
    {
        let conn = duckdb::Connection::open_in_memory().unwrap();
        let raw_p = parent.join("testdata/raw.parquet");
        let fetched_p = parent.join("testdata/fetched.parquet");
        conn.execute_batch(&format!(
            "COPY (SELECT 'ab' AS code, 5 AS qty) TO '{}' (FORMAT parquet);\n\
             COPY (SELECT 'AB' AS code, 2 AS mult) TO '{}' (FORMAT parquet);",
            raw_p.to_string_lossy().replace('\'', "''"),
            fetched_p.to_string_lossy().replace('\'', "''")
        ))
        .unwrap();
    }
    write_files(
        &parent,
        &[
            (
                "arcform.yaml",
                "\
name: parent_suite
inputs:
  seed:
    path: build/seed.parquet
steps:
  - name: run_live
    op: run_protocol@1
    with:
      protocol: ../live_child
      allow_publish: true
      inputs:
        raw: build/seed.parquet
      outputs:
        build/norm.parquet: build/live_norm.parquet
  - name: run_fetch
    op: run_protocol@1
    with:
      protocol: ../fetch_child
      outputs:
        build/fetched.parquet: build/fetched.parquet
  - name: combine
    sql: models/combine.sql
",
            ),
            (
                "models/combine.sql",
                "CREATE OR REPLACE TABLE combined AS\n\
                 SELECT l.code, l.qty * f.mult AS score\n\
                 FROM read_parquet('build/live_norm.parquet') l\n\
                 JOIN read_parquet('build/fetched.parquet') f USING (code);\n",
            ),
            (
                "tests.yaml",
                "\
- name: live child resolves from test copy without publishing while fixtured child skips fetch
  risk: sibling subflows break or publish during arc test
  fixtures:
    seed: testdata/raw.parquet
    run_fetch: testdata/fetched.parquet
  checks:
    - SELECT score FROM combined WHERE score <> 10
    - SELECT count(*) AS n FROM combined HAVING count(*) <> 1
",
            ),
        ],
    );

    let (code, stdout, stderr) = run_arc(&parent, &db_dir, &["test"], &[], &[]);
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(
        stdout.contains(
            "Passed live child resolves from test copy without publishing while fixtured child skips fetch in "
        ),
        "stdout:\n{stdout}"
    );
    assert!(
        listener.accept().is_err(),
        "fixtured fetch child must never contact the network"
    );
    assert!(
        !child_lake.exists(),
        "arc test must force --no-publish over allow_publish: true"
    );
    assert!(!live_child.join("build").exists());
    assert!(!parent.join("build").exists());
}

#[test]
fn hand_back_kind_mismatch_preserves_child_run_and_bubbled_checks_in_parent_log() {
    let root = tempfile::tempdir().unwrap();
    let db_dir = root.path().join("arc-db");
    let child = root.path().join("child_dir_mismatch");
    let parent = root.path().join("parent_dir_mismatch");

    write_files(
        &child,
        &[
            (
                "arcform.yaml",
                "\
name: child_parts
outputs:
  - build/parts/
steps:
  - name: make_parts
    command: \"mkdir -p build/parts && printf 'p1' > build/parts/p1.txt\"
    produces: [build/parts/]
  - name: ok_check
    check: checks/ok.sql
    risk: parts directory empty
",
            ),
            ("checks/ok.sql", "SELECT 1 AS bad WHERE 1 = 0;\n"),
        ],
    );

    write_files(
        &parent,
        &[(
            "arcform.yaml",
            "\
name: parent_parts
steps:
  - name: run_child
    op: run_protocol@1
    with:
      protocol: ../child_dir_mismatch
      outputs:
        build/parts: build/parts
",
        )],
    );

    let (code, stdout, stderr) = run_arc(&parent, &db_dir, &["run"], &[], &[]);
    assert_eq!(code, Some(2), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(
        stderr.contains("lacks a trailing '/'"),
        "expected kind mismatch error in stderr:\n{stderr}"
    );

    let logs = read_run_logs(&parent);
    assert_eq!(logs.len(), 1);
    let latest = &logs[0];
    assert_eq!(latest["run"]["checks"]["passed"], 1, "{latest}");
    let step = step_entry(latest, "run_child");
    assert_eq!(step["status"]["state"], "failed", "{step}");
    let child_run_id = step["child_run"]["run_id"]
        .as_str()
        .expect("failed step must carry child_run.run_id");
    assert!(!child_run_id.is_empty(), "{step}");

    let work_dir = subflow_work_dir(&parent, "run_child");
    let child_logs = read_run_logs(&work_dir);
    assert_eq!(child_logs.len(), 1);
    assert_eq!(child_logs[0]["run"]["run_id"], child_run_id);
}

#[test]
fn child_sql_reading_outside_child_folder_is_refused_before_spawning() {
    let root = tempfile::tempdir().unwrap();
    let db_dir = root.path().join("arc-db");
    let shared = root.path().join("shared");
    let child = root.path().join("child_escape");
    let parent = root.path().join("parent_escape");

    write_files(&shared, &[("x.csv", "id\n1\n")]);
    write_files(
        &child,
        &[
            (
                "arcform.yaml",
                "\
name: child_escape
steps:
  - name: read_outside
    sql: models/read_outside.sql
",
            ),
            (
                "models/read_outside.sql",
                "CREATE OR REPLACE TABLE t AS SELECT * FROM read_csv('../shared/x.csv');\n",
            ),
        ],
    );
    write_files(
        &parent,
        &[(
            "arcform.yaml",
            "\
name: parent_escape
steps:
  - name: run_child
    op: run_protocol@1
    with:
      protocol: ../child_escape
",
        )],
    );

    let (code, stdout, stderr) = run_arc(&parent, &db_dir, &["run"], &[], &[]);
    assert_ne!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(
        stderr.contains("read_outside") && stderr.contains("../shared/x.csv"),
        "expected escaping step and path in stderr:\n{stderr}"
    );
    assert!(
        !parent.join("build/.arcform/subflows").exists(),
        "boundary check must refuse before syncing or spawning child workspace"
    );
}

#[cfg(unix)]
#[test]
fn three_level_nested_subflow_forwards_directory_input_through_middle() {
    let root = tempfile::tempdir().unwrap();
    let db_dir = root.path().join("arc-db");
    let ext_parts = root.path().join("ext_parts");
    let dir_a = root.path().join("top_a");
    let dir_b = root.path().join("mid_b");
    let dir_c = root.path().join("leaf_c");

    write_files(
        &ext_parts,
        &[("p1.csv", "id,v\n1,10\n"), ("p2.csv", "id,v\n2,25\n")],
    );

    write_files(
        &dir_c,
        &[
            (
                "arcform.yaml",
                "\
name: leaf_c
inputs:
  parts:
    path: data/parts/
    kind: directory
    required: true
outputs:
  - build/c.parquet
steps:
  - name: agg
    sql: models/agg.sql
",
            ),
            (
                "models/agg.sql",
                "COPY (SELECT count(*) AS rows, sum(CAST(v AS BIGINT)) AS total FROM read_csv('data/parts/*.csv', header = true)) TO 'build/c.parquet' (FORMAT parquet);\n",
            ),
        ],
    );

    write_files(
        &dir_b,
        &[(
            "arcform.yaml",
            "\
name: mid_b
inputs:
  parts:
    path: data/parts/
    kind: directory
    required: true
outputs:
  - build/b.parquet
steps:
  - name: call_c
    op: run_protocol@1
    with:
      protocol: ../leaf_c
      inputs:
        parts: data/parts/
      outputs:
        build/c.parquet: build/b.parquet
",
        )],
    );

    write_files(
        &dir_a,
        &[(
            "arcform.yaml",
            "\
name: top_a
inputs:
  parts:
    path: data/parts/
    kind: directory
    required: true
outputs:
  - build/a.parquet
steps:
  - name: call_b
    op: run_protocol@1
    with:
      protocol: ../mid_b
      inputs:
        parts: data/parts/
      outputs:
        build/b.parquet: build/a.parquet
",
        )],
    );

    let input_arg = format!("parts={}", ext_parts.display());
    let (code, stdout, stderr) =
        run_arc(&dir_a, &db_dir, &["run", "--input", &input_arg], &[], &[]);
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert_eq!(
        read_parquet_rows(&dir_a.join("build/a.parquet"), "rows, total"),
        vec![vec!["2".to_string(), "35".to_string()]]
    );

    // Updating a file inside the external directory and re-running forwards the fresh view A -> B -> C.
    write_files(&ext_parts, &[("p3.csv", "id,v\n3,5\n")]);
    let (code2, stdout2, stderr2) = run_arc(&dir_a, &db_dir, &["run"], &[], &[]);
    assert_eq!(code2, Some(0), "stdout:\n{stdout2}\nstderr:\n{stderr2}");
    assert_eq!(
        read_parquet_rows(&dir_a.join("build/a.parquet"), "rows, total"),
        vec![vec!["3".to_string(), "40".to_string()]]
    );

    // A manually planted external symlink in the middle Protocol (not recorded in staged-inputs.json)
    // is still refused when forwarded to C.
    let rogue_dir = root.path().join("rogue_parts");
    write_files(&rogue_dir, &[("r.csv", "id,v\n9,99\n")]);
    let planted_b = root.path().join("planted_b");
    write_files(
        &planted_b,
        &[(
            "arcform.yaml",
            "\
name: planted_b
steps:
  - name: call_c
    op: run_protocol@1
    with:
      protocol: ../leaf_c
      inputs:
        parts: data/parts/
      outputs:
        build/c.parquet: build/b.parquet
",
        )],
    );
    std::fs::create_dir_all(planted_b.join("data")).unwrap();
    std::os::unix::fs::symlink(&rogue_dir, planted_b.join("data/parts")).unwrap();
    let (code_bad, stdout_bad, stderr_bad) = run_arc(&planted_b, &db_dir, &["run"], &[], &[]);
    assert_ne!(
        code_bad,
        Some(0),
        "stdout:\n{stdout_bad}\nstderr:\n{stderr_bad}"
    );
    assert!(
        stderr_bad.contains("outside") || stderr_bad.contains("escape"),
        "expected symlink escape refusal:\n{stderr_bad}"
    );
}

#[cfg(unix)]
#[test]
fn standalone_staged_input_in_child_does_not_block_parent_subflow_run() {
    let root = tempfile::tempdir().unwrap();
    let db_dir = root.path().join("arc-db");
    let ext_standalone_1 = root.path().join("ext_standalone_1");
    let ext_standalone_2 = root.path().join("ext_standalone_2");
    let child = root.path().join("child");
    let parent = root.path().join("parent");

    write_files(&ext_standalone_1, &[("s.csv", "v\n100\n")]);
    write_files(&ext_standalone_2, &[("s.csv", "v\n999\n")]);

    write_files(
        &child,
        &[
            (
                "arcform.yaml",
                "\
name: child
inputs:
  parts:
    path: data/parts/
    kind: directory
    required: true
outputs:
  - build/sum.parquet
steps:
  - name: sum_parts
    sql: models/sum.sql
",
            ),
            (
                "models/sum.sql",
                "COPY (SELECT sum(CAST(v AS BIGINT)) AS total FROM read_csv('data/parts/*.csv', header = true)) TO 'build/sum.parquet' (FORMAT parquet);\n",
            ),
        ],
    );

    // 1. Run child standalone with --input, leaving a recorded symlink at child/data/parts.
    let arg1 = format!("parts={}", ext_standalone_1.display());
    let (code, stdout, stderr) = run_arc(&child, &db_dir, &["run", "--input", &arg1], &[], &[]);
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(
        std::fs::symlink_metadata(child.join("data/parts"))
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert!(child.join("build/.arcform/staged-inputs.json").is_file());
    assert_eq!(
        read_parquet_rows(&child.join("build/sum.parquet"), "total"),
        vec![vec!["100".to_string()]]
    );

    // 2. Parent invokes child via run_protocol@1 supplying its own parts directory.
    write_files(
        &parent,
        &[
            (
                "arcform.yaml",
                "\
name: parent
steps:
  - name: call_child
    op: run_protocol@1
    with:
      protocol: ../child
      inputs:
        parts: data/parts/
      outputs:
        build/sum.parquet: build/out.parquet
",
            ),
            ("data/parts/p.csv", "v\n7\n"),
        ],
    );

    let (code_p1, stdout_p1, stderr_p1) = run_arc(&parent, &db_dir, &["run"], &[], &[]);
    assert_eq!(
        code_p1,
        Some(0),
        "stdout:\n{stdout_p1}\nstderr:\n{stderr_p1}"
    );
    assert_eq!(
        read_parquet_rows(&parent.join("build/out.parquet"), "total"),
        vec![vec!["7".to_string()]]
    );
    // Child's standalone symlink target remains untouched.
    assert_eq!(
        std::fs::canonicalize(child.join("data/parts")).unwrap(),
        std::fs::canonicalize(&ext_standalone_1).unwrap()
    );

    // 3. Re-running child standalone with a different --input does not perturb parent's authored hash.
    let arg2 = format!("parts={}", ext_standalone_2.display());
    let (code_c2, stdout_c2, stderr_c2) =
        run_arc(&child, &db_dir, &["run", "--input", &arg2], &[], &[]);
    assert_eq!(
        code_c2,
        Some(0),
        "stdout:\n{stdout_c2}\nstderr:\n{stderr_c2}"
    );

    let (code_p2, stdout_p2, stderr_p2) = run_arc(&parent, &db_dir, &["run"], &[], &[]);
    assert_eq!(
        code_p2,
        Some(0),
        "stdout:\n{stdout_p2}\nstderr:\n{stderr_p2}"
    );
    assert_eq!(
        common::step_outcome(&stdout_p2, "call_child"),
        "skip: hash_clean"
    );

    // 4. Removing staged-inputs.json turns child/data/parts into an unrecorded symlink, which must fail.
    std::fs::remove_file(child.join("build/.arcform/staged-inputs.json")).unwrap();
    let (code_bad, stdout_bad, stderr_bad) =
        run_arc(&parent, &db_dir, &["run", "--force"], &[], &[]);
    assert_ne!(
        code_bad,
        Some(0),
        "stdout:\n{stdout_bad}\nstderr:\n{stderr_bad}"
    );
    assert!(
        stderr_bad.contains("outside") || stderr_bad.contains("authored symlink"),
        "expected unrecorded symlink refusal:\n{stderr_bad}"
    );
}

#[test]
fn sql_write_into_input_directory_is_refused_before_staging_and_in_subflow() {
    let root = tempfile::tempdir().unwrap();
    let db_dir = root.path().join("arc-db");
    let ext_parts = root.path().join("ext_parts");
    let child = root.path().join("child_sql_write");
    let parent = root.path().join("parent_caller");

    write_files(&ext_parts, &[("a.csv", "id\n1\n")]);
    write_files(
        &child,
        &[
            (
                "arcform.yaml",
                "\
name: child_sql_write
inputs:
  parts:
    path: build/parts
    kind: directory
steps:
  - name: step_one
    command: \"touch build/step_one_ran\"
    produces: [build/step_one_ran]
  - name: write_inside
    sql: models/write_inside.sql
",
            ),
            (
                "models/write_inside.sql",
                "COPY (SELECT 1 AS x) TO 'build/parts/summary.csv';\n",
            ),
        ],
    );

    // 1. Standalone run with --input staging from ext_parts refuses before stage_inputs or step 1.
    let input_arg = format!("parts={}", ext_parts.display());
    let (code, stdout, stderr) =
        run_arc(&child, &db_dir, &["run", "--input", &input_arg], &[], &[]);
    assert_eq!(code, Some(1), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(
        stderr.contains("write_inside")
            && stderr.contains("build/parts/summary.csv")
            && stderr.contains("inputs.parts"),
        "expected step, written path, and input slot in stderr:\n{stderr}"
    );
    assert!(
        !child.join("build/step_one_ran").exists(),
        "step 1 must not run when SQL writes into an input"
    );
    assert!(
        !child.join("build/parts").exists(),
        "stage_inputs must not symlink input directory when refused"
    );
    assert!(
        !child.join("build/.arcform/staged-inputs.json").exists(),
        "staged-inputs.json must not be created when refused"
    );
    assert!(run_log_paths(&child).is_empty());
    assert!(
        !ext_parts.join("summary.csv").exists(),
        "external directory must remain completely untouched"
    );
    assert_eq!(
        std::fs::read_to_string(ext_parts.join("a.csv")).unwrap(),
        "id\n1\n"
    );

    // 2. Invoking the same Protocol via run_protocol@1 is refused before syncing or spawning child.
    write_files(
        &parent,
        &[
            (
                "arcform.yaml",
                "\
name: parent_caller
steps:
  - name: call_child
    op: run_protocol@1
    with:
      protocol: ../child_sql_write
      inputs:
        parts: data/parts/
",
            ),
            ("data/parts/a.csv", "id\n1\n"),
        ],
    );
    let (code_p, stdout_p, stderr_p) = run_arc(&parent, &db_dir, &["run"], &[], &[]);
    assert_eq!(code_p, Some(1), "stdout:\n{stdout_p}\nstderr:\n{stderr_p}");
    assert!(
        stderr_p.contains("write_inside")
            && stderr_p.contains("build/parts/summary.csv")
            && stderr_p.contains("inputs.parts"),
        "expected child SQL input-write refusal in stderr:\n{stderr_p}"
    );
    assert!(
        !parent.join("build/.arcform/subflows").exists(),
        "child boundary check must refuse before syncing or spawning child workspace"
    );
    assert!(!parent.join("data/parts/summary.csv").exists());
}

#[test]
fn directory_with_inputs_requires_trailing_slash_and_skips_unchanged_when_present() {
    let root = tempfile::tempdir().unwrap();
    let db_dir = root.path().join("arc-db");
    let child = root.path().join("child_dir_input");
    let parent_bad = root.path().join("parent_slashless");
    let parent_ok = root.path().join("parent_trailing_slash");

    write_files(
        &child,
        &[
            (
                "arcform.yaml",
                "\
name: child_dir_input
inputs:
  parts:
    path: data/parts/
    kind: directory
    required: true
outputs:
  - build/sum.parquet
steps:
  - name: sum_parts
    sql: models/sum.sql
",
            ),
            (
                "models/sum.sql",
                "COPY (SELECT sum(CAST(v AS BIGINT)) AS total FROM read_csv('data/parts/*.csv', header = true)) TO 'build/sum.parquet' (FORMAT parquet);\n",
            ),
        ],
    );

    // 1. Slash-less with.inputs path for a kind: directory child slot is refused cleanly.
    write_files(
        &parent_bad,
        &[
            (
                "arcform.yaml",
                "\
name: parent_slashless
steps:
  - name: call_child
    op: run_protocol@1
    with:
      protocol: ../child_dir_input
      inputs:
        parts: data/parts
      outputs:
        build/sum.parquet: build/out.parquet
",
            ),
            ("data/parts/p1.csv", "v\n10\n"),
            ("data/parts/p2.csv", "v\n5\n"),
        ],
    );
    let (code_bad, stdout_bad, stderr_bad) = run_arc(&parent_bad, &db_dir, &["run"], &[], &[]);
    assert_eq!(
        code_bad,
        Some(1),
        "stdout:\n{stdout_bad}\nstderr:\n{stderr_bad}"
    );
    assert!(
        stderr_bad.contains("parts")
            && stderr_bad.contains("data/parts")
            && stderr_bad.contains("data/parts/")
            && stderr_bad.contains("end with '/'"),
        "expected trailing slash refusal naming slot and path in stderr:\n{stderr_bad}"
    );
    assert!(
        !parent_bad.join("build/.arcform/subflows").exists(),
        "slash-less directory input must refuse before creating subflow workspace"
    );

    // 2. Checked-in directory input WITH trailing '/' runs once and skips as hash_clean when unchanged.
    write_files(
        &parent_ok,
        &[
            (
                "arcform.yaml",
                "\
name: parent_trailing_slash
steps:
  - name: call_child
    op: run_protocol@1
    with:
      protocol: ../child_dir_input
      inputs:
        parts: data/parts/
      outputs:
        build/sum.parquet: build/out.parquet
",
            ),
            ("data/parts/p1.csv", "v\n10\n"),
            ("data/parts/p2.csv", "v\n5\n"),
        ],
    );

    let (code1, stdout1, stderr1) = run_arc(&parent_ok, &db_dir, &["run"], &[], &[]);
    assert_eq!(code1, Some(0), "stdout:\n{stdout1}\nstderr:\n{stderr1}");
    assert_eq!(common::step_outcome(&stdout1, "call_child"), "ran");
    assert_eq!(
        read_parquet_rows(&parent_ok.join("build/out.parquet"), "total"),
        vec![vec!["15".to_string()]]
    );

    let work_dir = subflow_work_dir(&parent_ok, "call_child");
    assert_eq!(run_log_paths(&work_dir).len(), 1);

    let (code2, stdout2, stderr2) = run_arc(&parent_ok, &db_dir, &["run"], &[], &[]);
    assert_eq!(code2, Some(0), "stdout:\n{stdout2}\nstderr:\n{stderr2}");
    assert_eq!(
        common::step_outcome(&stdout2, "call_child"),
        "skip: hash_clean",
        "unchanged checked-in directory input with trailing '/' must skip as hash_clean"
    );
    assert_eq!(run_log_paths(&work_dir).len(), 1);

    // Editing a file inside the checked-in directory input invalidates the step on the next run.
    write_files(&parent_ok, &[("data/parts/p2.csv", "v\n25\n")]);
    let (code3, stdout3, stderr3) = run_arc(&parent_ok, &db_dir, &["run"], &[], &[]);
    assert_eq!(code3, Some(0), "stdout:\n{stdout3}\nstderr:\n{stderr3}");
    assert_eq!(common::step_outcome(&stdout3, "call_child"), "ran");
    assert_eq!(
        read_parquet_rows(&parent_ok.join("build/out.parquet"), "total"),
        vec![vec!["35".to_string()]]
    );
}

#[test]
fn sql_hook_write_into_input_directory_is_refused_before_staging_and_in_subflow() {
    let root = tempfile::tempdir().unwrap();
    let db_dir = root.path().join("arc-db");
    let ext_parts = root.path().join("ext_parts");
    let child = root.path().join("child_hook_write");
    let parent = root.path().join("parent_caller");

    write_files(&ext_parts, &[("a.csv", "id\n1\n")]);
    write_files(
        &child,
        &[
            (
                "arcform.yaml",
                "\
name: child_hook_write
inputs:
  parts:
    path: build/parts
    kind: directory
hooks:
  on_success:
    name: export_summary
    sql: hooks/export_summary.sql
steps:
  - name: step_one
    command: \"touch build/step_one_ran\"
    produces: [build/step_one_ran]
",
            ),
            (
                "hooks/export_summary.sql",
                "COPY (SELECT 1 AS x) TO 'build/parts/summary.csv';\n",
            ),
        ],
    );

    // 1. Standalone run with --input staging from ext_parts refuses before stage_inputs or step 1.
    let input_arg = format!("parts={}", ext_parts.display());
    let (code, stdout, stderr) =
        run_arc(&child, &db_dir, &["run", "--input", &input_arg], &[], &[]);
    assert_eq!(code, Some(1), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(
        stderr.contains("on_success")
            && stderr.contains("export_summary")
            && stderr.contains("build/parts/summary.csv")
            && stderr.contains("inputs.parts"),
        "expected hook, written path, and input slot in stderr:\n{stderr}"
    );
    assert!(
        !child.join("build/step_one_ran").exists(),
        "step 1 must not run when SQL hook writes into an input"
    );
    assert!(
        !child.join("build/parts").exists(),
        "stage_inputs must not symlink input directory when refused"
    );
    assert!(
        !child.join("build/.arcform/staged-inputs.json").exists(),
        "staged-inputs.json must not be created when refused"
    );
    assert!(run_log_paths(&child).is_empty());
    assert!(
        !ext_parts.join("summary.csv").exists(),
        "external directory must remain completely untouched"
    );
    assert_eq!(
        std::fs::read_to_string(ext_parts.join("a.csv")).unwrap(),
        "id\n1\n"
    );

    // 2. Invoking the same Protocol via run_protocol@1 is refused before syncing or spawning child.
    write_files(
        &parent,
        &[
            (
                "arcform.yaml",
                "\
name: parent_caller
steps:
  - name: call_child
    op: run_protocol@1
    with:
      protocol: ../child_hook_write
      inputs:
        parts: data/parts/
",
            ),
            ("data/parts/a.csv", "id\n1\n"),
        ],
    );
    let (code_p, stdout_p, stderr_p) = run_arc(&parent, &db_dir, &["run"], &[], &[]);
    assert_eq!(code_p, Some(1), "stdout:\n{stdout_p}\nstderr:\n{stderr_p}");
    assert!(
        stderr_p.contains("on_success")
            && stderr_p.contains("export_summary")
            && stderr_p.contains("build/parts/summary.csv")
            && stderr_p.contains("inputs.parts"),
        "expected child SQL hook input-write refusal in stderr:\n{stderr_p}"
    );
    assert!(
        !parent.join("build/.arcform/subflows").exists(),
        "child boundary check must refuse before syncing or spawning child workspace"
    );
    assert!(!parent.join("data/parts/summary.csv").exists());
}

#[cfg(unix)]
#[test]
fn forwarding_file_and_subdir_inside_recorded_staged_directory_input_succeeds() {
    let root = tempfile::tempdir().unwrap();
    let db_dir = root.path().join("arc-db");
    let ext_parts = root.path().join("ext_parts");
    let child = root.path().join("child");
    let parent = root.path().join("parent");

    write_files(
        &ext_parts,
        &[
            ("2024.csv", "v\n10\n"),
            ("2024/a.csv", "v\n20\n"),
            ("2024/b.csv", "v\n30\n"),
        ],
    );
    write_files(
        &child,
        &[
            (
                "arcform.yaml",
                "\
name: child_nested_parts
inputs:
  year:
    path: data/year.csv
  sub:
    path: data/sub/
    kind: directory
outputs:
  - build/total.parquet
steps:
  - name: sum_nested
    sql: models/sum.sql
",
            ),
            (
                "models/sum.sql",
                "COPY (\
                    SELECT (\
                        (SELECT sum(CAST(v AS BIGINT)) FROM read_csv('data/year.csv', header = true)) + \
                        (SELECT sum(CAST(v AS BIGINT)) FROM read_csv('data/sub/*.csv', header = true))\
                    ) AS total\
                ) TO 'build/total.parquet' (FORMAT parquet);\n",
            ),
        ],
    );
    write_files(
        &parent,
        &[(
            "arcform.yaml",
            "\
name: parent_forward_nested
inputs:
  parts:
    path: data/parts/
    kind: directory
outputs:
  - build/out.parquet
steps:
  - name: call_child
    op: run_protocol@1
    with:
      protocol: ../child
      inputs:
        year: data/parts/2024.csv
        sub: data/parts/2024/
      outputs:
        build/total.parquet: build/out.parquet
",
        )],
    );

    let arg = format!("parts={}", ext_parts.display());
    let (code, stdout, stderr) = run_arc(&parent, &db_dir, &["run", "--input", &arg], &[], &[]);
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert_eq!(
        read_parquet_rows(&parent.join("build/out.parquet"), "total"),
        vec![vec!["60".to_string()]]
    );
}

#[test]
fn child_with_command_step_reruns_and_advances_mapped_output_without_force() {
    let root = tempfile::tempdir().unwrap();
    let db_dir = root.path().join("arc-db");
    let child = root.path().join("cmd_child");
    let middle = root.path().join("mid_wrap");
    let parent = root.path().join("parent_direct");
    let nested_parent = root.path().join("parent_nested");

    write_files(
        &child,
        &[(
            "arcform.yaml",
            "\
name: cmd_child
outputs:
  - build/counter.txt
steps:
  - name: bump
    command: \"count=$(( $(cat build/seq 2>/dev/null || echo 0) + 1 )); printf '%s' \\\"$count\\\" > build/seq; cp build/seq build/counter.txt\"
    produces: [build/counter.txt]
",
        )],
    );

    write_files(
        &parent,
        &[(
            "arcform.yaml",
            "\
name: parent_direct
steps:
  - name: call_child
    op: run_protocol@1
    with:
      protocol: ../cmd_child
      outputs:
        build/counter.txt: build/counter.txt
",
        )],
    );

    // Run 1 without --force writes 1.
    let (code1, stdout1, stderr1) = run_arc(&parent, &db_dir, &["run"], &[], &[]);
    assert_eq!(code1, Some(0), "stdout:\n{stdout1}\nstderr:\n{stderr1}");
    assert_eq!(common::step_outcome(&stdout1, "call_child"), "ran");
    assert_eq!(
        std::fs::read_to_string(parent.join("build/counter.txt")).unwrap(),
        "1"
    );

    let work_dir = subflow_work_dir(&parent, "call_child");
    assert_eq!(run_log_paths(&work_dir).len(), 1);

    // Run 2 without --force MUST re-run the child because it contains a command: step.
    let (code2, stdout2, stderr2) = run_arc(&parent, &db_dir, &["run"], &[], &[]);
    assert_eq!(code2, Some(0), "stdout:\n{stdout2}\nstderr:\n{stderr2}");
    assert_eq!(
        common::step_outcome(&stdout2, "call_child"),
        "ran",
        "child containing command: step must not skip as hash_clean"
    );
    assert_eq!(
        std::fs::read_to_string(parent.join("build/counter.txt")).unwrap(),
        "2"
    );
    assert_eq!(run_log_paths(&work_dir).len(), 2);

    // Nested grandchild check: parent_nested -> mid_wrap -> cmd_child also re-runs without --force.
    write_files(
        &middle,
        &[(
            "arcform.yaml",
            "\
name: mid_wrap
outputs:
  - build/mid_counter.txt
steps:
  - name: call_leaf
    op: run_protocol@1
    with:
      protocol: ../cmd_child
      outputs:
        build/counter.txt: build/mid_counter.txt
",
        )],
    );
    write_files(
        &nested_parent,
        &[(
            "arcform.yaml",
            "\
name: parent_nested
steps:
  - name: call_mid
    op: run_protocol@1
    with:
      protocol: ../mid_wrap
      outputs:
        build/mid_counter.txt: build/final_counter.txt
",
        )],
    );

    let (ncode1, nstdout1, nstderr1) = run_arc(&nested_parent, &db_dir, &["run"], &[], &[]);
    assert_eq!(ncode1, Some(0), "stdout:\n{nstdout1}\nstderr:\n{nstderr1}");
    assert_eq!(common::step_outcome(&nstdout1, "call_mid"), "ran");
    assert_eq!(
        std::fs::read_to_string(nested_parent.join("build/final_counter.txt")).unwrap(),
        "1"
    );

    let (ncode2, nstdout2, nstderr2) = run_arc(&nested_parent, &db_dir, &["run"], &[], &[]);
    assert_eq!(ncode2, Some(0), "stdout:\n{nstdout2}\nstderr:\n{nstderr2}");
    assert_eq!(
        common::step_outcome(&nstdout2, "call_mid"),
        "ran",
        "parent calling pure-wrapper middle over command grandchild must re-run"
    );
    assert_eq!(
        std::fs::read_to_string(nested_parent.join("build/final_counter.txt")).unwrap(),
        "2"
    );
}

#[test]
fn unsupplied_optional_staged_input_in_build_is_cleaned_before_child_runs() {
    let root = tempfile::tempdir().unwrap();
    let db_dir = root.path().join("arc-db");
    let child = root.path().join("opt_child");
    let parent = root.path().join("opt_parent");

    write_files(
        &child,
        &[(
            "arcform.yaml",
            "\
name: opt_child
inputs:
  lookup:
    path: build/lookup.csv
    required: false
outputs:
  - build/seen.txt
steps:
  - name: inspect
    command: \"printf '%s|%s' \\\"${ARC_INPUT_LOOKUP:-absent}\\\" \\\"$(test -e build/lookup.csv && echo present || echo absent)\\\" > build/seen.txt\"
    produces: [build/seen.txt]
",
        )],
    );

    let parent_with_input = "\
name: opt_parent
steps:
  - name: call_child
    op: run_protocol@1
    with:
      protocol: ../opt_child
      inputs:
        lookup: data/lookup.csv
      outputs:
        build/seen.txt: build/seen.txt
";
    write_files(
        &parent,
        &[
            ("arcform.yaml", parent_with_input),
            ("data/lookup.csv", "k,v\n1,a\n"),
        ],
    );

    // Run 1: parent supplies the optional build/lookup.csv input.
    let (code1, stdout1, stderr1) = run_arc(&parent, &db_dir, &["run"], &[], &[]);
    assert_eq!(code1, Some(0), "stdout:\n{stdout1}\nstderr:\n{stderr1}");
    assert_eq!(common::step_outcome(&stdout1, "call_child"), "ran");

    let work_dir = subflow_work_dir(&parent, "call_child");
    let canon_work = std::fs::canonicalize(&work_dir).unwrap();
    assert_eq!(
        std::fs::read_to_string(parent.join("build/seen.txt")).unwrap(),
        format!("{}|present", canon_work.join("build/lookup.csv").display())
    );
    assert!(work_dir.join("build/.arcform/staged-inputs.json").is_file());

    // Run 2: parent removes `lookup` from `with.inputs`. The previously staged file in
    // work/build/lookup.csv and its staged-inputs.json entry must be cleaned before spawning.
    let parent_without_input = "\
name: opt_parent
steps:
  - name: call_child
    op: run_protocol@1
    with:
      protocol: ../opt_child
      outputs:
        build/seen.txt: build/seen.txt
";
    write_files(&parent, &[("arcform.yaml", parent_without_input)]);

    let (code2, stdout2, stderr2) = run_arc(&parent, &db_dir, &["run"], &[], &[]);
    assert_eq!(code2, Some(0), "stdout:\n{stdout2}\nstderr:\n{stderr2}");
    assert_eq!(common::step_outcome(&stdout2, "call_child"), "ran");
    assert_eq!(
        std::fs::read_to_string(parent.join("build/seen.txt")).unwrap(),
        "absent|absent"
    );
    assert!(
        std::fs::symlink_metadata(work_dir.join("build/lookup.csv")).is_err(),
        "stale staged build/lookup.csv must be unlinked from child work dir"
    );
    assert!(
        !work_dir.join("build/.arcform/staged-inputs.json").exists(),
        "empty staged-inputs.json should be cleaned up"
    );
}

#[test]
fn pure_child_with_warned_check_reruns_and_preserves_fail_on_warn_on_unchanged_rerun() {
    let root = tempfile::tempdir().unwrap();
    let db_dir = root.path().join("arc-db");
    let child = root.path().join("warn_child");
    let parent = root.path().join("warn_parent");

    write_files(
        &child,
        &[
            (
                "arcform.yaml",
                "\
name: warn_child
outputs:
  - build/out.parquet
steps:
  - name: build
    sql: models/build.sql
  - name: warn_chk
    check: checks/warn_chk.sql
    risk: negative values present
    severity: warn
",
            ),
            (
                "models/build.sql",
                "COPY (SELECT -1 AS val) TO 'build/out.parquet' (FORMAT parquet);\n",
            ),
            (
                "checks/warn_chk.sql",
                "SELECT val FROM read_parquet('build/out.parquet') WHERE val < 0;\n",
            ),
        ],
    );

    write_files(
        &parent,
        &[(
            "arcform.yaml",
            "\
name: warn_parent
steps:
  - name: call_child
    op: run_protocol@1
    with:
      protocol: ../warn_child
      outputs:
        build/out.parquet: build/out.parquet
",
        )],
    );

    // Run 1 with --fail-on-warn must exit 2 and record warned == 1.
    let (code1, stdout1, stderr1) = run_arc(&parent, &db_dir, &["run", "--fail-on-warn"], &[], &[]);
    assert_eq!(code1, Some(2), "stdout:\n{stdout1}\nstderr:\n{stderr1}");
    assert_eq!(common::step_outcome(&stdout1, "call_child"), "ran");

    // Run 2 (unchanged) with --fail-on-warn must NOT skip as hash_clean: must still exit 2.
    let (code2, stdout2, stderr2) = run_arc(&parent, &db_dir, &["run", "--fail-on-warn"], &[], &[]);
    assert_eq!(code2, Some(2), "stdout:\n{stdout2}\nstderr:\n{stderr2}");
    assert_eq!(
        common::step_outcome(&stdout2, "call_child"),
        "ran",
        "pure child with warned check must re-run so --fail-on-warn stays consistent"
    );

    let logs = read_run_logs(&parent);
    assert_eq!(logs.len(), 2, "expected 2 parent run logs");
    for log in &logs {
        assert_eq!(
            log["run"]["checks"],
            serde_json::json!({"passed": 0, "warned": 1, "failed": 0}),
            "{log}"
        );
        let step = step_entry(log, "call_child");
        let flagged = step["child_run"]["flagged_checks"].as_array().unwrap();
        assert_eq!(flagged.len(), 1, "{step}");
        assert_eq!(flagged[0]["name"], "warn_chk", "{step}");

        let run_id = log["run"]["run_id"].as_str().unwrap();
        let (show_code, show_json_str, show_err) = run_arc(
            &parent,
            &db_dir,
            &["runs", "show", run_id, "--checks", "--json"],
            &[],
            &[],
        );
        assert_eq!(show_code, Some(0), "{show_err}");
        let show_json: serde_json::Value = serde_json::from_str(&show_json_str).unwrap();
        assert_eq!(
            show_json["checks_summary"],
            serde_json::json!({"passed": 0, "warned": 1, "failed": 0}),
            "{show_json}"
        );
        let checks = show_json["checks"].as_array().unwrap();
        assert_eq!(checks.len(), 1, "{show_json}");
        assert_eq!(checks[0]["name"], "call_child/warn_chk", "{show_json}");
        assert_eq!(checks[0]["severity"], "warn", "{show_json}");
    }

    let work_dir = subflow_work_dir(&parent, "call_child");
    assert_eq!(run_log_paths(&work_dir).len(), 2);
}
