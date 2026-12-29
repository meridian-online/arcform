//! End to end for the `ydf` and `ydf_apply` operators: a real `arc run` of a Protocol that trains a forest with `ydf` and scores with
//! `ydf_apply`, so the
//! whole route is exercised, arc to `uv` to the frozen script to YDF. The unit tests in
//! `src/operator/tests/packaged_scripts.rs` read the argv; this is the test that would catch a script that
//! cannot import `ydf` once arc has put it in the temp directory.
//!
//! It needs `uv` (YDF and pyarrow resolve on first use), so the test is
//! `#[ignore]`d and fails without `uv` when asked for. CI runs it with
//! `--run-ignored all` in `test-uv-operators`.

use std::process::Command;

/// `uv` on PATH, or a hard failure. Only called from a test carrying `#[ignore]`:
/// asking for the ignored tests is a claim that `uv` is here, so a missing one fails.
fn require_uv() {
    let found = Command::new("uv")
        .arg("--version")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false);
    assert!(
        found,
        "`uv` must be on PATH: this test is #[ignore]d so an ordinary machine skips it, \
         and running it with --include-ignored claims `uv` is installed"
    );
}

const MANIFEST: &str = "\
name: ydf_fixture
engine: duckdb
db: build/fixture.duckdb

steps:
  - name: predict_kind
    op: ydf@1
    with:
      train: build/train.parquet
      label: kind
      features: [size]
      num_trees: 10
      out: build/predicted.parquet
      model: build/kind_model
  - name: score_again
    op: ydf_apply@1
    with:
      model: build/kind_model
      score: build/train.parquet
      out: build/again.parquet
";

#[test]
#[ignore = "needs `uv` and resolves YDF from the network: run under ci.yml's \
            test-uv-operators job, which passes --run-ignored all"]
fn a_protocol_trains_a_forest_and_writes_its_predictions_and_model() {
    require_uv();
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    std::fs::create_dir_all(dir.join("build")).unwrap();
    let conn = duckdb::Connection::open_in_memory().unwrap();
    conn.execute_batch(&format!(
        "COPY (SELECT i AS id, (i % 100)::DOUBLE AS size, \
               CASE WHEN i % 100 >= 50 THEN 'big' ELSE 'small' END AS kind \
               FROM range(200) t(i)) TO '{}' (FORMAT parquet)",
        dir.join("build/train.parquet").display()
    ))
    .unwrap();
    std::fs::write(dir.join("arcform.yaml"), MANIFEST).unwrap();

    let out = Command::new(env!("CARGO_BIN_EXE_arc"))
        .current_dir(dir)
        .env("ARCFORM_DB_DIR", std::env::temp_dir().join("arc-tests-db"))
        .arg("run")
        .output()
        .expect("spawn arc run");
    assert!(
        out.status.success(),
        "arc run failed:\n{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    let (rows, right): (i64, i64) = conn
        .query_row(
            &format!(
                "SELECT count(*), count(*) FILTER (WHERE prediction = kind) \
                 FROM read_parquet('{}')",
                dir.join("build/predicted.parquet").display()
            ),
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(rows, 200);
    assert!(
        right >= 190,
        "only {right} of 200 rows predicted their own class"
    );
    assert!(dir.join("build/kind_model/header.pb").is_file());

    // The saved model, loaded by a step of its own, gives the same answers.
    let differing: i64 = conn
        .query_row(
            &format!(
                "SELECT count(*) FROM (FROM read_parquet('{0}/predicted.parquet') \
                 EXCEPT ALL FROM read_parquet('{0}/again.parquet'))",
                dir.join("build").display()
            ),
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(differing, 0);
}
