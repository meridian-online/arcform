#[allow(dead_code)]
use crate::common;

use std::path::PathBuf;

use arcform::spec::{
    DiagnosticSeverity, Error, GuardStatus, ResolvedBlock, ResolvedChart, ResolvedReport,
    ResolvedTable, RunSummary, TableSource, check_report, check_report_markdown, report_path,
    resolve_report, run_summary,
};

fn write_files(root: &std::path::Path, manifest: &str, files: &[(&str, &str)]) {
    std::fs::write(root.join("arcform.yaml"), manifest).unwrap();
    for (rel, body) in files {
        let full = root.join(rel);
        if let Some(parent) = full.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(full, body).unwrap();
    }
    std::fs::create_dir_all(root.join("build")).unwrap();
}

fn parquet_name(table: &str) -> String {
    let mut name = String::with_capacity(table.len() + 8);
    for byte in table.bytes() {
        if byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-' {
            name.push(char::from(byte));
        } else {
            name.push_str(&format!("%{byte:02X}"));
        }
    }
    name.push_str(".parquet");
    name
}

#[test]
fn resolve_report_formats_measures_tables_dates_and_inline_tables() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();

    let manifest = "\
name: metrics_proto
db: data.duckdb
steps:
  - name: build_tables
    sql: models/build_tables.sql
    description: Build items and singleton summary tables
  - name: headline
    measure: measures/headline.sql
    description: Compute headline metrics
";
    let build_sql = "\
CREATE OR REPLACE TABLE items AS
SELECT * FROM (VALUES
    (1, 'alpha', 1234.56, true, DATE '2026-10-16'),
    (2, 'beta', -56.9, false, DATE '2026-10-17'),
    (3, 'gamma', 42.0, true, DATE '2026-10-18')
) AS t(id, name, score, active, recorded_on);

CREATE OR REPLACE TABLE single_stat AS
SELECT 'global' AS region, 3.14159 AS avg_val, 2026 AS yr;
";
    let measure_sql = "\
SELECT
    1234.567::DOUBLE AS total_rev,
    0.1234::DOUBLE AS growth_ratio,
    -56.9::DOUBLE AS drop_pp,
    302.1::DOUBLE AS rise_pp,
    50411.4::DOUBLE AS big_count,
    42.0::DOUBLE AS whole_float,
    -0.00001::DOUBLE AS near_zero,
    2026.0::DOUBLE AS yr
";
    let chart_a = "\
title: Score by Name
plot:
  - mark: barY
    data: { from: items }
    x: name
    y: score
";
    let chart_b = "\
plot:
  - mark: dot
    data: { from: items }
    x: id
    y: score
";
    let chart_c = "\
title: From YAML Title
plot:
  - mark: barY
    data: { from: items }
    x: name
    y: id
";
    let report_md = "\
---
title: Quarterly Metrics
subtitle: Live bound report
provenance: true
---

# Summary ({{ run.finished_date }})

