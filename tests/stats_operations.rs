//! End-to-end tests for `fit-survival`, `evaluate-distribution` and
//! `estimate-density` (`src/record/stats_ops.rs`), recorded and run through the
//! real `arc` binary and compared with `lifelines`, `scipy.stats`,
//! `scikit-learn` and a reference Ram and Gray density estimation tree
//! (`tests/fixtures/stats/reference.py` -> `reference.json`).
//!
//! Everything that runs in plain DuckDB SQL (`fit-survival` and
//! `estimate-density`, plus argument validation for `evaluate-distribution`)
//! runs unconditionally. Tests that install `stochastic` from Query.Farm are
//! `#[ignore]`d and run by the DuckDB 2.0.1 step of `.github/workflows/ci.yml`.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::OnceLock;

use serde_json::Value;

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/stats")
        .join(name)
}

fn reference() -> Value {
    serde_json::from_slice(&std::fs::read(fixture("reference.json")).unwrap()).unwrap()
}

fn assert_close(got: f64, want: f64, tol: f64, label: &str) {
    assert!(
        (got - want).abs() <= tol,
        "{label}: got {got}, expected {want} (diff {}, tol {tol})",
        (got - want).abs()
    );
}

fn assert_rel_close(got: f64, want: f64, rel_tol: f64, abs_floor: f64, label: &str) {
    let tol = abs_floor.max(want.abs() * rel_tol);
    assert!(
        (got - want).abs() <= tol,
        "{label}: got {got}, expected {want} (diff {}, tol {tol})",
        (got - want).abs()
    );
}

struct Protocol {
    _root: tempfile::TempDir,
    dir: PathBuf,
    duckdb: Option<PathBuf>,
}

impl Protocol {
    fn new(seed: &str) -> Self {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("proto");
        std::fs::create_dir_all(dir.join("models")).unwrap();
        std::fs::copy(fixture("rossi.csv"), dir.join("rossi.csv")).unwrap();
        std::fs::write(
            dir.join("arcform.yaml"),
            "name: stats\nengine: duckdb\ndb: stats.duckdb\n\nsteps:\n  - name: seed\n    sql: models/01_seed.sql\n",
        )
        .unwrap();
        std::fs::write(dir.join("models/01_seed.sql"), seed).unwrap();
        Protocol {
            _root: root,
            dir,
            duckdb: None,
        }
    }

    fn live(mut self) -> Self {
        self.duckdb = Some(live_duckdb());
        self
    }

    fn arc(&self, args: &[&str]) -> Output {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_arc"));
        cmd.current_dir(&self.dir)
            .env("ARCFORM_HISTORY_DIR", self.dir.join("../history"))
            .args(args);
        if let Some(bin) = &self.duckdb {
            cmd.env("ARC_DUCKDB_BIN", bin);
        }
        cmd.output().expect("spawn arc")
    }

    fn ok(&self, args: &[&str]) -> Output {
        let out = self.arc(args);
        assert!(
            out.status.success(),
            "arc {args:?} failed:\n{}\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        out
    }

    fn fails(&self, args: &[&str]) -> String {
        let out = self.arc(args);
        assert!(!out.status.success(), "arc {args:?} unexpectedly succeeded");
        format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        )
    }

