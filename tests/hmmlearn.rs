//! End to end for the `hmmlearn` operator: a real `arc run` of a one-step Protocol, so the whole
//! route is exercised, arc to `uv` to the frozen script to hmmlearn. The unit tests in
//! `src/operator/hmmlearn.rs` read the argv, and the script's own suites in `operators/hmmlearn` test the
//! results; this is the test that would catch a script that cannot run from where arc puts
//! it, or an argument it cannot read.
//!
//! It needs `uv` (the packages resolve on first use), so the test is `#[ignore]`d and
//! fails without `uv` when asked for. CI runs it with `--run-ignored all` in `test-uv-operators`.

use std::process::Command;

const MANIFEST: &str = "\
name: hmmlearn_fixture
engine: duckdb
db: build/fixture.duckdb

steps:
  - name: find_states
    op: hmmlearn@1
    with:
      input: build/readings.parquet
      sequence: machine
      order_by: step
      values: [heat, hum]
      states: 2
      emissions: gaussian
      covariance: diag
      restarts: 3
      iterations: 200
      seed: 7
      out: build/hmmlearn/states.parquet
      parameters: build/hmmlearn/model.parquet
      log_likelihoods: build/hmmlearn/fit.parquet
";

#[test]
#[ignore = "needs `uv` and resolves hmmlearn from the network: run under ci.yml's \
            test-uv-operators job, which passes --run-ignored all"]
fn a_protocol_finds_the_states_behind_two_sequences() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    std::fs::create_dir_all(dir.join("build")).unwrap();
    let conn = duckdb::Connection::open_in_memory().unwrap();
    let at = |path: &str| dir.join(path).display().to_string();
    // Two machines, read 40 and 25 times, cold for ten steps and then hot for ten. The
    // rows are written backwards, so the step has to put them in order.
    conn.execute_batch(&format!(
        "COPY (SELECT machine, step, 20 + 50 * (step // 10 % 2) + step % 3 AS heat, \
                      5 - 4 * (step // 10 % 2) + step % 3 AS hum \
               FROM (VALUES ('a', 40), ('b', 25)) m(machine, n), range(40) s(step) \
               WHERE step < n ORDER BY step DESC) TO '{}' (FORMAT parquet);",
        at("build/readings.parquet"),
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
            "SELECT concat_ws(' ', count(*), count(*) FILTER (state = step // 10 % 2)) \
             FROM read_parquet('{}')",
            at("build/hmmlearn/states.parquet")
        )),
        "65 65"
    );
    assert_eq!(
        text(format!(
            "SELECT string_agg(concat_ws(' ', state, value_column, round(value)::INTEGER), '; ' \
                               ORDER BY state, value_column) \
             FROM read_parquet('{}') WHERE parameter = 'mean'",
            at("build/hmmlearn/model.parquet")
        )),
        "0 heat 21; 0 hum 6; 1 heat 71; 1 hum 2"
    );
    assert_eq!(
        text(format!(
            "SELECT string_agg(concat_ws(' ', machine, rows, isfinite(log_likelihood)), '; ' \
                               ORDER BY machine) FROM read_parquet('{}')",
            at("build/hmmlearn/fit.parquet")
        )),
        "a 40 true; b 25 true"
    );
}
