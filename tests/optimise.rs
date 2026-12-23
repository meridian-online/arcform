//! End to end for the `optimise` operator: a real `arc run` of a Protocol that states a
//! problem in SQL, solves it and reads the answer back, so the whole route is exercised,
//! arc to `uv` to the frozen script to HiGHS. The unit tests in `src/operator.rs` read the
//! argv, and the script's own suites in `operators/optimise` test the results; this is the
//! test that would catch a script that cannot run from where arc puts it, or an argument
//! it cannot read.
//!
//! It needs `uv` (the packages resolve on first use), so the test is `#[ignore]`d and
//! fails without `uv` when asked for. CI runs it with `--include-ignored` in the job that
//! installs `uv`.

use std::process::Command;

const MANIFEST: &str = "\
name: optimise_fixture
engine: duckdb
db: build/fixture.duckdb

steps:
  - name: plan
    op: optimise@1
    with:
      variables: build/products.parquet
      variable: product
      objective: profit
      type: kind
      sense: maximise
      constraints: build/plants.parquet
      constraint: plant
      constraint_upper: hours_free
      coefficients: build/hours.parquet
      coefficient: hours
      time_limit: 60
      mip_gap: 0
      out: build/plan/values.parquet
      summary: build/plan/status.parquet
  - name: curve
    op: optimise@1
    with:
      variables: build/line.parquet
      variable: product
      objective: slope
      sense: minimise
      quadratic: build/curve.parquet
      other_variable: other
      coefficient: bend
      out: build/curve/values.parquet
      summary: build/curve/status.parquet
";

#[test]
#[ignore = "needs `uv` and resolves HiGHS from the network: run under ci.yml's uv job, which \
            passes --include-ignored"]
fn a_protocol_solves_a_mixed_integer_and_a_quadratic_problem() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    std::fs::create_dir_all(dir.join("build")).unwrap();
    let conn = duckdb::Connection::open_in_memory().unwrap();
    // The Wyndor Glass Co. problem of Hillier and Lieberman, "Introduction to Operations
    // Research": 2 batches of doors and 6 of windows, for 36. Then x squared less 6x,
    // which is least at 3, for -9.
    for (sql, path) in [
        (
            "SELECT * FROM (VALUES ('doors', 3, 'integer'), ('windows', 5, 'continuous')) \
             t(product, profit, kind)",
            "products",
        ),
        (
            "SELECT * FROM (VALUES (1, 4), (2, 12), (3, 18)) t(plant, hours_free)",
            "plants",
        ),
        (
            "SELECT * FROM (VALUES (1, 'doors', 1), (2, 'windows', 2), (3, 'doors', 3), \
             (3, 'windows', 2)) t(plant, product, hours)",
            "hours",
        ),
        ("SELECT 'x' AS product, -6.0 AS slope", "line"),
        ("SELECT 'x' AS product, 'x' AS other, 1.0 AS bend", "curve"),
    ] {
        let at = dir.join(format!("build/{path}.parquet"));
        conn.execute_batch(&format!(
            "COPY ({sql}) TO '{}' (FORMAT parquet)",
            at.display()
        ))
        .unwrap();
    }
    std::fs::write(dir.join("arcform.yaml"), MANIFEST).unwrap();

    let out = Command::new(env!("CARGO_BIN_EXE_arc"))
        .current_dir(dir)
        .env("ARCFORM_DB_DIR", std::env::temp_dir().join("arc-tests-db"))
        .arg("run")
        .output()
        .expect("spawn arc run");
    assert!(
        out.status.success(),
        "arc run failed (it needs `uv` on PATH):\n{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    for (step, values, status) in [
        (
            "plan",
            "doors 2.000, windows 6.000",
            "optimal mixed_integer 36.000",
        ),
        ("curve", "x 3.000", "optimal quadratic -9.000"),
    ] {
        let text = |sql: String| -> String { conn.query_row(&sql, [], |r| r.get(0)).unwrap() };
        let at = dir.join("build").join(step);
        assert_eq!(
            text(format!(
                "SELECT string_agg(printf('%s %.3f', product, value), ', ' ORDER BY product) \
                 FROM '{}'",
                at.join("values.parquet").display()
            )),
            values
        );
        assert_eq!(
            text(format!(
                "SELECT printf('%s %s %.3f', status, problem, objective) FROM '{}'",
                at.join("status.parquet").display()
            )),
            status
        );
    }
}