    fn record_args<'a>(op: &'a str, on: &'a str, name: &'a str, rest: &[&'a str]) -> Vec<&'a str> {
        let mut args = vec!["operation", "record", op, "--on", on, "--name", name];
        for pair in rest {
            match pair.strip_prefix("read:") {
                Some(read) => args.extend(["--read", read]),
                None => args.extend(["--arg", pair]),
            }
        }
        args
    }

    fn record(&self, op: &str, on: &str, name: &str, rest: &[&str]) -> Output {
        self.ok(&Self::record_args(op, on, name, rest))
    }

    fn refuses(&self, op: &str, on: &str, rest: &[&str]) -> String {
        self.fails(&Self::record_args(op, on, "refused", rest))
    }

    fn db(&self) -> duckdb::Connection {
        duckdb::Connection::open(self.dir.join("stats.duckdb")).unwrap()
    }
}

fn live_duckdb() -> PathBuf {
    static READY: OnceLock<PathBuf> = OnceLock::new();
    READY
        .get_or_init(|| {
            let bin = std::env::var_os("ARC_DUCKDB_RECORD_BIN")
                .map(PathBuf::from)
                .or_else(|| {
                    std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
                        .map(|dir| dir.join("duckdb"))
                        .find(|bin| bin.is_file())
                })
                .expect("a DuckDB 2.0.1 command line");
            let out = Command::new(env!("CARGO_BIN_EXE_arc"))
                .env("ARC_DUCKDB_BIN", &bin)
                .args(["extensions", "ensure", "--ext", "stochastic"])
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "ensure stochastic failed:\n{}\n{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            bin
        })
        .clone()
}

fn gehan_seed_sql(ref_doc: &Value) -> String {
    let rows = ref_doc["survival"]["gehan_rows"].as_array().unwrap();
    let values: Vec<String> = rows
        .iter()
        .map(|r| {
            let t = r["time"].as_i64().unwrap();
            let e = r["event"].as_i64().unwrap();
            let g = r["group"].as_str().unwrap();
            let treated = if g == "6-MP" { 1 } else { 0 };
            format!("({t}, {e}, {}, '{g}', {treated})", e == 1)
        })
        .collect();
    format!(
        "CREATE OR REPLACE TABLE gehan AS\n\
         SELECT * FROM (VALUES {}) AS t(time, event, event_bool, arm, treated);\n\
         CREATE OR REPLACE TABLE rossi AS FROM 'rossi.csv';\n\
         CREATE OR REPLACE TABLE large_surv AS\n\
         SELECT\n  \
           -ln(CAST(((i * 7919) % 997 + 1) AS DOUBLE) / 998.0)\n    \
             * exp(-(0.4 * sin(i * 0.13) - 0.3 * cos(i * 0.29) + 0.2 * sin(i * 0.47 + 0.5))) AS t,\n  \
           CASE WHEN (i % 10) < 7 THEN 1 ELSE 0 END AS ev,\n  \
           sin(i * 0.13) AS x1,\n  \
           cos(i * 0.29) AS x2,\n  \
           sin(i * 0.47 + 0.5) AS x3\n\
         FROM range(1, 3001) r(i);\n",
        values.join(", ")
    )
}

#[test]
fn fit_survival_kaplan_meier_matches_lifelines_on_gehan_and_rossi() {
    let ref_doc = reference();
    let p = Protocol::new(&gehan_seed_sql(&ref_doc));

    p.record(
        "fit-survival",
        "gehan",
        "km_all",
        &["time_column=time", "event_column=event"],
    );
    p.record(
        "fit-survival",
        "gehan",
        "km_grouped",
        &[
            "time_column=time",
            "event_column=event_bool",
            "group_column=arm",
        ],
    );
    p.record(
        "fit-survival",
        "rossi",
        "km_rossi",
        &["time_column=week", "event_column=arrest"],
    );
    p.ok(&["run"]);

    let db = p.db();

    // Ungrouped Gehan
    let expected_all = ref_doc["survival"]["gehan_km_all"].as_array().unwrap();
    let mut stmt = db
        .prepare("SELECT time, at_risk, events, survival, std_error, ci_lower, ci_upper FROM km_all ORDER BY time")
        .unwrap();
    let got_all: Vec<(f64, i64, i64, f64, f64, f64, f64)> = stmt
        .query_map([], |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
                r.get(5)?,
                r.get(6)?,
            ))
        })
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(got_all.len(), expected_all.len());
    for (row, exp) in got_all.iter().zip(expected_all) {
        assert_close(row.0, exp["time"].as_f64().unwrap(), 1e-12, "gehan time");
        assert_eq!(row.1, exp["at_risk"].as_i64().unwrap());
        assert_eq!(row.2, exp["events"].as_i64().unwrap());
        assert_close(
            row.3,
            exp["survival"].as_f64().unwrap(),
            1e-10,
            "gehan survival",
        );
        assert_close(
            row.4,
            exp["std_error"].as_f64().unwrap(),
            1e-10,
            "gehan std_error",
        );
        assert_close(
            row.5,
            exp["ci_lower"].as_f64().unwrap(),
            1e-8,
            "gehan ci_lower",
        );
        assert_close(
            row.6,
            exp["ci_upper"].as_f64().unwrap(),
            1e-8,
            "gehan ci_upper",
        );
    }

    // Grouped Gehan (using boolean event column)
    for grp in ["6-MP", "Control"] {
        let expected = ref_doc["survival"]["gehan_km_by_group"][grp]
            .as_array()
            .unwrap();
        let mut stmt = db
            .prepare(
                "SELECT time, at_risk, events, survival, std_error, ci_lower, ci_upper \
                 FROM km_grouped WHERE arm = ? ORDER BY time",
            )
            .unwrap();
        let got: Vec<(f64, i64, i64, f64, f64, f64, f64)> = stmt
            .query_map([grp], |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                    r.get(6)?,
                ))
            })
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert_eq!(got.len(), expected.len(), "group {grp}");
        for (row, exp) in got.iter().zip(expected) {
            assert_close(row.0, exp["time"].as_f64().unwrap(), 1e-12, grp);
            assert_eq!(row.1, exp["at_risk"].as_i64().unwrap());
            assert_eq!(row.2, exp["events"].as_i64().unwrap());
            assert_close(row.3, exp["survival"].as_f64().unwrap(), 1e-10, grp);
            assert_close(row.4, exp["std_error"].as_f64().unwrap(), 1e-10, grp);
            assert_close(row.5, exp["ci_lower"].as_f64().unwrap(), 1e-8, grp);
            assert_close(row.6, exp["ci_upper"].as_f64().unwrap(), 1e-8, grp);
        }
    }

    // Rossi (432 rows, many tied times)
    let expected_rossi = ref_doc["survival"]["rossi_km"].as_array().unwrap();
    let mut stmt = db
        .prepare("SELECT time, at_risk, events, survival, std_error, ci_lower, ci_upper FROM km_rossi ORDER BY time")
        .unwrap();
    let got_rossi: Vec<(f64, i64, i64, f64, f64, f64, f64)> = stmt
        .query_map([], |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
                r.get(5)?,
                r.get(6)?,
            ))
        })
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(got_rossi.len(), expected_rossi.len());
    for (row, exp) in got_rossi.iter().zip(expected_rossi) {
        assert_close(row.0, exp["time"].as_f64().unwrap(), 1e-12, "rossi time");
        assert_eq!(row.1, exp["at_risk"].as_i64().unwrap());
        assert_eq!(row.2, exp["events"].as_i64().unwrap());
        assert_close(
            row.3,
            exp["survival"].as_f64().unwrap(),
            1e-10,
            "rossi survival",
        );
        assert_close(
            row.4,
            exp["std_error"].as_f64().unwrap(),
            1e-10,
            "rossi std_error",
        );
        assert_close(
            row.5,
            exp["ci_lower"].as_f64().unwrap(),
            1e-8,
            "rossi ci_lower",
        );
        assert_close(
            row.6,
            exp["ci_upper"].as_f64().unwrap(),
            1e-8,
            "rossi ci_upper",
        );
    }
}