Run {{ run.id }} ended {{ run.outcome }} at {{ run.finished_at }} (ISO {{ run.finished_date | iso }}, year {{ run.finished_date | year }}).
Measures: rev={{ measures.headline.total_rev | ,.2f }}, ratio={{ measures.headline.growth_ratio | +.1% }}, drop={{ measures.headline.drop_pp | +.1pp }}, rise={{ measures.headline.rise_pp | +.1pp }}, count={{ measures.headline.big_count | int }}, whole={{ measures.headline.whole_float }}, zero={{ measures.headline.near_zero }}, yr={{ measures.headline.yr | year }}.
Indexed: first={{ tables.items[0].name }}, last={{ tables.items[-1].name }}, by_str={{ tables.items[name=\"beta\"].score | +.1f }}, by_int={{ tables.items[id=3].score }}, by_bool={{ tables.items[active=false].name }}.
Single: {{ tables.single_stat.region }} avg={{ tables.single_stat.avg_val }} date={{ tables.items[0].recorded_on | date }} raw_date={{ tables.items[0].recorded_on }} iso={{ tables.items[0].recorded_on | iso }} year={{ tables.items[0].recorded_on | year }}.

{{ table(\"items\", limit=2) }}

{{ table(\"items\", cols=\"name,score\") }}

![Explicit Caption](charts/a.yaml)

![](charts/b.yaml)

![](charts/c.yaml)

![Repeat](charts/a.yaml)
";

    write_files(
        dir,
        manifest,
        &[
            ("models/build_tables.sql", build_sql),
            ("measures/headline.sql", measure_sql),
            ("charts/a.yaml", chart_a),
            ("charts/b.yaml", chart_b),
            ("charts/c.yaml", chart_c),
            ("report.md", report_md),
        ],
    );

    common::arc_run(dir);
    assert_eq!(report_path(dir).unwrap(), Some(PathBuf::from("report.md")));

    let resolved: ResolvedReport =
        resolve_report(dir, &TableSource::Database(dir.join("data.duckdb"))).unwrap();

    assert_eq!(resolved.title.as_deref(), Some("Quarterly Metrics"));
    assert_eq!(resolved.subtitle.as_deref(), Some("Live bound report"));
    assert!(resolved.provenance_enabled);
    assert!(resolved.failed_guards.is_empty());

    // Provenance must carry no host paths.
    let prov_json = serde_json::to_string(&resolved.provenance).unwrap();
    assert!(
        !prov_json.contains(&dir.to_string_lossy().to_string()),
        "RunSummary must never carry host paths: {prov_json}"
    );
    assert_eq!(resolved.provenance.outcome, "success");

    // Extract coalesced Markdown blocks and verify formatted strings.
    let md_all: String = resolved
        .blocks
        .iter()
        .filter_map(|b| match b {
            ResolvedBlock::Markdown(s) => Some(s.as_str()),
            _ => None,
        })
        .collect();

    assert!(
        md_all.contains("rev=1,234.57"),
        "expected fixed commas formatting in:\n{md_all}"
    );
    assert!(
        md_all.contains("ratio=+12.3%"),
        "expected percent formatting in:\n{md_all}"
    );
    assert!(
        md_all.contains("drop=-56.9%, rise=+302.1%"),
        "expected pp formatting in:\n{md_all}"
    );
    assert!(
        md_all.contains("count=50,411"),
        "expected int formatting in:\n{md_all}"
    );
    assert!(
        md_all.contains("whole=42, zero=0, yr=2026."),
        "expected clean float default formatting in:\n{md_all}"
    );
    assert!(
        md_all.contains("first=alpha, last=gamma, by_str=-56.9, by_int=42, by_bool=beta."),
        "expected table indexing & lookups in:\n{md_all}"
    );
    assert!(
        md_all.contains(
            "Single: global avg=3.1416 date=16 October 2026 raw_date=2026-10-16 iso=2026-10-16 year=2026."
        ),
        "expected single-row & date formatting in:\n{md_all}"
    );

    // Check run.finished_date human date format against provenance.finished_at.
    let finished_iso = resolved.provenance.finished_at.as_deref().unwrap();
    let expected_date_prefix = &finished_iso[..10];
    assert!(md_all.contains(&format!("ISO {expected_date_prefix}")));
    assert!(md_all.contains(&format!("year {}", &finished_iso[..4])));

    // Verify inline tables.
    let tables: Vec<&ResolvedTable> = resolved
        .blocks
        .iter()
        .filter_map(|b| match b {
            ResolvedBlock::Table(t) => Some(t),
            _ => None,
        })
        .collect();
    assert_eq!(tables.len(), 2);

    assert_eq!(tables[0].name, "items");
    assert_eq!(
        tables[0].columns,
        vec!["id", "name", "score", "active", "recorded_on"]
    );
    assert_eq!(
        tables[0].numeric_columns,
        vec![true, false, true, false, false]
    );
    assert_eq!(tables[0].total_rows, 3);
    assert!(tables[0].truncated);
    assert_eq!(tables[0].rows.len(), 2);
    assert_eq!(
        tables[0].rows[0],
        vec!["1", "alpha", "1234.56", "true", "2026-10-16"]
    );

    assert_eq!(tables[1].columns, vec!["name", "score"]);
    assert_eq!(tables[1].numeric_columns, vec![false, true]);
    assert!(!tables[1].truncated);
    assert_eq!(tables[1].rows.len(), 3);
    assert_eq!(tables[1].rows[2], vec!["gamma", "42"]);

    // Verify charts deduplicated and caption fallback order: alt -> YAML title -> file stem.
    assert_eq!(
        resolved.charts,
        vec![
            ResolvedChart {
                path: "charts/a.yaml".into(),
                caption: "Explicit Caption".into(),
            },
            ResolvedChart {
                path: "charts/b.yaml".into(),
                caption: "b".into(),
            },
            ResolvedChart {
                path: "charts/c.yaml".into(),
                caption: "From YAML Title".into(),
            },
        ]
    );
    let chart_blocks: Vec<&ResolvedChart> = resolved
        .blocks
        .iter()
        .filter_map(|b| match b {
            ResolvedBlock::Chart(c) => Some(c),
            _ => None,
        })
        .collect();
    assert_eq!(chart_blocks.len(), 4);
}

#[test]
fn resolve_report_rejects_null_without_default_and_ambiguous_lookups() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();

    let manifest = "\
name: edge_cases
db: data.duckdb
steps:
  - name: make_data
    sql: models/make_data.sql
  - name: null_measure
    measure: measures/null_measure.sql
";
    let sql = "\
CREATE OR REPLACE TABLE empty_tbl (k VARCHAR, v DOUBLE);
CREATE OR REPLACE TABLE dup_tbl AS
SELECT * FROM (VALUES
    ('shared', 10.0),
    ('shared', NULL::DOUBLE)
) AS t(k, v);
";
    write_files(
        dir,
        manifest,
        &[
            ("models/make_data.sql", sql),
            (
                "measures/null_measure.sql",
                "SELECT NULL::DOUBLE AS missing_val\n",
            ),
            ("report.md", "Placeholder\n"),
        ],
    );
    common::arc_run(dir);

    let db = TableSource::Database(dir.join("data.duckdb"));

    // 1. NULL with default succeeds.
    std::fs::write(
        dir.join("report.md"),
        "Fallback table: {{ tables.dup_tbl[1].v | default(\"N/A\") }} and measure: {{ measures.null_measure.missing_val | default(\"missing\") }}.\n",
    )
    .unwrap();
    let ok = resolve_report(dir, &db).unwrap();
    assert_eq!(
        ok.blocks,
        vec![ResolvedBlock::Markdown(
            "Fallback table: N/A and measure: missing.\n".into()
        )]
    );

    // 2. Every failing lookup & unguarded NULL yields targeted errors.
    let cases = [
        ("{{ tables.dup_tbl[1].v }}\n", &["dup_tbl", "v", "NULL"][..]),
        (
            "{{ measures.null_measure.missing_val }}\n",
            &["null_measure", "missing_val", "NULL"][..],
        ),
        (
            "{{ tables.dup_tbl[k=\"absent\"].v }}\n",
            &["dup_tbl", "absent", "0"][..],
        ),
        (
            "{{ tables.dup_tbl[k=\"shared\"].v }}\n",
            &["dup_tbl", "shared", "2"][..],
        ),
        ("{{ tables.empty_tbl.v }}\n", &["empty_tbl", "0"][..]),
        ("{{ tables.dup_tbl.v }}\n", &["dup_tbl", "2"][..]),
        ("{{ tables.dup_tbl[5].v }}\n", &["dup_tbl", "5", "2"][..]),
        ("{{ tables.dup_tbl[-3].v }}\n", &["dup_tbl", "-3", "2"][..]),
    ];

    for (md, expected_fragments) in cases {
        std::fs::write(dir.join("report.md"), md).unwrap();
        let err = resolve_report(dir, &db)
            .expect_err(&format!("expected error for: {md}"))
            .to_string();
        for frag in expected_fragments {
            assert!(
                err.to_lowercase().contains(&frag.to_lowercase()),
                "error for `{md}` should mention `{frag}`: got `{err}`"
            );
        }
    }
}

#[test]
fn resolve_report_evaluates_guards_and_refuses_non_green_run() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();

    let manifest = "\
name: guarded
db: data.duckdb
steps:
  - name: make_data
    sql: models/make_data.sql
  - name: warn_pass
    check: checks/pass.sql
    risk: rows should stay empty
    severity: warn
  - name: warn_fail
    check: checks/fail.sql
    risk: values exceeded threshold
    severity: warn
";
    write_files(
        dir,
        manifest,
        &[
            (
                "models/make_data.sql",
                "CREATE OR REPLACE TABLE nums AS SELECT 42 AS n;\n",
            ),
            ("checks/pass.sql", "SELECT n FROM nums WHERE n < 0;\n"),
            ("checks/fail.sql", "SELECT n FROM nums WHERE n > 10;\n"),
            (
                "report.md",
                "\
<!-- guard: warn_pass -->
Passing claim {{ tables.nums.n }}.
<!-- /guard -->

<!-- guard: warn_fail -->
Risky claim {{ tables.nums.n }}.
<!-- /guard -->
",
            ),
        ],
    );
    common::arc_run(dir);

    let db = TableSource::Database(dir.join("data.duckdb"));
    let resolved = resolve_report(dir, &db).unwrap();

    assert_eq!(
        resolved.failed_guards,
        vec![GuardStatus::Failed {
            name: "warn_fail".into(),
            risk: "values exceeded threshold".into(),
            rows_returned: 1,
        }]
    );
    assert_eq!(
        resolved.blocks,
        vec![
            ResolvedBlock::Guarded {
                statuses: vec![GuardStatus::Passed],
                children: vec![ResolvedBlock::Markdown("Passing claim 42.\n".into())],
            },
            ResolvedBlock::Markdown("\n".into()),
            ResolvedBlock::Guarded {
                statuses: vec![GuardStatus::Failed {
                    name: "warn_fail".into(),
                    risk: "values exceeded threshold".into(),
                    rows_returned: 1,
                }],
                children: vec![ResolvedBlock::Markdown("Risky claim 42.\n".into())],
            },
        ]
    );

    // Now make a severity: error check fail so outcome != "success".
    std::fs::write(
        dir.join("arcform.yaml"),
        "\
name: guarded
db: data.duckdb
steps:
  - name: make_data
    sql: models/make_data.sql
  - name: hard_gate
    check: checks/fail.sql
    risk: critical invariant broken
",
    )
    .unwrap();
    let (code, _, _) = common::arc_run_raw(dir);
    assert_ne!(code, Some(0));

    let err = resolve_report(dir, &db).unwrap_err();
    assert!(
        matches!(err, Error::ReportRunNotGreen { .. }),
        "expected ReportRunNotGreen, got {err:?}"
    );
    let msg = err.to_string();
    assert!(msg.contains("hard_gate"), "must name failed step: {msg}");
    assert!(
        msg.contains("critical invariant broken"),
        "must name risk line: {msg}"
    );
}

#[test]
fn resolve_report_detects_edited_step_after_green_run() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();

    let manifest = "\
name: stale_check
db: data.duckdb
steps:
  - name: make_data
    sql: models/make_data.sql
";
    let sql = "CREATE OR REPLACE TABLE t AS SELECT 1 AS n;\n";
    write_files(
        dir,
        manifest,
        &[
            ("models/make_data.sql", sql),
            ("report.md", "Val: {{ tables.t.n }}\n"),
        ],
    );
    common::arc_run(dir);

    let db = TableSource::Database(dir.join("data.duckdb"));
    assert!(resolve_report(dir, &db).is_ok());

    // 1. Edit SQL model after green run -> stale-edit error naming the SQL file.
    std::fs::write(
        dir.join("models/make_data.sql"),
        "CREATE OR REPLACE TABLE t AS SELECT 2 AS n;\n",
    )
    .unwrap();
    let sql_err = resolve_report(dir, &db).unwrap_err().to_string();
    assert!(
        sql_err.contains("models/make_data.sql"),
        "stale SQL error must name edited file: {sql_err}"
    );

    // Re-run cleanly, then edit arcform.yaml -> stale-edit error naming arcform.yaml.
    common::arc_run(dir);
    assert!(resolve_report(dir, &db).is_ok());
    std::fs::write(
        dir.join("arcform.yaml"),
        format!("{manifest}# edited comment\n"),
    )
    .unwrap();
    let manifest_err = resolve_report(dir, &db).unwrap_err().to_string();
    assert!(
        manifest_err.contains("arcform.yaml"),
        "stale manifest error must name arcform.yaml: {manifest_err}"
    );

    // Re-run cleanly, then advance only mtime on SQL file without changing bytes.
    common::arc_run(dir);
    let future = filetime::FileTime::from_unix_time(4_102_444_800, 0);
    filetime::set_file_mtime(dir.join("models/make_data.sql"), future).unwrap();
    let mtime_err = resolve_report(dir, &db).unwrap_err().to_string();
    assert!(
        mtime_err.contains("models/make_data.sql"),
        "mtime stale error must name SQL file: {mtime_err}"
    );
}

#[test]
fn resolve_report_matches_identically_over_duckdb_and_parquet_results() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();

    let manifest = "\
name: parity
db: data.duckdb
steps:
  - name: build
    sql: models/build.sql
    description: Build metrics table
  - name: summary_m
    measure: measures/summary.sql
    description: Summary measures
  - name: warn_check
    check: checks/warn.sql
    risk: delta exceeded bound
    severity: warn
";
    let sql = "\
CREATE OR REPLACE TABLE countries AS
SELECT * FROM (VALUES
    ('USA', 14.2, -23.5, DATE '2026-10-16'),
    ('China', 8.4, 302.1, DATE '2026-10-16'),
    ('India', 2.1, NULL::DOUBLE, DATE '2026-10-16')
) AS t(country, per_capita, change_pct, updated_on);
";
    let report_md = "\
---
title: Country Report
subtitle: Parity Test
provenance: true
---

Top: {{ tables.countries[0].country }} ({{ tables.countries[0].per_capita | ,.1f }}), total={{ measures.summary_m.cnt | int }}.
Fallback: {{ tables.countries[country=\"India\"].change_pct | default(\"N/A\") }}.
Date: {{ tables.countries[0].updated_on | date }} ({{ run.finished_date }}).

{{ table(\"countries\", cols=\"country,per_capita\", limit=2) }}

<!-- guard: warn_check -->
China rose {{ tables.countries[country=\"China\"].change_pct | +.1pp }}.
<!-- /guard -->

![Chart Caption](charts/c.yaml)
";
    write_files(
        dir,
        manifest,
        &[
            ("models/build.sql", sql),
            ("measures/summary.sql", "SELECT 3::DOUBLE AS cnt\n"),
            (
                "checks/warn.sql",
                "SELECT country FROM countries WHERE change_pct > 100;\n",
            ),
            (
                "charts/c.yaml",
                "plot:\n  - mark: barY\n    data: { from: countries }\n    x: country\n    y: per_capita\n",
            ),
            ("report.md", report_md),
        ],
    );
    common::arc_run(dir);

    let db_path = dir.join("data.duckdb");
    let resolved_db = resolve_report(dir, &TableSource::Database(db_path.clone())).unwrap();

    // Export tables to .results/*.parquet and extract RunSummary without host paths.
    let results_dir = dir.join(".results");
    std::fs::create_dir_all(&results_dir).unwrap();
    let pq_path = results_dir.join(parquet_name("countries"));
    {
        let conn = duckdb::Connection::open(&db_path).unwrap();
        let sql_copy = format!(
            "COPY countries TO '{}' (FORMAT PARQUET)",
            pq_path.display().to_string().replace('\'', "''")
        );
        conn.execute_batch(&sql_copy).unwrap();
    }
    let summary: RunSummary = run_summary(dir).unwrap();
    let summary_json = serde_json::to_string_pretty(&summary).unwrap();
    std::fs::write(results_dir.join("run-summary.json"), &summary_json).unwrap();
    let loaded_summary: RunSummary = serde_json::from_str(
        &std::fs::read_to_string(results_dir.join("run-summary.json")).unwrap(),
    )
    .unwrap();

    // Remove the DuckDB file and build/ runs folder to prove ParquetResults needs neither.
    std::fs::remove_file(&db_path).unwrap();
    std::fs::remove_dir_all(dir.join("build")).unwrap();

    let resolved_parquet = resolve_report(
        dir,
        &TableSource::ParquetResults {
            results_dir,
            summary: loaded_summary,
        },
    )
    .unwrap();

    assert_eq!(resolved_parquet, resolved_db);
}

#[test]
fn check_report_warns_on_severity_error_guard_and_reports_broken_chart() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();

    let manifest = "\
name: checker
db: data.duckdb
steps:
  - name: build
    sql: models/build.sql
  - name: m1
    measure: measures/m1.sql
  - name: err_gate
    check: checks/err_gate.sql
    risk: zero values found
";
    write_files(
        dir,
        manifest,
        &[
            (
                "models/build.sql",
                "CREATE OR REPLACE TABLE t AS SELECT 1 AS a, 'x' AS b;\n",
            ),
            ("measures/m1.sql", "SELECT 1.0::DOUBLE AS val\n"),
            ("checks/err_gate.sql", "SELECT a FROM t WHERE a < 0;\n"),
            (
                "charts/good.yaml",
                "plot:\n  - mark: barY\n    data: { from: t }\n    x: b\n    y: a\n",
            ),
            (
                "charts/bad_col.yaml",
                "plot:\n  - mark: barY\n    data: { from: t }\n    x: b\n    y: nonexistent_col\n",
            ),
        ],
    );
    common::arc_run(dir);

    // 1. Guard on severity: error check produces Warning (and not Error).
    let warn_md = "\
---
title: Clean
custom_key: hello
---

<!-- guard: err_gate -->
Measure is {{ measures.m1.val }} and table is {{ tables.t.a }}.
<!-- /guard -->

![Good](charts/good.yaml)
";
    let warn_res = check_report_markdown(dir, warn_md).unwrap();
    assert!(!warn_res.has_errors(), "{:?}", warn_res.diagnostics);
    assert!(warn_res.bindings_checked >= 2);
    assert_eq!(warn_res.charts_checked, 1);
    assert_eq!(warn_res.guards_checked, 1);
    assert!(
        warn_res
            .diagnostics
            .iter()
            .any(|d| d.severity == DiagnosticSeverity::Warning && d.message.contains("err_gate")),
        "expected severity: error guard warning: {:?}",
        warn_res.diagnostics
    );
    assert!(
        warn_res
            .diagnostics
            .iter()
            .any(|d| d.severity == DiagnosticSeverity::Warning && d.message.contains("custom_key")),
        "expected unknown frontmatter key warning: {:?}",
        warn_res.diagnostics
    );

    // 2. Broken column, missing table, missing measure, unknown check, broken chart, missing chart.
    let broken_md = "\
Bad col: {{ tables.t.no_such_col }}.
Bad table: {{ tables.no_such_tbl.a }}.
Bad measure: {{ measures.no_such_m.val }}.
Bad measure col: {{ measures.m1.no_such_col }}.

{{ table(\"t\", cols=\"a,bad_tbl_col\") }}

<!-- guard: no_such_check -->
Inside
<!-- /guard -->

![Broken](charts/bad_col.yaml)
![Missing](charts/missing.yaml)
";
    std::fs::write(dir.join("report.md"), broken_md).unwrap();
    let err_res = check_report(dir).unwrap();
    assert!(err_res.has_errors());
    let error_msgs: Vec<(&Option<usize>, &str)> = err_res
        .diagnostics
        .iter()
        .filter(|d| d.severity == DiagnosticSeverity::Error)
        .map(|d| (&d.line, d.message.as_str()))
        .collect();

    for expected in [
        "no_such_col",
        "no_such_tbl",
        "no_such_m",
        "bad_tbl_col",
        "no_such_check",
        "nonexistent_col",
        "charts/missing.yaml",
    ] {
        assert!(
            error_msgs
                .iter()
                .any(|(line, msg)| line.is_some() && msg.contains(expected)),
            "expected line-numbered error containing `{expected}` in {error_msgs:?}"
        );
    }

    // 3. Syntax error reports a line-numbered Error diagnostic via check_report_markdown.
    let syn_res = check_report_markdown(dir, "ok\n{{ unclosed\n").unwrap();
    assert!(syn_res.has_errors());
    assert!(
        syn_res
            .diagnostics
            .iter()
            .any(|d| d.severity == DiagnosticSeverity::Error && d.line == Some(2))
    );

    // 4. Missing report.md returns an error naming report.md; unrun protocol reports not-run + missing table.
    let unrun_tmp = tempfile::tempdir().unwrap();
    let unrun = unrun_tmp.path();
    write_files(
        unrun,
        "name: unrun\ndb: data.duckdb\nsteps:\n  - name: s\n    sql: models/s.sql\n",
        &[("models/s.sql", "CREATE TABLE t AS SELECT 1 AS a;\n")],
    );
    let missing_report_err = check_report(unrun).unwrap_err().to_string();
    assert!(
        missing_report_err.contains("report.md"),
        "{missing_report_err}"
    );
    let unrun_res = check_report_markdown(unrun, "Val: {{ tables.ghost.a }}\n").unwrap();
    assert!(unrun_res.has_errors());
    assert!(
        unrun_res
            .diagnostics
            .iter()
            .any(|d| d.severity == DiagnosticSeverity::Error && d.message.contains("not run")),
        "{:?}",
        unrun_res.diagnostics
    );
    assert!(
        unrun_res
            .diagnostics
            .iter()
            .any(|d| d.severity == DiagnosticSeverity::Error && d.message.contains("ghost")),
        "{:?}",
        unrun_res.diagnostics
    );
}

#[test]
fn resolve_report_collects_multiple_errors_handles_not_run_guards_and_symlink_escapes() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let proto = root.join("proto");
    let outside = root.join("outside");
    std::fs::create_dir_all(&proto).unwrap();
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::write(
        outside.join("secret.yaml"),
        "plot:\n  - mark: barY\n    data: { from: t }\n",
    )
    .unwrap();

    let manifest = "\
name: multi
db: data.duckdb
steps:
  - name: make_data
    sql: models/make_data.sql
  - name: warn_check
    check: checks/w.sql
    risk: something went wrong
    severity: warn
";
    write_files(
        &proto,
        manifest,
        &[
            (
                "models/make_data.sql",
                "CREATE OR REPLACE TABLE t AS SELECT 1 AS a, 12.34::DECIMAL(10, 2) AS dec, TIMESTAMP '2026-10-16 09:30:00' AS ts;\n",
            ),
            ("checks/w.sql", "SELECT a FROM t WHERE a < 0;\n"),
            (
                "report.md",
                "\
Line 1: {{ tables.t.missing_a }}
Line 2: {{ tables.t.missing_b }}
Line 3: {{ tables.missing_tbl.a }}
",
            ),
        ],
    );
    common::arc_run(&proto);

    let db = TableSource::Database(proto.join("data.duckdb"));
    let err = resolve_report(&proto, &db).unwrap_err().to_string();
    for expected in ["missing_a", "missing_b", "missing_tbl"] {
        assert!(
            err.contains(expected),
            "multi-error should report `{expected}`: {err}"
        );
    }

    // Verify DECIMAL, TIMESTAMP, and NotRun guard status via ParquetResults.
    let results_dir = proto.join(".results");
    std::fs::create_dir_all(&results_dir).unwrap();
    {
        let conn = duckdb::Connection::open(proto.join("data.duckdb")).unwrap();
        let copy_sql = format!(
            "COPY t TO '{}' (FORMAT PARQUET)",
            results_dir.join(parquet_name("t")).display()
        );
        conn.execute_batch(&copy_sql).unwrap();
    }
    let mut summary = run_summary(&proto).unwrap();
    summary.checks.clear(); // Simulate check not having run.
    std::fs::write(
        proto.join("report.md"),
        "\
Decimal: {{ tables.t.dec }}, ts_date: {{ tables.t.ts | date }}, ts_iso: {{ tables.t.ts | iso }}.

<!-- guard: warn_check -->
Guarded text.
<!-- /guard -->
",
    )
    .unwrap();

    let resolved = resolve_report(
        &proto,
        &TableSource::ParquetResults {
            results_dir,
            summary,
        },
    )
    .unwrap();
    assert_eq!(
        resolved.failed_guards,
        vec![GuardStatus::NotRun {
            name: "warn_check".into()
        }]
    );
    let md_text: String = resolved
        .blocks
        .iter()
        .filter_map(|b| match b {
            ResolvedBlock::Markdown(s) => Some(s.as_str()),
            _ => None,
        })
        .collect();
    assert!(
        md_text.contains("Decimal: 12.34, ts_date: 16 October 2026, ts_iso: 2026-10-16."),
        "{md_text}"
    );

    #[cfg(unix)]
    {
        std::fs::create_dir_all(proto.join("charts")).unwrap();
        std::os::unix::fs::symlink(
            outside.join("secret.yaml"),
            proto.join("charts/escape.yaml"),
        )
        .unwrap();
        std::fs::write(proto.join("report.md"), "![Leak](charts/escape.yaml)\n").unwrap();
        let sym_err = resolve_report(&proto, &db).unwrap_err().to_string();
        assert!(
            sym_err.contains("outside"),
            "symlink escaping dir must be refused: {sym_err}"
        );
        let check_res = check_report(&proto).unwrap();
        assert!(check_res.has_errors());
        assert!(
            check_res
                .diagnostics
                .iter()
                .any(|d| d.severity == DiagnosticSeverity::Error && d.message.contains("outside")),
            "{:?}",
            check_res.diagnostics
        );
    }
}

#[test]
fn resolve_and_check_keep_targeted_and_untargeted_runs_isolated() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();

    let manifest = "\
name: targeted_proto
db: default.duckdb
params:
  env_label:
    default: default_env
targets:
  prod:
    db: prod.duckdb
    params:
      env_label: prod_env
steps:
  - name: build
    sql: models/build.sql
  - name: env_measure
    measure: measures/env_measure.sql
  - name: env_guard
    check: checks/env_guard.sql
    risk: prod value triggered warn guard
    severity: warn
";
    let build_sql = "\
CREATE OR REPLACE TABLE env_tbl AS
SELECT getenv('ARC_PARAM_ENV_LABEL') AS label,
       CASE WHEN getenv('ARC_PARAM_ENV_LABEL') = 'prod_env' THEN 99.0 ELSE 10.0 END AS score;
";
    let measure_sql = "\
SELECT CASE WHEN getenv('ARC_PARAM_ENV_LABEL') = 'prod_env' THEN 200.0 ELSE 100.0 END AS metric
";
    let guard_sql = "SELECT label FROM env_tbl WHERE score > 50.0;\n";
    let report_md = "\
<!-- guard: env_guard -->
Env={{ tables.env_tbl.label }}, score={{ tables.env_tbl.score }}, metric={{ measures.env_measure.metric }}.
<!-- /guard -->
";

    write_files(
        dir,
        manifest,
        &[
            ("models/build.sql", build_sql),
            ("measures/env_measure.sql", measure_sql),
            ("checks/env_guard.sql", guard_sql),
            ("report.md", report_md),
        ],
    );

    // 1. Run untargeted first (default.duckdb, metric=100, guard passes).
    common::arc_run(dir);

    // Run IDs sort at second resolution; advance to the next second before running --target prod.
    std::thread::sleep(std::time::Duration::from_millis(1100));

    let prod_out = std::process::Command::new(env!("CARGO_BIN_EXE_arc"))
        .current_dir(dir)
        .env("ARCFORM_DB_DIR", std::env::temp_dir().join("arc-tests-db"))
        .args(["run", "--target", "prod"])
        .output()
        .expect("spawn arc run --target prod");
    assert!(
        prod_out.status.success(),
        "prod run failed: {}",
        String::from_utf8_lossy(&prod_out.stderr)
    );

    let default_resolved =
        resolve_report(dir, &TableSource::Database(dir.join("default.duckdb"))).unwrap();
    let prod_resolved =
        resolve_report(dir, &TableSource::Database(dir.join("prod.duckdb"))).unwrap();

    assert_ne!(
        default_resolved.provenance.run_id,
        prod_resolved.provenance.run_id
    );
    assert!(default_resolved.failed_guards.is_empty());
    assert_eq!(
        prod_resolved.failed_guards,
        vec![GuardStatus::Failed {
            name: "env_guard".into(),
            risk: "prod value triggered warn guard".into(),
            rows_returned: 1,
        }]
    );

    let default_text = match &default_resolved.blocks[0] {
        ResolvedBlock::Guarded { children, .. } => match &children[0] {
            ResolvedBlock::Markdown(s) => s.clone(),
            other => panic!("expected markdown, got {other:?}"),
        },
        other => panic!("expected guarded, got {other:?}"),
    };
    let prod_text = match &prod_resolved.blocks[0] {
        ResolvedBlock::Guarded { children, .. } => match &children[0] {
            ResolvedBlock::Markdown(s) => s.clone(),
            other => panic!("expected markdown, got {other:?}"),
        },
        other => panic!("expected guarded, got {other:?}"),
    };
    assert_eq!(default_text, "Env=default_env, score=10, metric=100.\n");
    assert_eq!(prod_text, "Env=prod_env, score=99, metric=200.\n");

    // check_report with no target picks the newest run (prod) and checks prod.duckdb consistently
    // (never mixing prod's contract with default.duckdb).
    let check_newest = check_report_markdown(
        dir,
        "Prod only match: {{ tables.env_tbl[label=\"prod_env\"].score }}.\n",
    )
    .unwrap();
    assert!(
        !check_newest.has_errors(),
        "untargeted check_report should pair newest run with its matching DB: {:?}",
        check_newest.diagnostics
    );

    // A default-only value lookup fails cleanly against the newest (prod) DB + contract.
    let check_default_val_against_prod = check_report_markdown(
        dir,
        "Default only match: {{ tables.env_tbl[label=\"default_env\"].score }}.\n",
    )
    .unwrap();
    assert!(check_default_val_against_prod.has_errors());
}

#[test]
fn run_summary_scrubs_check_errors_and_host_paths() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let missing_abs = dir.join("missing/secret.csv");
    let home_probe = std::env::var("HOME")
        .ok()
        .filter(|h| !h.is_empty() && h != "/");

    let risk_with_paths = match &home_probe {
        Some(h) => format!("failed reading {} and {h}/private.csv", dir.display()),
        None => format!("failed reading {}", dir.display()),
    };
    let desc_with_paths = match &home_probe {
        Some(h) => format!("Validate against {} and {h}/cache", dir.display()),
        None => format!("Validate against {}", dir.display()),
    };

    let manifest = format!(
        "name: scrub_proto\ndb: data.duckdb\nsteps:\n  - name: broken_check\n    check: checks/broken.sql\n    description: \"{desc_with_paths}\"\n    risk: \"{risk_with_paths}\"\n"
    );
    let broken_sql = format!(
        "SELECT * FROM read_csv('{}');\n",
        missing_abs.display().to_string().replace('\'', "''")
    );

    write_files(dir, &manifest, &[("checks/broken.sql", &broken_sql)]);
    let (code, _, _) = common::arc_run_raw(dir);
    assert_ne!(code, Some(0));

    let summary = run_summary(dir).unwrap();
    let check = summary
        .checks
        .get("broken_check")
        .expect("broken_check recorded");
    assert_eq!(
        check.error.as_deref(),
        Some("the check's query did not run; the local run log holds DuckDB's message")
    );

    let json = serde_json::to_string(&summary).unwrap();
    assert!(
        !json.contains(&dir.to_string_lossy().to_string()),
        "RunSummary JSON leaked protocol dir: {json}"
    );
    assert!(
        !json.contains("No files found") && !json.contains("IO Error"),
        "RunSummary JSON leaked raw DuckDB error message: {json}"
    );
    assert!(
        summary
            .assets
            .iter()
            .any(|a| a.name == "<redacted>/missing/secret.csv"),
        "expected scrubbed asset path in summary.assets: {:?}",
        summary.assets
    );
    if let Some(home) = &home_probe {
        assert!(
            !json.contains(home),
            "RunSummary JSON leaked HOME path `{home}`: {json}"
        );
    }
    assert!(
        summary.steps[0]
            .description
            .as_deref()
            .is_some_and(|d| d.contains("<redacted>")),
        "expected redacted path in description: {:?}",
        summary.steps[0].description
    );
    assert!(
        check.risk.contains("<redacted>"),
        "expected redacted path in risk: {}",
        check.risk
    );
}

#[test]
fn resolve_and_check_refuse_views_without_executing_view_sql() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();

    let manifest = "\
name: view_refusal
db: data.duckdb
steps:
  - name: build
    sql: models/build.sql
";
    let sql = "\
CREATE OR REPLACE TABLE base_t AS SELECT 0 AS divisor, 'ok' AS label;
CREATE OR REPLACE VIEW v_boom AS SELECT 10 / divisor AS ratio, label FROM base_t;
";
    write_files(
        dir,
        manifest,
        &[
            ("models/build.sql", sql),
            ("report.md", "Ratio: {{ tables.v_boom[0].ratio }}\n"),
        ],
    );
    common::arc_run(dir);

    let db = TableSource::Database(dir.join("data.duckdb"));
    let resolve_err = resolve_report(dir, &db).unwrap_err().to_string();
    assert!(
        resolve_err.contains("v_boom") && resolve_err.contains("view"),
        "resolve_report must refuse views cleanly without running view SQL: {resolve_err}"
    );
    assert!(
        !resolve_err.contains("Division by zero") && !resolve_err.contains("Out of Range"),
        "view SQL must not have been executed: {resolve_err}"
    );

    let check_res = check_report_markdown(
        dir,
        "Cell: {{ tables.v_boom[0].ratio }}\n\n{{ table(\"v_boom\") }}\n",
    )
    .unwrap();
    assert!(check_res.has_errors());
    assert_eq!(
        check_res
            .diagnostics
            .iter()
            .filter(|d| d.severity == DiagnosticSeverity::Error
                && d.message.contains("v_boom")
                && d.message.contains("view"))
            .count(),
        2,
        "expected view refusal for both binding and table directive: {:?}",
        check_res.diagnostics
    );
}

#[test]
fn check_report_restricts_results_fallback_for_unrun_target_corrupt_contract_and_mismatched_run_id()
{
    let manifest = "\
name: fallback_guard
db: data.duckdb
targets:
  staging:
    db: staging.duckdb
steps:
  - name: make_data
    sql: models/make_data.sql
";
    let sql = "CREATE OR REPLACE TABLE items AS SELECT 42 AS val;\n";
    let report_md = "Value: {{ tables.items.val }}\n";

    // (a) Unrun `--target staging` alongside `.results/run-summary.json` must refuse, never fall back.
    let tmp_ab = tempfile::tempdir().unwrap();
    let dir_ab = tmp_ab.path();
    write_files(
        dir_ab,
        manifest,
        &[("models/make_data.sql", sql), ("report.md", report_md)],
    );
    common::arc_run(dir_ab);

    let results_dir = dir_ab.join(".results");
    std::fs::create_dir_all(&results_dir).unwrap();
    {
        let conn = duckdb::Connection::open(dir_ab.join("data.duckdb")).unwrap();
        let copy_sql = format!(
            "COPY items TO '{}' (FORMAT PARQUET)",
            results_dir.join(parquet_name("items")).display()
        );
        conn.execute_batch(&copy_sql).unwrap();
    }
    let summary = run_summary(dir_ab).unwrap();
    std::fs::write(
        results_dir.join("run-summary.json"),
        serde_json::to_string_pretty(&summary).unwrap(),
    )
    .unwrap();
    std::fs::remove_file(dir_ab.join("data.duckdb")).unwrap();
    std::fs::remove_dir_all(dir_ab.join("build")).unwrap();

    // Baseline: untargeted `.results/`-only directory without run contracts still passes.
    let baseline = check_report(dir_ab).unwrap();
    assert!(!baseline.has_errors(), "{:?}", baseline.diagnostics);

    let staging_out = std::process::Command::new(env!("CARGO_BIN_EXE_arc"))
        .current_dir(dir_ab)
        .env("ARCFORM_DB_DIR", std::env::temp_dir().join("arc-tests-db"))
        .env_remove("ARC_TARGET")
        .args(["report", "check", "--target", "staging"])
        .output()
        .expect("spawn arc report check --target staging");
    assert!(
        !staging_out.status.success(),
        "unrun --target staging must fail even with .results/ present"
    );
    let staging_stdout = String::from_utf8_lossy(&staging_out.stdout);
    assert!(
        staging_stdout.contains("staging") && staging_stdout.contains("has not run"),
        "expected unrun target error, got stdout:\n{staging_stdout}\nstderr:\n{}",
        String::from_utf8_lossy(&staging_out.stderr)
    );

    // (b) Corrupt `.json` contract in `build/.arcform/runs/` alongside `.results/` must fail closed.
    let runs_dir = dir_ab.join("build").join(".arcform").join("runs");
    std::fs::create_dir_all(&runs_dir).unwrap();
    std::fs::write(
        runs_dir.join("2099-01-01T000000Z-corrupt.json"),
        "{not valid json",
    )
    .unwrap();
    let corrupt_res = check_report(dir_ab).unwrap();
    assert!(corrupt_res.has_errors());
    assert!(
        corrupt_res
            .diagnostics
            .iter()
            .any(|d| d.severity == DiagnosticSeverity::Error && d.message.contains("unreadable")),
        "corrupt contract must surface contract error instead of falling back: {:?}",
        corrupt_res.diagnostics
    );

    // (c) Missing `.duckdb` paired with `.results/run-summary.json` from a different `run_id` must
    // report the missing database and never mix runs.
    let tmp_c = tempfile::tempdir().unwrap();
    let dir_c = tmp_c.path();
    write_files(
        dir_c,
        manifest,
        &[("models/make_data.sql", sql), ("report.md", report_md)],
    );
    common::arc_run(dir_c);

    let results_c = dir_c.join(".results");
    std::fs::create_dir_all(&results_c).unwrap();
    {
        let conn = duckdb::Connection::open(dir_c.join("data.duckdb")).unwrap();
        let copy_sql = format!(
            "COPY items TO '{}' (FORMAT PARQUET)",
            results_c.join(parquet_name("items")).display()
        );
        conn.execute_batch(&copy_sql).unwrap();
    }
    let real_summary = run_summary(dir_c).unwrap();
    let mut mismatched = real_summary.clone();
    mismatched.run_id = "other-run-id".into();
    std::fs::write(
        results_c.join("run-summary.json"),
        serde_json::to_string_pretty(&mismatched).unwrap(),
    )
    .unwrap();
    std::fs::remove_file(dir_c.join("data.duckdb")).unwrap();

    let mismatch_res = check_report(dir_c).unwrap();
    assert!(mismatch_res.has_errors());
    assert!(
        mismatch_res.diagnostics.iter().any(|d| {
            d.severity == DiagnosticSeverity::Error
                && d.message.contains("no database for this Protocol yet")
        }),
        "mismatched run_id in .results/ must report missing database: {:?}",
        mismatch_res.diagnostics
    );

    // Matching `run_id` in `.results/run-summary.json` is accepted when untargeted.
    std::fs::write(
        results_c.join("run-summary.json"),
        serde_json::to_string_pretty(&real_summary).unwrap(),
    )
    .unwrap();
    let matched_res = check_report(dir_c).unwrap();
    assert!(!matched_res.has_errors(), "{:?}", matched_res.diagnostics);
}

#[test]
fn check_report_deduplicates_failed_guards_while_keeping_line_diagnostics() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();

    let manifest = "\
name: dup_guard
db: data.duckdb
steps:
  - name: make_data
    sql: models/make_data.sql
  - name: warn_fail
    check: checks/warn_fail.sql
    risk: values exceeded threshold
    severity: warn
";
    write_files(
        dir,
        manifest,
        &[
            (
                "models/make_data.sql",
                "CREATE OR REPLACE TABLE nums AS SELECT 42 AS n;\n",
            ),
            ("checks/warn_fail.sql", "SELECT n FROM nums WHERE n > 10;\n"),
        ],
    );
    common::arc_run(dir);

    let md = "\
<!-- guard: warn_fail -->
First claim {{ tables.nums.n }}.
<!-- /guard -->

<!-- guard: warn_fail -->
Second claim {{ tables.nums.n }}.
<!-- /guard -->
";
    let res = check_report_markdown(dir, md).unwrap();
    assert!(res.has_errors());
    assert_eq!(res.guards_checked, 2);
    assert_eq!(res.failed_guards.len(), 1);
    assert!(matches!(
        &res.failed_guards[0],
        GuardStatus::Failed { name, .. } if name == "warn_fail"
    ));

    let guard_warnings: Vec<Option<usize>> = res
        .diagnostics
        .iter()
        .filter(|d| d.severity == DiagnosticSeverity::Warning && d.message.contains("warn_fail"))
        .map(|d| d.line)
        .collect();
    assert_eq!(guard_warnings, vec![Some(1), Some(5)]);
}

#[test]
fn resolve_and_check_handle_timestamptz_lookups_and_measure_diagnostic_line_prefixes() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();

    let manifest = "\
name: tz_and_measure_diag
db: data.duckdb
steps:
  - name: make_data
    sql: models/make_data.sql
";
    write_files(
        dir,
        manifest,
        &[
            (
                "models/make_data.sql",
                "CREATE OR REPLACE TABLE tz_tbl AS SELECT TIMESTAMPTZ '2026-10-16 07:30:00+00' AS ts, 'utc_match' AS label;\n",
            ),
            (
                "report.md",
                "Matched: {{ tables.tz_tbl[ts=\"2026-10-16T09:30:00+02:00\"].label }}.\n",
            ),
        ],
    );
    common::arc_run(dir);

    let check_ok = check_report(dir).unwrap();
    assert!(!check_ok.has_errors(), "{:?}", check_ok.diagnostics);

    let db = TableSource::Database(dir.join("data.duckdb"));
    let resolved = resolve_report(dir, &db).unwrap();
    assert_eq!(
        resolved.blocks,
        vec![ResolvedBlock::Markdown("Matched: utc_match.\n".into())]
    );

    let bad_measures = "\
{{ measures.missing_step.val }}
{{ measures.make_data.val }}
";
    let diag_res = check_report_markdown(dir, bad_measures).unwrap();
    assert!(diag_res.has_errors());
    let msgs: Vec<(Option<usize>, &str)> = diag_res
        .diagnostics
        .iter()
        .filter(|d| d.severity == DiagnosticSeverity::Error)
        .map(|d| (d.line, d.message.as_str()))
        .collect();
    assert_eq!(msgs.len(), 2, "{msgs:?}");
    assert_eq!(msgs[0].0, Some(1));
    assert!(msgs[0].1.starts_with("line 1: "), "{:?}", msgs[0]);
    assert_eq!(msgs[1].0, Some(2));
    assert!(msgs[1].1.starts_with("line 2: "), "{:?}", msgs[1]);
}

#[test]
fn check_report_cli_with_relative_dir_preserves_dots_and_table_names_while_scrubbing_paths() {
    let tmp = tempfile::tempdir().unwrap();
    let proto = tmp.path().join("sales");
    std::fs::create_dir_all(&proto).unwrap();
    let canon_proto = std::fs::canonicalize(&proto).unwrap();

    let secret_path = canon_proto.join("secret.csv");
    let manifest = format!(
        "\
name: sales
db: data.duckdb
steps:
  - name: build
    sql: models/build.sql
    description: \"Build sales table. Check {}.\"
  - name: warn_sales
    check: checks/warn_sales.sql
    risk: \"sales rows failed. Check {}.\"
    severity: warn
",
        secret_path.display(),
        secret_path.display()
    );
    write_files(
        &proto,
        &manifest,
        &[
            (
                "models/build.sql",
                "CREATE OR REPLACE TABLE sales AS SELECT 1 AS n;\n",
            ),
            (
                "checks/warn_sales.sql",
                "SELECT n FROM sales WHERE n > 0;\n",
            ),
            (
                "report.md",
                "\
<!-- guard: warn_sales -->
Count is {{ tables.sales.n }}.
<!-- /guard -->
",
            ),
        ],
    );
    common::arc_run(&proto);

    let db_dir = tmp.path().join("db");
    for (cwd, arg_dir) in [(proto.as_path(), "."), (tmp.path(), "sales")] {
        let out = std::process::Command::new(env!("CARGO_BIN_EXE_arc"))
            .current_dir(cwd)
            .env("ARCFORM_DB_DIR", &db_dir)
            .env_remove("ARC_TARGET")
            .args(["report", "check", "--dir", arg_dir])
            .output()
            .expect("spawn arc report check");
        assert!(
            !out.status.success(),
            "failing warn guard should make report check fail"
        );
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            stdout.contains("sales rows failed. Check <redacted>/secret.csv."),
            "relative --dir {arg_dir} must preserve dots and 'sales' while scrubbing host path:\n{stdout}"
        );
        assert!(
            !stdout.contains(&canon_proto.to_string_lossy().to_string()),
            "relative --dir {arg_dir} leaked canonical host path:\n{stdout}"
        );
        assert!(
            !stdout.contains(&proto.to_string_lossy().to_string()),
            "relative --dir {arg_dir} leaked host path:\n{stdout}"
        );
    }
}
