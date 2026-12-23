//! End to end for the `simulate-rows` operation: recorded through the real `arc` binary,
//! run on DuckDB, and its samples held to the distributions they are drawn from.

use std::path::PathBuf;
use std::process::{Command, Output};

struct Protocol {
    _root: tempfile::TempDir,
    dir: PathBuf,
    history: PathBuf,
}

/// Every distribution, with parameters whose moments and quantiles are known.
const EVERY: &str = r#"columns=[
  {"name":"flat","distribution":"uniform","low":-2,"high":4},
  {"name":"die","distribution":"uniform_integer","low":1,"high":6},
  {"name":"it's normal","distribution":"normal","mean":100,"sd":15},
  {"name":"skewed","distribution":"lognormal","log_mean":0.5,"log_sd":0.25},
  {"name":"wait","distribution":"exponential","mean":3},
  {"name":"days","distribution":"triangular","low":2,"mode":3,"high":8},
  {"name":"life","distribution":"weibull","shape":2,"scale":10},
  {"name":"hit","distribution":"bernoulli","probability":0.3},
  {"name":"heads","distribution":"binomial","trials":20,"probability":0.3},
  {"name":"calls","distribution":"poisson","mean":4.5},
  {"name":"many","distribution":"poisson","mean":250000},
  {"name":"region","distribution":"categorical","values":["north","o'er","south"],"weights":[5,3,2]},
  {"name":"size","distribution":"categorical","values":[1.5,2.5]}
]"#;

impl Protocol {
    fn new() -> Self {
        let root = tempfile::tempdir().expect("tempdir");
        let dir = root.path().join("work");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("arcform.yaml"),
            "name: simulate\nengine: duckdb\ndb: work.duckdb\n\nsteps: []\n",
        )
        .unwrap();
        Protocol {
            dir,
            history: root.path().join("history"),
            _root: root,
        }
    }

    fn arc(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_arc"))
            .current_dir(&self.dir)
            .env("ARCFORM_HISTORY_DIR", &self.history)
            .args(args)
            .output()
            .expect("spawn arc")
    }

    fn record(&self, name: &str, arguments: &[&str]) -> Output {
        let mut args = vec!["operation", "record", "simulate-rows", "--name", name];
        for argument in arguments {
            args.extend(["--arg", argument]);
        }
        self.arc(&args)
    }

    fn recorded(&self, name: &str, arguments: &[&str]) {
        succeeded(&self.record(name, arguments));
    }

    fn run(&self) -> duckdb::Connection {
        succeeded(&self.arc(&["run"]));
        duckdb::Connection::open(self.dir.join("work.duckdb")).expect("open work.duckdb")
    }
}