#[test]
fn fit_survival_cox_matches_lifelines_on_rossi_and_gehan() {
    let ref_doc = reference();
    let p = Protocol::new(&gehan_seed_sql(&ref_doc));

    p.record(
        "fit-survival",
        "rossi",
        "cox_rossi",
        &[
            "time_column=week",
            "event_column=arrest",
            "method=cox",
            "features=fin,age,race,wexp,mar,paro,prio",
        ],
    );
    p.record(
        "fit-survival",
        "rossi",
        "cox_rossi_90",
        &[
            "time_column=week",
            "event_column=arrest",
            "method=cox",
            "features=fin,age,race,wexp,mar,paro,prio",
            "confidence=0.9",
        ],
    );
    p.record(
        "fit-survival",
        "rossi",
        "cox_rossi_breslow",
        &[
            "time_column=week",
            "event_column=arrest",
            "method=cox",
            "features=fin,age,race,wexp,mar,paro,prio",
            "ties=breslow",
        ],
    );
    p.record(
        "fit-survival",
        "gehan",
        "cox_gehan",
        &[
            "time_column=time",
            "event_column=event",
            "method=cox",
            "features=treated",
        ],
    );
    p.record(
        "fit-survival",
        "large_surv",
        "cox_large",
        &[
            "time_column=t",
            "event_column=ev",
            "method=cox",
            "features=x1,x2,x3",
        ],
    );
    p.ok(&["run"]);

    let db = p.db();

    struct CoxRow {
        feature: String,
        coef: f64,
        hr: f64,
        se: f64,
        z: f64,
        p: f64,
        ci_lower: f64,
        ci_upper: f64,
        hr_lo: f64,
        hr_hi: f64,
    }

    let check_cox = |table: &str, expected: &[Value]| {
        let mut stmt = db
            .prepare(&format!(
                "SELECT feature, coefficient, hazard_ratio, std_error, z_score, p_value, \
                 ci_lower, ci_upper, hazard_ratio_lower, hazard_ratio_upper FROM {table}"
            ))
            .unwrap();
        let rows: Vec<CoxRow> = stmt
            .query_map([], |r| {
                Ok(CoxRow {
                    feature: r.get(0)?,
                    coef: r.get(1)?,
                    hr: r.get(2)?,
                    se: r.get(3)?,
                    z: r.get(4)?,
                    p: r.get(5)?,
                    ci_lower: r.get(6)?,
                    ci_upper: r.get(7)?,
                    hr_lo: r.get(8)?,
                    hr_hi: r.get(9)?,
                })
            })
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert_eq!(rows.len(), expected.len(), "{table}");
        for (got, exp) in rows.iter().zip(expected) {
            let f = exp["feature"].as_str().unwrap();
            assert_eq!(got.feature, f, "{table} feature order");
            // lifelines stops Newton-Raphson at a 1e-7 delta threshold (leaving ~3e-7
            // residual on Gehan where arc converges to the exact Efron MLE within 1e-9).
            assert_close(
                got.coef,
                exp["coefficient"].as_f64().unwrap(),
                1e-6,
                &format!("{table}.{f}.coef"),
            );
            assert_close(
                got.hr,
                exp["hazard_ratio"].as_f64().unwrap(),
                1e-6,
                &format!("{table}.{f}.hr"),
            );
            assert_close(
                got.se,
                exp["std_error"].as_f64().unwrap(),
                1e-6,
                &format!("{table}.{f}.se"),
            );
            assert_close(
                got.z,
                exp["z_score"].as_f64().unwrap(),
                1e-5,
                &format!("{table}.{f}.z"),
            );
            assert_rel_close(
                got.p,
                exp["p_value"].as_f64().unwrap(),
                1e-5,
                1e-9,
                &format!("{table}.{f}.p"),
            );
            assert_close(
                got.ci_lower,
                exp["ci_lower"].as_f64().unwrap(),
                1e-6,
                &format!("{table}.{f}.ci_lower"),
            );
            assert_close(
                got.ci_upper,
                exp["ci_upper"].as_f64().unwrap(),
                1e-6,
                &format!("{table}.{f}.ci_upper"),
            );
            assert_close(
                got.hr_lo,
                exp["hazard_ratio_lower"].as_f64().unwrap(),
                1e-6,
                &format!("{table}.{f}.hr_lo"),
            );
            assert_close(
                got.hr_hi,
                exp["hazard_ratio_upper"].as_f64().unwrap(),
                1e-6,
                &format!("{table}.{f}.hr_hi"),
            );
        }
    };

    check_cox(
        "cox_rossi",
        ref_doc["survival"]["rossi_cox_efron"].as_array().unwrap(),
    );
    check_cox(
        "cox_rossi_90",
        ref_doc["survival"]["rossi_cox_90"].as_array().unwrap(),
    );
    check_cox(
        "cox_rossi_breslow",
        ref_doc["survival"]["rossi_cox_breslow"].as_array().unwrap(),
    );
    check_cox(
        "cox_gehan",
        ref_doc["survival"]["gehan_cox_efron"].as_array().unwrap(),
    );
    check_cox(
        "cox_large",
        ref_doc["survival"]["large_cox_efron"].as_array().unwrap(),
    );

    // Confirm Breslow and Efron actually produce distinct estimates on Rossi's tied times.
    let max_tie_diff: f64 = db
        .query_row(
            "SELECT max(abs(e.coefficient - b.coefficient)) \
             FROM cox_rossi e JOIN cox_rossi_breslow b USING (feature)",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(
        max_tie_diff > 1e-4,
        "expected Breslow and Efron coefficients to differ on Rossi, got max diff {max_tie_diff}"
    );
}

#[test]
fn fit_survival_refuses_bad_arguments_and_degenerate_inputs() {
    let p = Protocol::new(
        "CREATE OR REPLACE TABLE bad AS\n\
         SELECT * FROM (VALUES (1.0, 1, 2.0, 4.0, 5.0), (2.0, 0, 3.0, 6.0, 5.0), (3.0, 1, 4.0, 8.0, 5.0), (4.0, 1, 5.0, 10.0, 5.0)) AS t(t, ev, x1, x2, c);\n\
         CREATE OR REPLACE TABLE neg_time AS SELECT -1.0 AS t, 1 AS ev;\n\
         CREATE OR REPLACE TABLE bad_ev AS SELECT 1.0 AS t, 2 AS ev;\n\
         CREATE OR REPLACE TABLE no_events AS SELECT 1.0 AS t, 0 AS ev UNION ALL SELECT 2.0, 0;\n",
    );

    // Record-time refusals
    let msg = p.refuses("fit-survival", "bad", &["time_column=t", "event_column=t"]);
    assert!(
        msg.contains("time_column") && msg.contains("event_column"),
        "{msg}"
    );

    let msg = p.refuses(
        "fit-survival",
        "bad",
        &["time_column=t", "event_column=ev", "features=x1"],
    );
    assert!(msg.contains("features"), "{msg}");

    let msg = p.refuses(
        "fit-survival",
        "bad",
        &["time_column=t", "event_column=ev", "method=cox"],
    );
    assert!(msg.contains("features"), "{msg}");

    let msg = p.refuses(
        "fit-survival",
        "bad",
        &[
            "time_column=t",
            "event_column=ev",
            "method=cox",
            "features=x1",
            "group_column=c",
        ],
    );
    assert!(msg.contains("group_column"), "{msg}");

    let msg = p.refuses(
        "fit-survival",
        "bad",
        &["time_column=t", "event_column=ev", "group_column=survival"],
    );
    assert!(msg.contains("survival"), "{msg}");

    // Runtime refusals: constant feature
    let p_const = Protocol::new(
        "CREATE OR REPLACE TABLE d AS\n\
         SELECT * FROM (VALUES (1.0, 1, 5.0), (2.0, 0, 5.0), (3.0, 1, 5.0)) AS t(t, ev, c);\n",
    );
    p_const.record(
        "fit-survival",
        "d",
        "cox_const",
        &[
            "time_column=t",
            "event_column=ev",
            "method=cox",
            "features=c",
        ],
    );
    let err = p_const.fails(&["run"]);
    assert!(err.contains("constant"), "{err}");

    // Runtime refusal: collinear features (singular information matrix)
    let p_col = Protocol::new(
        "CREATE OR REPLACE TABLE d AS\n\
         SELECT * FROM (VALUES (1.0, 1, 1.0, 2.0), (2.0, 1, 2.0, 4.0), (3.0, 0, 3.0, 6.0), (4.0, 1, 4.0, 8.0), (5.0, 1, 5.0, 10.0)) AS t(t, ev, x1, x2);\n",
    );
    p_col.record(
        "fit-survival",
        "d",
        "cox_col",
        &[
            "time_column=t",
            "event_column=ev",
            "method=cox",
            "features=x1,x2",
        ],
    );
    let err = p_col.fails(&["run"]);
    assert!(err.contains("singular"), "{err}");

    // Runtime refusal: negative time
    let p_neg = Protocol::new("CREATE OR REPLACE TABLE d AS SELECT -1.0 AS t, 1 AS ev;\n");
    p_neg.record(
        "fit-survival",
        "d",
        "km_neg",
        &["time_column=t", "event_column=ev"],
    );
    let err = p_neg.fails(&["run"]);
    assert!(err.contains("non-negative"), "{err}");

    // Runtime refusal: invalid event value
    let p_ev = Protocol::new("CREATE OR REPLACE TABLE d AS SELECT 1.0 AS t, 2 AS ev;\n");
    p_ev.record(
        "fit-survival",
        "d",
        "km_ev",
        &["time_column=t", "event_column=ev"],
    );
    let err = p_ev.fails(&["run"]);
    assert!(err.contains("event values"), "{err}");

    // Runtime refusal: zero events
    let p_zero = Protocol::new(
        "CREATE OR REPLACE TABLE d AS SELECT 1.0 AS t, 0 AS ev UNION ALL SELECT 2.0, 0;\n",
    );
    p_zero.record(
        "fit-survival",
        "d",
        "km_zero",
        &["time_column=t", "event_column=ev"],
    );
    let err = p_zero.fails(&["run"]);
    assert!(err.contains("at least one event"), "{err}");

    // Runtime refusal: grouped Kaplan-Meier where one group has zero events
    let p_grp_zero = Protocol::new(
        "CREATE OR REPLACE TABLE d AS\n\
         SELECT * FROM (VALUES ('arm_a', 1.0, 1), ('arm_a', 2.0, 0), ('arm_b', 3.0, 0)) AS t(arm, t, ev);\n",
    );
    p_grp_zero.record(
        "fit-survival",
        "d",
        "km_grp_zero",
        &["time_column=t", "event_column=ev", "group_column=arm"],
    );
    let err = p_grp_zero.fails(&["run"]);
    assert!(err.contains("arm_b") && err.contains("no events"), "{err}");
}

fn density_seed_sql(ref_doc: &Value) -> String {
    let s1: Vec<String> = ref_doc["density"]["sample_1d"]
        .as_array()
        .unwrap()
        .iter()
        .enumerate()
        .map(|(i, v)| format!("({}, {})", i + 1, v.as_f64().unwrap()))
        .collect();
    let q1: Vec<String> = ref_doc["density"]["queries_1d"]
        .as_array()
        .unwrap()
        .iter()
        .enumerate()
        .map(|(i, v)| format!("({}, {})", i + 1, v.as_f64().unwrap()))
        .collect();
    let s2: Vec<String> = ref_doc["density"]["sample_2d"]
        .as_array()
        .unwrap()
        .iter()
        .enumerate()
        .map(|(i, r)| {
            let a = r.as_array().unwrap();
            format!(
                "({}, {}, {})",
                i + 1,
                a[0].as_f64().unwrap(),
                a[1].as_f64().unwrap()
            )
        })
        .collect();
    let q2: Vec<String> = ref_doc["density"]["queries_2d"]
        .as_array()
        .unwrap()
        .iter()
        .enumerate()
        .map(|(i, r)| {
            let a = r.as_array().unwrap();
            format!(
                "({}, {}, {})",
                i + 1,
                a[0].as_f64().unwrap(),
                a[1].as_f64().unwrap()
            )
        })
        .collect();
    format!(
        "CREATE OR REPLACE TABLE s1d AS SELECT * FROM (VALUES {}, (999, NULL)) AS t(id, x);\n\
         CREATE OR REPLACE TABLE q1d AS SELECT * FROM (VALUES {}, (999, NULL)) AS t(qid, x);\n\
         CREATE OR REPLACE TABLE s2d AS SELECT * FROM (VALUES {}) AS t(id, x1, x2);\n\
         CREATE OR REPLACE TABLE q2d AS SELECT * FROM (VALUES {}, (999, NULL, 1.0)) AS t(qid, qx1, qx2);\n",
        s1.join(", "),
        q1.join(", "),
        s2.join(", "),
        q2.join(", "),
    )
}

#[test]
fn estimate_density_kde_and_tree_match_reference_libraries() {
    let ref_doc = reference();
    let p = Protocol::new(&density_seed_sql(&ref_doc));

    // 1D Gaussian KDE: Scott, Silverman, explicit bandwidth, grid_points, and on-table
    p.record(
        "estimate-density",
        "s1d",
        "kde_1d_scott",
        &["read:queries=q1d", "columns=x"],
    );
    p.record(
        "estimate-density",
        "s1d",
        "kde_1d_silverman",
        &["read:queries=q1d", "columns=x", "bandwidth_rule=silverman"],
    );
    p.record(
        "estimate-density",
        "s1d",
        "kde_1d_bw",
        &["read:queries=q1d", "columns=x", "bandwidth=0.75"],
    );
    p.record(
        "estimate-density",
        "s1d",
        "kde_1d_grid",
        &["columns=x", "grid_points=9", "density_column=f_hat"],
    );
    p.record(
        "estimate-density",
        "s1d",
        "kde_1d_self",
        &["columns=x", "density_column=self_dens"],
    );
    // 2D Gaussian KDE with explicit bandwidth and renamed query_columns
    p.record(
        "estimate-density",
        "s2d",
        "kde_2d",
        &[
            "read:queries=q2d",
            "columns=x1,x2",
            "query_columns=qx1,qx2",
            "bandwidth=0.6",
        ],
    );
    // 1D and 2D Density Estimation Trees
    p.record(
        "estimate-density",
        "s1d",
        "det_1d",
        &[
            "read:queries=q1d",
            "columns=x",
            "method=density_tree",
            "max_depth=4",
            "min_leaf_size=5",
        ],
    );
    p.record(
        "estimate-density",
        "s2d",
        "det_2d",
        &[
            "read:queries=q2d",
            "columns=x1,x2",
            "query_columns=qx1,qx2",
            "method=density_tree",
            "max_depth=4",
            "min_leaf_size=5",
        ],
    );
    p.record(
        "estimate-density",
        "s1d",
        "det_1d_depth0",
        &[
            "read:queries=q1d",
            "columns=x",
            "method=density_tree",
            "max_depth=0",
        ],
    );
    p.ok(&["run"]);

    let db = p.db();

    let check_query_dens = |table: &str, ref_key: &str, tol: f64| {
        let expected: Vec<f64> = ref_doc["density"][ref_key]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_f64().unwrap())
            .collect();
        let mut stmt = db
            .prepare(&format!("SELECT qid, density FROM {table} ORDER BY qid"))
            .unwrap();
        let rows: Vec<(i64, Option<f64>)> = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert_eq!(
            rows.len(),
            expected.len() + 1,
            "{table} includes NULL query row"
        );
        for (i, want) in expected.iter().enumerate() {
            let got = rows[i].1.expect("finite query row has density");
            assert_close(got, *want, tol, &format!("{table}[{i}]"));
        }
        assert_eq!(rows.last().unwrap().0, 999);
        assert!(
            rows.last().unwrap().1.is_none(),
            "{table} NULL query gets NULL density"
        );
    };

    check_query_dens("kde_1d_scott", "kde_1d_scott_queries", 1e-11);
    check_query_dens("kde_1d_silverman", "kde_1d_silverman_queries", 1e-11);
    check_query_dens("kde_1d_bw", "kde_1d_bw075_queries", 1e-11);
    check_query_dens("kde_2d", "kde_2d_bw06_queries", 1e-11);
    check_query_dens("det_1d", "det_1d_queries", 1e-12);
    check_query_dens("det_2d", "det_2d_queries", 1e-12);

    // 1D grid matches scipy.stats.gaussian_kde on the 9 evenly spaced points
    let exp_grid_x = ref_doc["density"]["grid_1d_9"].as_array().unwrap();
    let exp_grid_f = ref_doc["density"]["kde_1d_scott_grid9"].as_array().unwrap();
    let mut stmt = db
        .prepare("SELECT x, f_hat FROM kde_1d_grid ORDER BY x")
        .unwrap();
    let grid_rows: Vec<(f64, f64)> = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(grid_rows.len(), 9);
    for (got, (want_x, want_f)) in grid_rows
        .iter()
        .zip(exp_grid_x.iter().zip(exp_grid_f.iter()))
    {
        assert_close(got.0, want_x.as_f64().unwrap(), 1e-11, "grid x");
        assert_close(got.1, want_f.as_f64().unwrap(), 1e-11, "grid f_hat");
    }

    // Self-evaluation preserves original rows and gives NULL for NULL row
    let null_self: Option<f64> = db
        .query_row(
            "SELECT self_dens FROM kde_1d_self WHERE id = 999",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(null_self.is_none());
    let first_self: f64 = db
        .query_row("SELECT self_dens FROM kde_1d_self WHERE id = 1", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert!(first_self > 0.0);

    // Depth-0 density tree gives uniform 1 / (max - min) inside range and 0.0 outside
    let (lo, hi): (f64, f64) = db
        .query_row("SELECT min(x), max(x) FROM s1d", [], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .unwrap();
    let uniform = 1.0 / (hi - lo);
    let inside: f64 = db
        .query_row("SELECT density FROM det_1d_depth0 WHERE qid = 2", [], |r| {
            r.get(0)
        })
        .unwrap();
    let outside: f64 = db
        .query_row("SELECT density FROM det_1d_depth0 WHERE qid = 6", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_close(inside, uniform, 1e-12, "depth0 inside");
    assert_close(outside, 0.0, 1e-12, "depth0 outside");

    // Density tree with grid_points on [-0.1, 0.3] where naive lo + (hi - lo) * 8 / 8
    // rounds past 0.3: endpoints must land exactly at -0.1 and 0.3 with positive density.
    let p_edge = Protocol::new(
        "CREATE OR REPLACE TABLE edge_s AS\n\
         SELECT CASE WHEN i = 0 THEN -0.1 WHEN i = 19 THEN 0.3 ELSE -0.1 + 0.4 * CAST(i AS DOUBLE) / 19.0 END AS x FROM range(20) r(i);\n",
    );
    p_edge.record(
        "estimate-density",
        "edge_s",
        "det_grid_edge",
        &[
            "columns=x",
            "method=density_tree",
            "max_depth=2",
            "min_leaf_size=4",
            "grid_points=9",
        ],
    );
    p_edge.ok(&["run"]);
    let edge_db = p_edge.db();
    let mut edge_stmt = edge_db
        .prepare("SELECT x, density FROM det_grid_edge ORDER BY x")
        .unwrap();
    let edge_rows: Vec<(f64, f64)> = edge_stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(edge_rows.len(), 9);
    assert_eq!(edge_rows[0].0, -0.1, "first grid point equals sample min");
    assert_eq!(edge_rows[8].0, 0.3, "last grid point equals sample max");
    for (idx, &(gx, dens)) in edge_rows.iter().enumerate() {
        assert!(
            dens > 0.0,
            "grid point {idx} ({gx}) inside [-0.1, 0.3] must have positive density, got {dens}"
        );
    }
}

#[test]
fn estimate_density_refuses_bad_arguments_and_constant_samples() {
    let p = Protocol::new(
        "CREATE OR REPLACE TABLE s AS SELECT 1.0 AS x, 2.0 AS y UNION ALL SELECT 1.0, 2.0;\n\
         CREATE OR REPLACE TABLE q AS SELECT 1.0 AS x, 2.0 AS y;\n",
    );

    let msg = p.refuses(
        "estimate-density",
        "s",
        &["columns=x", "bandwidth=0.5", "bandwidth_rule=scott"],
    );
    assert!(msg.contains("bandwidth"), "{msg}");

    let msg = p.refuses("estimate-density", "s", &["columns=x", "max_depth=3"]);
    assert!(msg.contains("max_depth"), "{msg}");

    let msg = p.refuses(
        "estimate-density",
        "s",
        &["columns=x", "method=density_tree", "bandwidth=0.5"],
    );
    assert!(msg.contains("bandwidth"), "{msg}");

    let msg = p.refuses(
        "estimate-density",
        "s",
        &["read:queries=q", "columns=x", "grid_points=10"],
    );
    assert!(msg.contains("grid_points"), "{msg}");

    let msg = p.refuses("estimate-density", "s", &["columns=x,y", "grid_points=10"]);
    assert!(msg.contains("single column"), "{msg}");

    let msg = p.refuses("estimate-density", "s", &["columns=x", "query_columns=x"]);
    assert!(msg.contains("queries"), "{msg}");

    let msg = p.refuses(
        "estimate-density",
        "s",
        &["read:queries=q", "columns=x,y", "query_columns=x"],
    );
    assert!(msg.contains("length"), "{msg}");

    // Constant column refused at runtime for density_tree and automatic KDE
    p.record("estimate-density", "s", "kde_const", &["columns=x"]);
    let err = p.fails(&["run"]);
    assert!(err.contains("positive variance"), "{err}");

    let p_tree =
        Protocol::new("CREATE OR REPLACE TABLE s AS SELECT 1.0 AS x UNION ALL SELECT 1.0;\n");
    p_tree.record(
        "estimate-density",
        "s",
        "det_const",
        &["columns=x", "method=density_tree"],
    );
    let err = p_tree.fails(&["run"]);
    assert!(err.contains("positive range"), "{err}");
}

#[test]
fn evaluate_distribution_validates_arguments_and_records_query_farm_load() {
    let p = Protocol::new("CREATE OR REPLACE TABLE pts AS SELECT 0.5 AS x;\n");

    let msg = p.refuses(
        "evaluate-distribution",
        "pts",
        &[
            "distribution=normal",
            "function=density",
            r#"parameters={"mean":0,"stddev":1}"#,
        ],
    );
    assert!(msg.contains("column"), "{msg}");

    let msg = p.refuses(
        "evaluate-distribution",
        "pts",
        &[
            "distribution=normal",
            "function=sample",
            r#"parameters={"mean":0,"stddev":1}"#,
            "column=x",
        ],
    );
    assert!(msg.contains("column"), "{msg}");

    let msg = p.refuses(
        "evaluate-distribution",
        "pts",
        &[
            "distribution=normal",
            "function=density",
            r#"parameters={"mean":0,"stddev":1}"#,
            "column=x",
            "seed=0.5",
        ],
    );
    assert!(msg.contains("seed"), "{msg}");

    let msg = p.refuses(
        "evaluate-distribution",
        "pts",
        &[
            "distribution=normal",
            "function=density",
            r#"parameters={"mean":0,"stddev":0}"#,
            "column=x",
        ],
    );
    assert!(msg.contains("stddev"), "{msg}");

    let msg = p.refuses(
        "evaluate-distribution",
        "pts",
        &[
            "distribution=uniform_real",
            "function=density",
            r#"parameters={"min":5,"max":2}"#,
            "column=x",
        ],
    );
    assert!(msg.contains("min"), "{msg}");

    let msg = p.refuses(
        "evaluate-distribution",
        "pts",
        &[
            "distribution=triangular",
            "function=density",
            r#"parameters={"lower":0,"mode":5,"upper":2}"#,
            "column=x",
        ],
    );
    assert!(msg.contains("mode"), "{msg}");

    let msg = p.refuses(
        "evaluate-distribution",
        "pts",
        &[
            "distribution=hypergeometric",
            "function=density",
            r#"parameters={"successes":3,"draws":10,"population":5}"#,
            "column=x",
        ],
    );
    assert!(msg.contains("draws"), "{msg}");

    let msg = p.refuses(
        "evaluate-distribution",
        "pts",
        &[
            "distribution=binomial",
            "function=density",
            r#"parameters={"trials":0,"prob":0.5}"#,
            "column=x",
        ],
    );
    assert!(msg.contains("trials"), "{msg}");

    let msg = p.refuses(
        "evaluate-distribution",
        "pts",
        &[
            "distribution=lognormal",
            "function=density",
            r#"parameters={"mean":0.5,"stddev":0.8}"#,
            "column=x",
        ],
    );
    assert!(msg.contains("log_mean") && msg.contains("log_sd"), "{msg}");

    let described = p.ok(&["operation", "describe", "evaluate-distribution"]);
    let desc_json: Value = serde_json::from_slice(&described.stdout).unwrap();
    let params_desc = desc_json["parameters"]["properties"]["parameters"]["description"]
        .as_str()
        .unwrap();
    assert!(params_desc.contains("`lognormal` (`log_mean`, `log_sd`)"));
    assert!(params_desc.contains("natural logarithm"));
    assert!(params_desc.contains("count failures from 0"));
    assert!(params_desc.contains("`skew_normal` (`location`, `scale`, `shape`)"));

    // Valid record emits LOAD stochastic FROM query_farm; and declares extensions: [stochastic]
    p.record(
        "evaluate-distribution",
        "pts",
        "norm_pdf",
        &[
            "distribution=normal",
            "function=density",
            r#"parameters={"mean":0,"stddev":1}"#,
            "column=x",
            "into=pdf",
        ],
    );
    let yaml = std::fs::read_to_string(p.dir.join("arcform.yaml")).unwrap();
    assert!(yaml.contains("stochastic"), "{yaml}");
    let sql = std::fs::read_to_string(p.dir.join("models/02_norm_pdf.sql")).unwrap();
    assert!(
        sql.contains("\nLOAD stochastic FROM query_farm;\n"),
        "{sql}"
    );
}

#[test]
#[ignore = "installs the stochastic extension from Query.Farm on a DuckDB 2.0.1 CLI"]
fn evaluate_distribution_matches_scipy_and_repeats_seeded_samples() {
    let ref_doc = reference();
    let dists = ref_doc["distributions"].as_object().unwrap();

    let mut seed_stmts = Vec::new();
    for (name, spec) in dists {
        let xs: Vec<String> = spec["x"]
            .as_array()
            .unwrap()
            .iter()
            .enumerate()
            .map(|(i, v)| format!("({}, {})", i + 1, v))
            .collect();
        seed_stmts.push(format!(
            "CREATE OR REPLACE TABLE x_{name} AS SELECT * FROM (VALUES {}, (99, NULL)) AS t(id, x);",
            xs.join(", ")
        ));
        if let Some(ps) = spec.get("p").and_then(Value::as_array) {
            let p_vals: Vec<String> = ps
                .iter()
                .enumerate()
                .map(|(i, v)| format!("({}, {})", i + 1, v))
                .collect();
            seed_stmts.push(format!(
                "CREATE OR REPLACE TABLE p_{name} AS SELECT * FROM (VALUES {}, (99, NULL)) AS t(id, p);",
                p_vals.join(", ")
            ));
        }
    }
    seed_stmts
        .push("CREATE OR REPLACE TABLE draw_rows AS SELECT i FROM range(150000) r(i);".to_string());
    seed_stmts
        .push("CREATE OR REPLACE TABLE draw_small AS SELECT i FROM range(200) r(i);".to_string());

    let p = Protocol::new(&seed_stmts.join("\n")).live();

    for (name, spec) in dists {
        let params_arg = format!(
            "parameters={}",
            serde_json::to_string(&spec["params"]).unwrap()
        );
        let dist_arg = format!("distribution={name}");
        p.record(
            "evaluate-distribution",
            &format!("x_{name}"),
            &format!("{name}_pdf"),
            &[
                &dist_arg,
                "function=density",
                &params_arg,
                "column=x",
                "into=val",
            ],
        );
        p.record(
            "evaluate-distribution",
            &format!("x_{name}"),
            &format!("{name}_cdf"),
            &[
                &dist_arg,
                "function=cdf",
                &params_arg,
                "column=x",
                "into=val",
            ],
        );
        p.record(
            "evaluate-distribution",
            &format!("p_{name}"),
            &format!("{name}_q"),
            &[
                &dist_arg,
                "function=quantile",
                &params_arg,
                "column=p",
                "into=val",
            ],
        );
    }
    p.record(
        "evaluate-distribution",
        "draw_rows",
        "sample_a",
        &[
            "distribution=normal",
            "function=sample",
            r#"parameters={"mean":10,"stddev":2}"#,
            "into=draw",
            "seed=42",
        ],
    );
    p.record(
        "evaluate-distribution",
        "draw_rows",
        "sample_b",
        &[
            "distribution=normal",
            "function=sample",
            r#"parameters={"mean":10,"stddev":2}"#,
            "into=draw",
            "seed=42",
        ],
    );
    p.record(
        "evaluate-distribution",
        "draw_rows",
        "sample_other_col",
        &[
            "distribution=normal",
            "function=sample",
            r#"parameters={"mean":10,"stddev":2}"#,
            "into=draw_other",
            "seed=42",
        ],
    );
    p.record(
        "evaluate-distribution",
        "draw_small",
        "sample_bern",
        &[
            "distribution=bernoulli",
            "function=sample",
            r#"parameters={"prob":0.35}"#,
            "into=draw",
            "seed=7",
        ],
    );
    p.record(
        "evaluate-distribution",
        "draw_small",
        "sample_pois",
        &[
            "distribution=poisson",
            "function=sample",
            r#"parameters={"rate":4}"#,
            "into=draw",
            "seed=7",
        ],
    );
    // Unseeded sample path (calls dist_<name>_sample directly)
    p.record(
        "evaluate-distribution",
        "draw_rows",
        "sample_unseeded_norm",
        &[
            "distribution=normal",
            "function=sample",
            r#"parameters={"mean":10,"stddev":2}"#,
            "into=draw",
        ],
    );
    p.record(
        "evaluate-distribution",
        "draw_small",
        "sample_unseeded_bern",
        &[
            "distribution=bernoulli",
            "function=sample",
            r#"parameters={"prob":0.35}"#,
            "into=draw",
        ],
    );
    p.record(
        "evaluate-distribution",
        "draw_small",
        "sample_unseeded_pois",
        &[
            "distribution=poisson",
            "function=sample",
            r#"parameters={"rate":4}"#,
            "into=draw",
        ],
    );
    p.ok(&["run"]);

    let db = p.db();

    for (name, spec) in dists {
        for (fn_key, suffix) in [("density", "pdf"), ("cdf", "cdf"), ("quantile", "q")] {
            let expected = spec[fn_key].as_array().unwrap();
            let tbl = format!("{name}_{suffix}");
            let mut stmt = db
                .prepare(&format!(
                    "SELECT id, CAST(val AS DOUBLE) FROM {tbl} ORDER BY id"
                ))
                .unwrap();
            let rows: Vec<(i64, Option<f64>)> = stmt
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
                .unwrap()
                .map(Result::unwrap)
                .collect();
            assert_eq!(rows.len(), expected.len() + 1, "{tbl}");
            for (i, want) in expected.iter().enumerate() {
                let got = rows[i].1.expect("non-null evaluated value");
                assert_rel_close(
                    got,
                    want.as_f64().unwrap(),
                    1e-7,
                    1e-10,
                    &format!("{tbl}[{i}]"),
                );
            }
            assert_eq!(rows.last().unwrap().0, 99);
            assert!(
                rows.last().unwrap().1.is_none(),
                "{tbl} NULL input gives NULL"
            );
        }
    }

    // Seeded samples repeat identically across >1 DuckDB row group (150,000 rows)
    // and sit around the distribution mean.
    let diff_count: i64 = db
        .query_row(
            "SELECT count(*) FROM sample_a a JOIN sample_b b USING (i) WHERE a.draw <> b.draw",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(diff_count, 0, "seeded samples must repeat identically");
    let cross_corr: f64 = db
        .query_row(
            "SELECT corr(a.draw, c.draw_other) FROM sample_a a JOIN sample_other_col c USING (i)",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(
        cross_corr.abs() < 0.02,
        "different `into` columns with the same seed must be independent, got corr = {cross_corr}"
    );
    let mean_draw: f64 = db
        .query_row("SELECT avg(draw) FROM sample_a", [], |r| r.get(0))
        .unwrap();
    assert!(
        (mean_draw - 10.0).abs() < 0.05,
        "sample mean {mean_draw} near 10"
    );
    let bern_type: String = db
        .query_row("SELECT typeof(draw) FROM sample_bern LIMIT 1", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(bern_type, "BOOLEAN");
    let pois_type: String = db
        .query_row("SELECT typeof(draw) FROM sample_pois LIMIT 1", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(pois_type, "BIGINT");

    // Unseeded samples vary across rows, match the distribution mean, and match seeded types.
    let (unseeded_distinct, unseeded_mean): (i64, f64) = db
        .query_row(
            "SELECT count(DISTINCT draw), avg(draw) FROM sample_unseeded_norm",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert!(
        unseeded_distinct > 1000,
        "unseeded normal draws should vary, got {unseeded_distinct} distinct values"
    );
    assert!(
        (unseeded_mean - 10.0).abs() < 0.1,
        "unseeded normal sample mean {unseeded_mean} near 10"
    );
    let unseeded_bern_type: String = db
        .query_row(
            "SELECT typeof(draw) FROM sample_unseeded_bern LIMIT 1",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(unseeded_bern_type, bern_type);
    let unseeded_pois_type: String = db
        .query_row(
            "SELECT typeof(draw) FROM sample_unseeded_pois LIMIT 1",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(unseeded_pois_type, pois_type);
}

#[test]
#[ignore = "installs the stochastic extension from Query.Farm on a DuckDB 2.0.1 CLI"]
fn evaluate_distribution_extended_matches_scipy_and_roundtrips() {
    let ref_doc = reference();
    let dists = ref_doc["distributions_extended"].as_object().unwrap();

    let mut seed_stmts = Vec::new();
    for (name, spec) in dists {
        let xs: Vec<String> = spec["x"]
            .as_array()
            .unwrap()
            .iter()
            .enumerate()
            .map(|(i, v)| format!("({}, {})", i + 1, v))
            .collect();
        seed_stmts.push(format!(
            "CREATE OR REPLACE TABLE x_{name} AS SELECT * FROM (VALUES {}) AS t(id, x);",
            xs.join(", ")
        ));
        let ps: Vec<String> = spec["p"]
            .as_array()
            .unwrap()
            .iter()
            .enumerate()
            .map(|(i, v)| format!("({}, {})", i + 1, v))
            .collect();
        seed_stmts.push(format!(
            "CREATE OR REPLACE TABLE p_{name} AS SELECT * FROM (VALUES {}) AS t(id, p);",
            ps.join(", ")
        ));
    }
    // non_central_beta has no SciPy counterpart: check density > 0 and cdf(quantile(p)) == p
    seed_stmts.push(
        "CREATE OR REPLACE TABLE p_ncb AS SELECT * FROM (VALUES (1, 0.2), (2, 0.5), (3, 0.8)) AS t(id, p);"
            .to_string(),
    );

    let p = Protocol::new(&seed_stmts.join("\n")).live();

    for (name, spec) in dists {
        let params_arg = format!(
            "parameters={}",
            serde_json::to_string(&spec["params"]).unwrap()
        );
        let dist_arg = format!("distribution={name}");
        p.record(
            "evaluate-distribution",
            &format!("x_{name}"),
            &format!("{name}_pdf"),
            &[
                &dist_arg,
                "function=density",
                &params_arg,
                "column=x",
                "into=val",
            ],
        );
        p.record(
            "evaluate-distribution",
            &format!("x_{name}"),
            &format!("{name}_cdf"),
            &[
                &dist_arg,
                "function=cdf",
                &params_arg,
                "column=x",
                "into=val",
            ],
        );
        p.record(
            "evaluate-distribution",
            &format!("p_{name}"),
            &format!("{name}_q"),
            &[
                &dist_arg,
                "function=quantile",
                &params_arg,
                "column=p",
                "into=val",
            ],
        );
    }

    let ncb_params = r#"parameters={"alpha":2.0,"beta":5.0,"noncentrality":1.5}"#;
    p.record(
        "evaluate-distribution",
        "p_ncb",
        "ncb_q",
        &[
            "distribution=non_central_beta",
            "function=quantile",
            ncb_params,
            "column=p",
            "into=q",
        ],
    );
    p.record(
        "evaluate-distribution",
        "ncb_q",
        "ncb_roundtrip",
        &[
            "distribution=non_central_beta",
            "function=cdf",
            ncb_params,
            "column=q",
            "into=p_back",
        ],
    );
    p.record(
        "evaluate-distribution",
        "ncb_roundtrip",
        "ncb_pdf",
        &[
            "distribution=non_central_beta",
            "function=density",
            ncb_params,
            "column=q",
            "into=dens",
        ],
    );

    p.ok(&["run"]);
    let db = p.db();

    for (name, spec) in dists {
        for (fn_key, suffix) in [("density", "pdf"), ("cdf", "cdf"), ("quantile", "q")] {
            let expected = spec[fn_key].as_array().unwrap();
            let tbl = format!("{name}_{suffix}");
            let mut stmt = db
                .prepare(&format!(
                    "SELECT id, CAST(val AS DOUBLE) FROM {tbl} ORDER BY id"
                ))
                .unwrap();
            let rows: Vec<(i64, f64)> = stmt
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
                .unwrap()
                .map(Result::unwrap)
                .collect();
            assert_eq!(rows.len(), expected.len(), "{tbl}");
            for (i, want) in expected.iter().enumerate() {
                assert_rel_close(
                    rows[i].1,
                    want.as_f64().unwrap(),
                    1e-5,
                    1e-9,
                    &format!("{tbl}[{i}]"),
                );
            }
        }
    }

    let mut stmt = db
        .prepare("SELECT p, p_back, dens FROM ncb_pdf ORDER BY id")
        .unwrap();
    let ncb_rows: Vec<(f64, f64, f64)> = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(ncb_rows.len(), 3);
    for (p_in, p_back, dens) in ncb_rows {
        assert_close(p_back, p_in, 1e-8, "non_central_beta cdf(quantile(p))");
        assert!(dens > 0.0, "non_central_beta density > 0, got {dens}");
    }
}
