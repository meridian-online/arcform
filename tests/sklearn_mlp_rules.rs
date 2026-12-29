//! End to end for the `sklearn_mlp` and `rules` operators: a real `arc run` of a two-step
//! Protocol, so the whole route is exercised, arc to `uv` to the frozen scripts to their
//! libraries. The unit tests beside each operator read the argv; this is the test that
//! would catch a script that cannot import its packages once arc has put it in the temp
//! directory.
//!
//! It needs `uv` (the packages resolve on first use), so the test is `#[ignore]`d and
//! fails without `uv` when asked for. CI runs it with `--run-ignored all` in `test-uv-operators`.

use std::process::Command;

const MANIFEST: &str = r#"
name: sklearn_mlp_rules_fixture
engine: duckdb
db: build/fixture.duckdb

steps:
  - name: train_network
    op: sklearn_mlp@1
    with:
      train: build/train.parquet
      label: kind
      features: [size, -shade]
      hidden_layers: [8]
      solver: lbfgs
      model: build/network
      out: build/predicted.parquet
  - name: describe_big
    op: rules@1
    with:
      input: build/train.parquet
      label: kind
      positive: big
      features: [size, -shade]
      out: build/rules.parquet
"#;

#[test]
#[ignore = "needs `uv` and resolves scikit-learn and the rule libraries from the network: run \
            under ci.yml's test-uv-operators job, which passes --run-ignored all"]
fn a_protocol_trains_a_network_and_finds_the_rule_behind_the_label() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    std::fs::create_dir_all(dir.join("build")).unwrap();
    let at = |name: &str| dir.join("build").join(name).display().to_string();
    let conn = duckdb::Connection::open_in_memory().unwrap();
    conn.execute_batch(&format!(
        "COPY (SELECT i AS id, (i % 100)::DOUBLE AS size, \
               CASE WHEN i % 3 = 0 THEN 'dark' ELSE 'light' END AS \"-shade\", \
               CASE WHEN i % 100 >= 50 THEN 'big' ELSE 'small' END AS kind \
               FROM range(300) t(i)) TO '{}' (FORMAT parquet)",
        at("train.parquet")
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
        "arc run failed; it needs `uv` on PATH:\n{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    let right: i64 = conn
        .query_row(
            &format!(
                "SELECT count(*) FILTER (WHERE prediction = kind) FROM read_parquet('{}')",
                at("predicted.parquet")
            ),
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(
        right >= 285,
        "only {right} of 300 rows predicted their own class"
    );
    let record: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(at("network/model.json")).unwrap()).unwrap();
    assert_eq!(record["library"], "scikit-learn");
    assert!(dir.join("build/network/model.skops").is_file());

    // The rules together are the label's own definition, so their conditions, run as SQL,
    // cover the group and nothing else.
    let mut statement = conn
        .prepare(&format!(
            "SELECT condition FROM read_parquet('{}')",
            at("rules.parquet")
        ))
        .unwrap();
    let conditions: Vec<String> = statement
        .query_map([], |r| r.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert!(!conditions.is_empty());
    let wrong: i64 = conn
        .query_row(
            &format!(
                "SELECT count(*) FROM read_parquet('{}') WHERE (kind = 'big') <> (({}))",
                at("train.parquet"),
                conditions.join(") OR (")
            ),
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(wrong, 0, "{conditions:?}");
}