fn succeeded(out: &Output) {
    assert!(
        out.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

fn number(db: &duckdb::Connection, sql: &str) -> f64 {
    db.query_row(&format!("SELECT ({sql})::DOUBLE"), [], |r| r.get(0))
        .unwrap_or_else(|e| panic!("{sql}: {e}"))
}

#[test]
fn samples_follow_the_distributions_they_are_drawn_from() {
    let p = Protocol::new();
    p.recorded("draws", &["count=200000", EVERY]);
    let db = p.run();

    let types: String = db
        .query_row(
            "SELECT string_agg(column_name || ' ' || data_type, ', ' ORDER BY ordinal_position) \
             FROM information_schema.columns WHERE table_name = 'draws'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        types,
        "sample BIGINT, flat DOUBLE, die BIGINT, it's normal DOUBLE, skewed DOUBLE, wait DOUBLE, \
         days DOUBLE, life DOUBLE, hit INTEGER, heads BIGINT, calls BIGINT, many BIGINT, \
         region VARCHAR, size DECIMAL(2,1)"
    );
    assert_eq!(
        number(
            &db,
            "SELECT count(*) FROM (SELECT sample, row_number() OVER () AS n FROM draws) \
             WHERE sample = n"
        ),
        200_000.0,
        "the samples are numbered from 1, in order"
    );

    // The mean and variance each distribution has, by its textbook formula. A mean of
    // 200,000 samples lies within 5 standard errors of the true one but for one seed in
    // a million, and this seed is fixed.
    for (column, mean, variance) in [
        ("flat", 1.0, 3.0),
        ("die", 3.5, 35.0 / 12.0),
        ("\"it's normal\"", 100.0, 225.0),
        (
            "skewed",
            (0.5f64 + 0.03125).exp(),
            (0.0625f64.exp() - 1.0) * (1.0f64 + 0.0625).exp(),
        ),
        ("wait", 3.0, 9.0),
        (
            "days",
            13.0 / 3.0,
            (4.0 + 9.0 + 64.0 - 6.0 - 16.0 - 24.0) / 18.0,
        ),
        // The gamma function at 1.5 is half the square root of pi.
        (
            "life",
            5.0 * std::f64::consts::PI.sqrt(),
            100.0 - 25.0 * std::f64::consts::PI,
        ),
        ("hit", 0.3, 0.21),
        ("heads", 6.0, 4.2),
        ("calls", 4.5, 4.5),
        ("many", 250_000.0, 250_000.0),
        ("(region = 'north')::INTEGER", 0.5, 0.25),
        ("(region = 'o''er')::INTEGER", 0.3, 0.21),
        ("size", 2.0, 0.25),
    ] {
        let got = number(&db, &format!("SELECT avg({column}) FROM draws"));
        let error = (variance / 200_000.0f64).sqrt();
        assert!(
            (got - mean).abs() < 5.0 * error,
            "{column}: mean {got}, not {mean}"
        );
        let got = number(&db, &format!("SELECT var_samp({column}) FROM draws"));
        assert!(
            (got / variance - 1.0).abs() < 0.03,
            "{column}: variance {got}, not {variance}"
        );
    }

    // The shape, and not only its first two moments: the share of samples below a point.
    for (below, share) in [
        ("\"it's normal\" < 100 + 1.959964 * 15", 0.975),
        ("skewed < exp(0.5 - 0.25)", 0.158_655),
        ("wait < 3", 0.632_121),
        ("days < 3", 1.0 / 6.0),
        ("life < 10", 0.632_121),
        ("heads <= 3", 0.107_087),
        ("calls = 0", 0.011_109),
        ("calls <= 7", 0.913_414),
    ] {
        let got = number(&db, &format!("SELECT avg(({below})::INTEGER) FROM draws"));
        assert!((got - share).abs() < 0.005, "{below}: {got}, not {share}");
    }
    for (what, low, high) in [("flat", -2.0, 4.0), ("die", 1.0, 6.0), ("days", 2.0, 8.0)] {
        assert!(number(&db, &format!("SELECT min({what}) FROM draws")) >= low);
        assert!(number(&db, &format!("SELECT max({what}) FROM draws")) <= high);
    }
    assert_eq!(number(&db, "SELECT count(DISTINCT die) FROM draws"), 6.0);
    // Independent of one another, and each sample of the one before it.
    for pair in [
        "corr(flat, wait)",
        "corr(calls, heads)",
        "corr(flat, before)",
    ] {
        let got = number(
            &db,
            &format!(
                "SELECT {pair} FROM (SELECT *, lag(flat) OVER (ORDER BY sample) AS before FROM draws)"
            ),
        );
        assert!(got.abs() < 0.012, "{pair} is {got}");
    }
}

#[test]
fn a_seed_repeats_its_samples_and_another_column_does_not_move_them() {
    let p = Protocol::new();
    p.recorded("one", &["count=5000", "seed=7", EVERY]);
    p.recorded("again", &["count=5000", "seed=7", EVERY]);
    p.recorded("other", &["count=5000", "seed=8", EVERY]);
    p.recorded(
        "fewer",
        &[
            "count=100",
            "seed=7",
            r#"columns=[{"name":"calls","distribution":"poisson","mean":4.5},{"name":"flat","distribution":"uniform","low":-2,"high":4}]"#,
        ],
    );
    let differing = |db: &duckdb::Connection, a: &str, b: &str| {
        number(
            db,
            &format!("SELECT count(*) FROM (FROM {a} EXCEPT ALL FROM {b})"),
        )
    };
    let db = p.run();
    assert_eq!(differing(&db, "one", "again"), 0.0);
    assert_eq!(differing(&db, "one", "other"), 5000.0);
    assert_eq!(
        number(
            &db,
            "SELECT count(*) FROM fewer JOIN one USING (sample) \
             WHERE fewer.flat = one.flat AND fewer.calls = one.calls"
        ),
        100.0
    );
    db.execute_batch("CREATE TABLE kept AS FROM one").unwrap();
    drop(db);

    // A second run of the step, forced, and on one thread, draws the same samples.
    succeeded(&p.arc(&["run", "--force"]));
    let db = duckdb::Connection::open(p.dir.join("work.duckdb")).unwrap();
    assert_eq!(differing(&db, "one", "kept"), 0.0);
    let model = std::fs::read_dir(p.dir.join("models"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| path.to_string_lossy().contains("one"))
        .expect("the step's model");
    db.execute_batch("SET threads = 1").unwrap();
    db.execute_batch(&std::fs::read_to_string(model).unwrap())
        .unwrap();
    assert_eq!(differing(&db, "one", "kept"), 0.0);
}

#[test]
fn the_edges_of_each_parameter_still_draw() {
    let p = Protocol::new();
    p.recorded(
        "edges",
        &[
            "count=1000",
            r#"columns=[
              {"name":"never","distribution":"binomial","trials":5,"probability":0},
              {"name":"always","distribution":"binomial","trials":5,"probability":1},
              {"name":"fixed","distribution":"normal","mean":-3,"sd":0},
              {"name":"rising","distribution":"triangular","low":-1,"mode":1,"high":1},
              {"name":"falling","distribution":"triangular","low":-1,"mode":-1,"high":1},
              {"name":"wide","distribution":"uniform_integer","low":-4503599627370495,"high":4503599627370495},
              {"name":"rare","distribution":"poisson","mean":1e-7},
              {"name":"most","distribution":"binomial","trials":1000000,"probability":0.999999},
              {"name":"single","distribution":"categorical","values":[true]},
              {"name":"__arc_n","distribution":"uniform","low":0,"high":1}
            ]"#,
        ],
    );
    let db = p.run();
    assert_eq!(
        number(
            &db,
            "SELECT count(*) FROM edges WHERE never = 0 AND always = 5 AND fixed = -3 \
             AND rising BETWEEN -1 AND 1 AND falling BETWEEN -1 AND 1 \
             AND abs(wide) <= 4503599627370495 AND rare = 0 \
             AND most BETWEEN 999980 AND 1000000 AND single"
        ),
        1000.0
    );
    assert_eq!(
        number(
            &db,
            "SELECT count(*) FROM (SELECT sample, row_number() OVER () AS n FROM edges) \
             WHERE sample = n"
        ),
        1000.0,
        "a column named as the query's own row number leaves the samples in order"
    );
    assert!(number(&db, "SELECT avg(rising) FROM edges") > 0.25);
    assert!(number(&db, "SELECT avg(falling) FROM edges") < -0.25);
}

#[test]
fn a_recorded_step_reads_back_and_depends_on_no_table() {
    let p = Protocol::new();
    p.recorded("draws", &["count=10", EVERY]);
    let out = p.arc(&["operation", "read", "draws"]);
    succeeded(&out);
    let read: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(read["operation"], "simulate-rows");
    assert_eq!(read["as_recorded"], true);

    let out = p.arc(&["protocol", "read", "--json"]);
    succeeded(&out);
    let read: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let step = &read["steps"][0];
    assert_eq!(step["name"], "draws");
    assert_eq!(step["creates"], serde_json::json!(["draws"]));
    assert_eq!(
        step["reads"],
        serde_json::json!([]),
        "an inner name is read as a table"
    );
}

#[test]
fn arguments_a_distribution_cannot_take_are_refused_and_nothing_is_written() {
    let p = Protocol::new();
    let before = std::fs::read(p.dir.join("arcform.yaml")).unwrap();
    for (column, says) in [
        (r#""distribution":"gamma""#, "is one of"),
        (r#""distribution":"normal","mean":1"#, "needs `sd`"),
        (
            r#""distribution":"normal","mean":1,"sd":1,"low":0"#,
            "sets `low`, which `normal` does not take",
        ),
        (
            r#""distribution":"normal","mean":1,"sd":-1"#,
            "minimum of 0",
        ),
        (
            r#""distribution":"uniform","low":2,"high":2"#,
            "`low` below `high`",
        ),
        (
            r#""distribution":"uniform","low":-1e308,"high":1e308"#,
            "`low` below `high`",
        ),
        (
            r#""distribution":"uniform_integer","low":0,"high":1.5"#,
            "whole numbers",
        ),
        (
            r#""distribution":"uniform_integer","low":0,"high":1e17"#,
            "whole numbers",
        ),
        (
            r#""distribution":"triangular","low":0,"mode":3,"high":2"#,
            "`mode` from 0 to 2",
        ),
        (r#""distribution":"exponential","mean":0"#, "`mean` above 0"),
        (
            r#""distribution":"poisson","mean":1000001"#,
            "at most 1000000",
        ),
        (
            r#""distribution":"weibull","shape":0,"scale":1"#,
            "greater than 0",
        ),
        (
            r#""distribution":"weibull","shape":1e-309,"scale":1"#,
            "too close to 0: 1e-309",
        ),
        (
            r#""distribution":"bernoulli","probability":1.1"#,
            "maximum of 1",
        ),
        (
            r#""distribution":"binomial","trials":1.5,"probability":0.5"#,
            "integer",
        ),
        (
            r#""distribution":"categorical","values":["a",1]"#,
            "all text, all numbers",
        ),
        (
            r#""distribution":"categorical","values":["a","b"],"weights":[1]"#,
            "1 `weights` for 2 `values`",
        ),
        (
            r#""distribution":"categorical","values":["a","b"],"weights":[1,0]"#,
            "greater than 0",
        ),
        (
            r#""distribution":"categorical","values":["a","b"],"weights":[3,-1]"#,
            "greater than 0",
        ),
        (
            r#""distribution":"categorical","values":["a","b"],"weights":[1e308,1e308]"#,
            "too large",
        ),
    ] {
        let columns = format!(r#"columns=[{{"name":"x",{column}}}]"#);
        refused(&p.record("draws", &["count=10", &columns]), says);
    }
    let bit = r#""distribution":"bernoulli","probability":0.5"#;
    for (names, says) in [
        (["x", "X"], "twice"),
        (["x", "Sample"], "numbers the samples"),
    ] {
        let columns = format!(
            r#"columns=[{{"name":"{}",{bit}}},{{"name":"{}",{bit}}}]"#,
            names[0], names[1]
        );
        refused(&p.record("draws", &["count=10", &columns]), says);
    }
    let one = format!(r#"columns=[{{"name":"x",{bit}}}]"#);
    refused(&p.record("draws", &["count=0", &one]), "minimum of 1");
    refused(
        &p.record("draws", &["count=1", "seed=-1", &one]),
        "minimum of 0",
    );
    assert_eq!(before, std::fs::read(p.dir.join("arcform.yaml")).unwrap());
    assert!(!p.dir.join("models").exists());
}

fn refused(out: &Output, says: &str) {
    let said = String::from_utf8_lossy(&out.stderr);
    assert!(
        !out.status.success() && said.contains(says),
        "expected {says:?} in: {said}"
    );
}
