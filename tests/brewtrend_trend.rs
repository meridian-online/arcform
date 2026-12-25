//! The brewtrend example's `trend_index` reads rising installs as above 1 and falling
//! ones as below 1, and scores 0 where either period falls short of `trend_threshold`.
//!
//! Runs the example's own `load_data.sql` and `trending.sql` through the real `arc`
//! binary over small Homebrew analytics fixtures, so a formula turned upside down, or a
//! threshold compared with the wrong count, fails here. Needs a `duckdb` CLI on PATH,
//! the same requirement as any `arc run`.

use std::path::Path;

#[allow(dead_code)]
use crate::common;
use common::arc_run;

/// One analytics file in Homebrew's shape: `formulae` maps each name to a list of
/// `{<kind>: name, count: "1,234"}` entries.
fn analytics(category: &str, kind: &str, rows: &[(&str, u32)]) -> String {
    let formulae: serde_json::Map<String, serde_json::Value> = rows
        .iter()
        .map(|(name, count)| {
            // Homebrew writes counts as strings with thousands separators.
            let count = count
                .to_string()
                .as_bytes()
                .rchunks(3)
                .rev()
                .map(|c| std::str::from_utf8(c).unwrap())
                .collect::<Vec<_>>()
                .join(",");
            (
                name.to_string(),
                serde_json::json!([{ kind: name, "count": count }]),
            )
        })
        .collect();
    serde_json::json!({
        "category": category,
        "total_items": rows.len(),
        "start_date": "2026-09-08",
        "end_date": "2026-12-07",
        "total_count": rows.iter().map(|(_, c)| c).sum::<u32>(),
        "formulae": formulae,
    })
    .to_string()
}

/// A project running the example's load and trending steps over fixture downloads.
/// Each formula is `(name, installs in the last 30 days, installs in the last 90)`.
fn project(formulae: &[(&str, u32, u32)]) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let models = Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/brewtrend/models");
    for sql in ["load_data.sql", "trending.sql"] {
        std::fs::copy(models.join(sql), dir.path().join(sql)).unwrap();
    }
    std::fs::write(
        dir.path().join("arcform.yaml"),
        "name: brewtrend_fixture\nengine: duckdb\ndb: trends.db\n\
         params:\n  trend_threshold:\n    default: \"300\"\n\
         steps:\n  - name: load\n    sql: load_data.sql\n  - name: trending\n    sql: trending.sql\n",
    )
    .unwrap();

    let data = dir.path().join("data");
    for sub in ["cask", "formula"] {
        std::fs::create_dir_all(data.join(sub)).unwrap();
    }
    let d30: Vec<(&str, u32)> = formulae.iter().map(|(n, d30, _)| (*n, *d30)).collect();
    let d90: Vec<(&str, u32)> = formulae.iter().map(|(n, _, d90)| (*n, *d90)).collect();
    let files = [
        // The catalogues need only the columns `trending.sql` reads.
        (
            "cask/cask.json",
            r#"[{"token": "a-cask", "desc": "A cask", "homepage": "https://example.com/"}]"#
                .to_string(),
        ),
        (
            "formula/formula.json",
            r#"[{"name": "rising", "desc": "A formula", "homepage": "https://example.com/"}]"#
                .to_string(),
        ),
        ("cask/30d.json", analytics("cask_install", "cask", &[])),
        ("cask/90d.json", analytics("cask_install", "cask", &[])),
        (
            "formula/30d.json",
            analytics("formula_install_on_request", "formula", &d30),
        ),
        (
            "formula/90d.json",
            analytics("formula_install_on_request", "formula", &d90),
        ),
    ];
    for (path, body) in files {
        std::fs::write(data.join(path), body).unwrap();
    }
    dir
}

#[test]
fn trend_index_is_above_one_for_rising_installs_and_zero_without_a_baseline() {
    let dir = project(&[
        // 20 a day now against 5 a day before: rising, x4.
        ("rising", 600, 900),
        // 10 a day now against 20 a day before: falling, x0.5.
        ("falling", 300, 1_500),
        // The same daily rate in both periods.
        ("flat", 400, 1_200),
        // Too few installs in the last 30 days to be measured.
        ("quiet", 200, 300),
        // Busy now, but only 10 installs in the earlier 60 days: no baseline.
        ("new", 600, 610),
        // Busy now with no earlier installs at all.
        ("brand_new", 600, 600),
    ]);
    arc_run(dir.path());

    let conn = duckdb::Connection::open(dir.path().join("trends.db")).unwrap();
    let mut stmt = conn
        .prepare("SELECT name, trend_index FROM measures ORDER BY name")
        .unwrap();
    let got: Vec<(String, f64)> = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    let index = |name: &str| {
        got.iter()
            .find(|(n, _)| n == name)
            .unwrap_or_else(|| panic!("{name} missing from measures: {got:?}"))
            .1
    };

    assert!((index("rising") - 4.0).abs() < 1e-9, "{got:?}");
    assert!((index("falling") - 0.5).abs() < 1e-9, "{got:?}");
    assert!((index("flat") - 1.0).abs() < 1e-9, "{got:?}");
    assert_eq!(index("quiet"), 0.0, "{got:?}");
    assert_eq!(index("new"), 0.0, "{got:?}");
    assert_eq!(index("brand_new"), 0.0, "{got:?}");
}
