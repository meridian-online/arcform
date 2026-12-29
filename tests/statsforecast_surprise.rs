//! End to end for the `statsforecast` and `surprise` operators: a real `arc run` of a
//! two-step Protocol, so the whole route is exercised, arc to `uv` to the frozen scripts
//! to statsforecast and Surprise. The unit tests in `src/operator/tests/packaged_scripts.rs` read the argv, and
//! the scripts' own suites in `operators/` test the results; this is the test that would
//! catch a script that cannot run from where arc puts it, or an argument it cannot read.
//!
//! It needs `uv` (the packages resolve on first use), so the test is `#[ignore]`d and
//! fails without `uv` when asked for. CI runs it with `--run-ignored all` in `test-uv-operators`.

use std::process::Command;

const MANIFEST: &str = "\
name: forecast_recommend_fixture
engine: duckdb
db: build/fixture.duckdb

steps:
  - name: forecast_sales
    op: statsforecast@1
    with:
      input: build/sales.parquet
      series: shop
      time: month
      value: sales
      horizon: 2
      model: seasonal_naive
      levels: [90]
      out: build/forecast/sales.parquet
  - name: recommend_films
    op: surprise@1
    with:
      ratings: build/ratings.parquet
      user: viewer
      item: film
      rating: stars
      factors: 2
      top_n: 1
      out: build/recommend/top.parquet
      predictions: build/recommend/all.parquet
";

#[test]
#[ignore = "needs `uv` and resolves statsforecast and Surprise from the network: run under \
            ci.yml's test-uv-operators job, which passes --run-ignored all"]
fn a_protocol_forecasts_a_series_and_recommends_items() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    std::fs::create_dir_all(dir.join("build")).unwrap();
    let conn = duckdb::Connection::open_in_memory().unwrap();
    let at = |path: &str| dir.join(path).display().to_string();
    // Two years of months whose value is the month's number, so the season repeats; and
    // three films, of which each viewer has rated all but one.
    conn.execute_batch(&format!(
        "COPY (SELECT 'north' AS shop, (DATE '2023-01-01' + to_months(i::INTEGER))::DATE AS month, \
                      (i % 12) + 1 AS sales FROM range(24) t(i)) TO '{}' (FORMAT parquet);
         COPY (SELECT v AS viewer, 'film' || f AS film, 1 + (v + f) % 5 AS stars \
               FROM range(6) a(v), range(3) b(f) WHERE f <> v % 3) TO '{}' (FORMAT parquet);",
        at("build/sales.parquet"),
        at("build/ratings.parquet"),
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
        "arc run failed (it needs `uv` on PATH):\n{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    let text = |sql: String| -> String { conn.query_row(&sql, [], |r| r.get(0)).unwrap() };
    assert_eq!(
        text(format!(
            "SELECT string_agg(concat_ws(' ', shop, month, model, forecast::INTEGER, \
                                         lower_90 <= forecast AND forecast <= upper_90), '; ' \
                               ORDER BY month) FROM read_parquet('{}')",
            at("build/forecast/sales.parquet")
        )),
        "north 2025-01-01 seasonal_naive 1 true; north 2025-02-01 seasonal_naive 2 true"
    );
    // The one film each viewer has not rated is both the top item and the only prediction.
    for path in ["build/recommend/top.parquet", "build/recommend/all.parquet"] {
        assert_eq!(
            text(format!(
                "SELECT string_agg(viewer || ' ' || film, '; ' ORDER BY viewer) \
                 FROM read_parquet('{}') WHERE predicted_rating BETWEEN 1 AND 5",
                at(path)
            )),
            "0 film0; 1 film1; 2 film2; 3 film0; 4 film1; 5 film2",
            "{path}"
        );
    }
}
