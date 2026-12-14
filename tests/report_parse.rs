use std::collections::BTreeSet;
use std::path::PathBuf;

use arcform::spec::{
    ChartEmbed, DEFAULT_REPORT_FILENAME, LookupLiteral, Manifest, ParsedReport, ReportDependencies,
    ReportFrontmatter, ReportNode, RunField, TableDirective, ValueBinding, ValueFormat, ValueRef,
    parse_report, report_dependencies, report_path,
};

#[test]
fn report_path_defaults_to_report_md_and_respects_manifest_override() {
    let dir = tempfile::tempdir().unwrap();
    let proto = dir.path();

    // Omitted report: with no report.md on disk -> Ok(None).
    std::fs::write(proto.join("arcform.yaml"), "name: proto\nsteps: []\n").unwrap();
    assert_eq!(DEFAULT_REPORT_FILENAME, "report.md");
    assert_eq!(report_path(proto).unwrap(), None);

    // Omitted report: with report.md present -> Ok(Some("report.md")).
    std::fs::write(proto.join("report.md"), "# Default Report\n").unwrap();
    assert_eq!(
        report_path(proto).unwrap(),
        Some(PathBuf::from("report.md"))
    );

    // Explicit report: reports/q4.md missing -> Err naming configured path.
    std::fs::write(
        proto.join("arcform.yaml"),
        "name: proto\nreport: reports/q4.md\nsteps: []\n",
    )
    .unwrap();
    let err = report_path(proto).unwrap_err().to_string();
    assert!(
        err.contains("reports/q4.md"),
        "missing configured report error must name path: {err}"
    );

    // Explicit report: reports/q4.md present -> Ok(Some("reports/q4.md")).
    std::fs::create_dir_all(proto.join("reports")).unwrap();
    std::fs::write(proto.join("reports/q4.md"), "# Q4 Report\n").unwrap();
    assert_eq!(
        report_path(proto).unwrap(),
        Some(PathBuf::from("reports/q4.md"))
    );

    // Lexical ./ prefix normalises cleanly.
    std::fs::write(
        proto.join("arcform.yaml"),
        "name: proto\nreport: ./reports/q4.md\nsteps: []\n",
    )
    .unwrap();
    assert_eq!(
        report_path(proto).unwrap(),
        Some(PathBuf::from("reports/q4.md"))
    );

    // Configured path pointing at a directory -> Err naming configured path.
    std::fs::write(
        proto.join("arcform.yaml"),
        "name: proto\nreport: reports\nsteps: []\n",
    )
    .unwrap();
    let dir_err = report_path(proto).unwrap_err().to_string();
    assert!(
        dir_err.contains("reports"),
        "directory report target error must name path: {dir_err}"
    );
}

#[test]
fn report_path_refuses_traversal_and_outside_symlinks() {
    // Manifest::from_yaml_str refuses lexical traversal, absolute paths, empty, and dot.
    for bad in [
        "../secret.md",
        "reports/../../secret.md",
        "/abs.md",
        "",
        "   ",
        ".",
        "./",
        "reports/",
        "reports\\q4.md",
    ] {
        let yaml = format!("name: proto\nreport: {bad:?}\nsteps: []\n");
        assert!(
            Manifest::from_yaml_str(&yaml).is_err(),
            "Manifest::from_yaml_str must reject report: {bad:?}"
        );
    }

    let root = tempfile::tempdir().unwrap();
    let proto = root.path().join("proto");
    let outside = root.path().join("outside");
    std::fs::create_dir_all(&proto).unwrap();
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::write(outside.join("secret.md"), "# Secret\n").unwrap();

    // report_path refuses traversal in arcform.yaml.
    std::fs::write(
        proto.join("arcform.yaml"),
        "name: proto\nreport: ../outside/secret.md\nsteps: []\n",
    )
    .unwrap();
    assert!(report_path(&proto).is_err());

    #[cfg(unix)]
    {
        // Explicit report: symlink pointing outside dir is rejected by Manifest::load and report_path.
        std::os::unix::fs::symlink(outside.join("secret.md"), proto.join("linked.md")).unwrap();
        std::fs::write(
            proto.join("arcform.yaml"),
            "name: proto\nreport: linked.md\nsteps: []\n",
        )
        .unwrap();
        assert!(
            Manifest::load(&proto).is_err(),
            "Manifest::load must reject report symlink escaping dir"
        );
        assert!(
            report_path(&proto).is_err(),
            "report_path must reject explicit report symlink escaping dir"
        );

        // Symlinked directory pointing outside dir is also rejected.
        std::os::unix::fs::symlink(&outside, proto.join("ext_dir")).unwrap();
        std::fs::write(
            proto.join("arcform.yaml"),
            "name: proto\nreport: ext_dir/secret.md\nsteps: []\n",
        )
        .unwrap();
        assert!(Manifest::load(&proto).is_err());
        assert!(report_path(&proto).is_err());

        // Default report.md as a symlink pointing outside dir is rejected by report_path.
        std::fs::write(proto.join("arcform.yaml"), "name: proto\nsteps: []\n").unwrap();
        std::os::unix::fs::symlink(outside.join("secret.md"), proto.join("report.md")).unwrap();
        assert!(
            report_path(&proto).is_err(),
            "report_path must reject default report.md symlink escaping dir"
        );

        // Internal symlink inside dir is allowed.
        std::fs::remove_file(proto.join("report.md")).unwrap();
        std::fs::create_dir_all(proto.join("docs")).unwrap();
        std::fs::write(proto.join("docs/real.md"), "# Real\n").unwrap();
        std::os::unix::fs::symlink("docs/real.md", proto.join("report.md")).unwrap();
        assert_eq!(
            report_path(&proto).unwrap(),
            Some(PathBuf::from("report.md"))
        );

        // Symlink loop fails closed in both Manifest::load and report_path.
        std::os::unix::fs::symlink("loop_b.md", proto.join("loop_a.md")).unwrap();
        std::os::unix::fs::symlink("loop_a.md", proto.join("loop_b.md")).unwrap();
        std::fs::write(
            proto.join("arcform.yaml"),
            "name: proto\nreport: loop_a.md\nsteps: []\n",
        )
        .unwrap();
        assert!(Manifest::load(&proto).is_err());
        assert!(report_path(&proto).is_err());
    }
}

#[test]
fn parse_report_extracts_frontmatter_values_tables_charts_and_guards() {
    let md = "\
---
title: Q4 Summary
subtitle: All regions
provenance: false
author: Analyst
region: APAC
---

# Overview on {{ run.finished_date | date }}

Growth was {{ measures.s.c | +.1pp }} (run `{{ run.id }}` at {{ run.finished_at | iso }} / {{ run.outcome }}).
First row: {{ tables.t[0].c }}, last row: {{ tables.t[-1].c }}, single: {{ tables.t.c }}.
China: {{ tables.t[country=\"China\"].change_pct | +.1pp }}.
Missing lookup: {{ tables.t[id=42].val | default(\"N/A\") }}.
Bool lookup: {{ tables.t[active=true].score | default('none') | ,.2f }} and {{ tables.t[flag=false].pct | +.1% }}.
Other formats: {{ measures.m.n | int }} {{ measures.m.y | year }} {{ measures.m.f | +,.1f }} {{ measures.m.p | .0% }}.

{{ table(\"t\", cols=\"a,b\", limit=10) }}

{{ table('t2') }}

![Caption](charts/foo.yaml)

![](panels/bar.yaml)

![Dash](dashboards/main.yaml)

![Logo](assets/logo.png)

<!-- guard: c1, c2 -->
Top guarded claim {{ measures.g.v | ,.0f }}.

<!-- guard: c3 -->
Nested claim {{ tables.t2[0].x }}.
<!-- /guard -->
<!-- /guard -->
";

    let parsed = parse_report(md).unwrap();
    assert_eq!(
        parsed.frontmatter,
        ReportFrontmatter {
            title: Some("Q4 Summary".into()),
            subtitle: Some("All regions".into()),
            provenance: false,
            unknown_keys: vec!["author".into(), "region".into()],
        }
    );

    // Spot-check key AST nodes in sequence.
    let values: Vec<&ValueBinding> = parsed
        .nodes
        .iter()
        .filter_map(|n| match n {
            ReportNode::Value(v) => Some(v),
            _ => None,
        })
        .collect();
    assert_eq!(values.len(), 15, "expected 15 top-level value bindings");

    assert_eq!(
        values[0],
        &ValueBinding {
            reference: ValueRef::RunField(RunField::FinishedDate),
            format: Some(ValueFormat::Date),
            default: None,
            line: 9,
            col: 15,
        }
    );
    assert_eq!(
        values[1],
        &ValueBinding {
            reference: ValueRef::Measure {
                step: "s".into(),
                column: "c".into(),
            },
            format: Some(ValueFormat::PercentagePoints {
                plus: true,
                decimals: 1,
            }),
            default: None,
            line: 11,
            col: 12,
        }
    );
    assert_eq!(
        values[2].reference,
        ValueRef::RunField(RunField::FinishedAt)
    );
    assert_eq!(values[2].format, Some(ValueFormat::Iso));
    assert_eq!(values[3].reference, ValueRef::RunField(RunField::Outcome));
    assert_eq!(
        values[4].reference,
        ValueRef::TableIndex {
            table: "t".into(),
            index: 0,
            column: "c".into(),
        }
    );
    assert_eq!(
        values[5].reference,
        ValueRef::TableIndex {
            table: "t".into(),
            index: -1,
            column: "c".into(),
        }
    );
    assert_eq!(
        values[6].reference,
        ValueRef::TableSingle {
            table: "t".into(),
            column: "c".into(),
        }
    );
    assert_eq!(
        values[7].reference,
        ValueRef::TableLookup {
            table: "t".into(),
            key_column: "country".into(),
            key_value: LookupLiteral::Str("China".into()),
            column: "change_pct".into(),
        }
    );
    assert_eq!(
        values[7].format,
        Some(ValueFormat::PercentagePoints {
            plus: true,
            decimals: 1,
        })
    );
    assert_eq!(
        values[8],
        &ValueBinding {
            reference: ValueRef::TableLookup {
                table: "t".into(),
                key_column: "id".into(),
                key_value: LookupLiteral::Int(42),
                column: "val".into(),
            },
            format: None,
            default: Some("N/A".into()),
            line: 14,
            col: 17,
        }
    );
    assert_eq!(
        values[9].reference,
        ValueRef::TableLookup {
            table: "t".into(),
            key_column: "active".into(),
            key_value: LookupLiteral::Bool(true),
            column: "score".into(),
        }
    );
    assert_eq!(values[9].default.as_deref(), Some("none"));
    assert_eq!(
        values[9].format,
        Some(ValueFormat::Fixed {
            commas: true,
            plus: false,
            decimals: 2,
        })
    );
    assert_eq!(
        values[10].reference,
        ValueRef::TableLookup {
            table: "t".into(),
            key_column: "flag".into(),
            key_value: LookupLiteral::Bool(false),
            column: "pct".into(),
        }
    );
    assert_eq!(
        values[10].format,
        Some(ValueFormat::Percent {
            plus: true,
            decimals: 1,
        })
    );
    assert_eq!(values[11].format, Some(ValueFormat::Int));
    assert_eq!(values[12].format, Some(ValueFormat::Year));
    assert_eq!(
        values[13].format,
        Some(ValueFormat::Fixed {
            commas: true,
            plus: true,
            decimals: 1,
        })
    );
    assert_eq!(
        values[14].format,
        Some(ValueFormat::Percent {
            plus: false,
            decimals: 0,
        })
    );

    // Check tables.
    let tables: Vec<&TableDirective> = parsed
        .nodes
        .iter()
        .filter_map(|n| match n {
            ReportNode::Table(t) => Some(t),
            _ => None,
        })
        .collect();
    assert_eq!(
        tables,
        vec![
            &TableDirective {
                table: "t".into(),
                cols: Some(vec!["a".into(), "b".into()]),
                limit: 10,
                line: 18,
            },
            &TableDirective {
                table: "t2".into(),
                cols: None,
                limit: 50,
                line: 20,
            },
        ]
    );

    // Check charts (non-.yaml assets/logo.png remains literal Markdown).
    let charts: Vec<&ChartEmbed> = parsed
        .nodes
        .iter()
        .filter_map(|n| match n {
            ReportNode::Chart(c) => Some(c),
            _ => None,
        })
        .collect();
    assert_eq!(
        charts,
        vec![
            &ChartEmbed {
                path: "charts/foo.yaml".into(),
                alt: "Caption".into(),
                line: 22,
            },
            &ChartEmbed {
                path: "panels/bar.yaml".into(),
                alt: String::new(),
                line: 24,
            },
            &ChartEmbed {
                path: "dashboards/main.yaml".into(),
                alt: "Dash".into(),
                line: 26,
            },
        ]
    );
    let has_logo = parsed.nodes.iter().any(|n| match n {
        ReportNode::Markdown(text) => text.contains("![Logo](assets/logo.png)"),
        _ => false,
    });
    assert!(has_logo, "non-.yaml image must remain literal Markdown");

    // Check nested guards.
    let guard = parsed
        .nodes
        .iter()
        .find_map(|n| match n {
            ReportNode::Guard {
                checks,
                line,
                children,
            } => Some((checks, *line, children)),
            _ => None,
        })
        .expect("outer guard node");
    assert_eq!(guard.0, &vec!["c1".to_string(), "c2".to_string()]);
    assert_eq!(guard.1, 30);
    assert!(guard.2.iter().any(|child| matches!(
        child,
        ReportNode::Guard { checks, line: 33, .. } if checks == &vec!["c3".to_string()]
    )));
}

#[test]
fn parse_report_extracts_default_frontmatter_when_omitted() {
    let parsed = parse_report("Plain body with {{ run.id }}.\n").unwrap();
    assert_eq!(
        parsed.frontmatter,
        ReportFrontmatter {
            title: None,
            subtitle: None,
            provenance: true,
            unknown_keys: Vec::new(),
        }
    );
    assert_eq!(
        parsed.nodes,
        vec![
            ReportNode::Markdown("Plain body with ".into()),
            ReportNode::Value(ValueBinding {
                reference: ValueRef::RunField(RunField::Id),
                format: None,
                default: None,
                line: 1,
                col: 17,
            }),
            ReportNode::Markdown(".\n".into()),
        ]
    );
}

#[test]
fn parse_report_preserves_braces_in_code_and_rejects_malformed_syntax() {
    let code_only = "\
Inline `{{ not_a_binding }}` and multi-tick `` `{{ also_not }}` `` and `<!-- guard: nope -->` and `![bad](../outside.yaml)`.

```markdown
{{ not_a_binding }}
{{ table(\"t\") }}
<!-- guard: fake -->
<!-- /guard -->
![bad](../outside.yaml)
```

~~~
{{ tilde_ignored }}
<!-- /guard -->
~~~

Unmatched stray ` backtick still parses {{ run.outcome }}.
";
    let parsed = parse_report(code_only).unwrap();
    assert_eq!(
        parsed
            .nodes
            .iter()
            .filter(|n| !matches!(n, ReportNode::Markdown(_)))
            .count(),
        1,
        "only the real run.outcome binding outside code should parse: {:?}",
        parsed.nodes
    );
    let combined_md: String = parsed
        .nodes
        .iter()
        .filter_map(|n| match n {
            ReportNode::Markdown(s) => Some(s.as_str()),
            _ => None,
        })
        .collect();
    assert!(combined_md.contains("{{ not_a_binding }}"));
    assert!(combined_md.contains("{{ tilde_ignored }}"));
    assert!(combined_md.contains("![bad](../outside.yaml)"));

    // Line-numbered error cases.
    let cases = [
        ("ok\n{{ unclosed\n", 2, "unclosed"),
        ("ok\n\n<!-- /guard -->\n", 3, "guard"),
        ("<!-- guard: a -->\nbody\n", 1, "guard"),
        ("<!-- guard:   -->\nbody\n<!-- /guard -->\n", 1, "guard"),
        ("line 1\n![bad](../outside.yaml)\n", 2, "outside"),
        ("line 1\n![bad](other/foo.yaml)\n", 2, "other"),
        ("line 1\n![bad](/charts/foo.yaml)\n", 2, "/charts/foo.yaml"),
        ("Inline {{ table(\"t\") }} fail\n", 1, "table"),
        ("Line 1\n{{ table(\"t\") }}\n", 2, "table"),
        ("Line 1\n{{ }}\n", 2, "empty"),
        ("Line 1\n{{ bogus.x }}\n", 2, "bogus"),
        ("---\ntitle: unclosed\n", 1, "frontmatter"),
        ("---\nprovenance: \"yes\"\n---\n", 1, "provenance"),
        ("---\ntitle: [a\n---\n", 2, "frontmatter"),
        ("{{ table(\"t\", limit=0) }}\n", 1, "limit"),
        ("{{ table(\"t\", cols=\"\") }}\n", 1, "cols"),
        ("{{ table(\"t\", extra=1) }}\n", 1, "unknown"),
        ("{{ table(\"../x\") }}\n", 1, "invalid table name"),
        ("{{ table(\"a;b\") }}\n", 1, "invalid table name"),
        (
            "{{ table(\"t\", cols=\"a b\") }}\n",
            1,
            "invalid column name",
        ),
        (
            "{{ table(\"t\", cols=\"a,b;c\") }}\n",
            1,
            "invalid column name",
        ),
    ];
    for (input, expected_line, hint) in cases {
        let err = parse_report(input)
            .expect_err(&format!("expected parse error for:\n{input}"))
            .to_string();
        assert!(
            err.contains(&format!("line {expected_line}")),
            "expected line {expected_line} in error for `{input}`: got `{err}`"
        );
        assert!(
            err.to_lowercase().contains(&hint.to_lowercase()),
            "expected hint `{hint}` in error for `{input}`: got `{err}`"
        );
    }
}

#[test]
fn report_dependencies_collects_all_referenced_assets() {
    let md = "\
Top {{ measures.m1.col_a }} and {{ tables.t_single.x }} and `{{ tables.ignored_in_code.y }}` and {{ run.id }}.

{{ table(\"t_dir\", cols=\"a,b\") }}

![Top chart](charts/c_top.yaml)

<!-- guard: check_outer, check_shared -->
Middle {{ tables.t_idx[0].z }} and {{ tables.t_lookup[k=\"v\"].w }}.

<!-- guard: check_inner, check_shared -->
Inner {{ measures.m2.col_b }} and {{ measures.m1.col_a }}.
![Inner panel](panels/p_in.yaml)

{{ table(\"t_guard\") }}
<!-- /guard -->
<!-- /guard -->
";
    let parsed = parse_report(md).unwrap();
    let deps: ReportDependencies = report_dependencies(&parsed);

    assert_eq!(
        deps.tables,
        BTreeSet::from([
            "t_single".to_string(),
            "t_dir".to_string(),
            "t_idx".to_string(),
            "t_lookup".to_string(),
            "t_guard".to_string(),
        ])
    );
    assert_eq!(
        deps.measures,
        BTreeSet::from([
            ("m1".to_string(), "col_a".to_string()),
            ("m2".to_string(), "col_b".to_string()),
        ])
    );
    assert_eq!(
        deps.checks,
        BTreeSet::from([
            "check_outer".to_string(),
            "check_shared".to_string(),
            "check_inner".to_string(),
        ])
    );
    assert_eq!(
        deps.charts,
        BTreeSet::from([
            "charts/c_top.yaml".to_string(),
            "panels/p_in.yaml".to_string()
        ])
    );
}

#[test]
fn parse_report_handles_escaped_quotes_multiline_tables_and_manifest_null_report() {
    // report: null deserialises as None and is omitted on serialisation.
    let m = Manifest::from_yaml_str("name: proto\nreport: null\nsteps: []\n").unwrap();
    assert_eq!(m.report, None);
    let yaml = serde_yaml::to_string(&m).unwrap();
    assert!(!yaml.contains("report:"), "{yaml}");

    let md = "\
---
---

{{ tables.t[key=\"a|b]\\\"c\"].val | default(\"x | y\") | +.2f }}

{{ table(
  \"t_multi\",
  cols=\"a, b\",
  limit=5
) }}

<!-- guard: c1 -->
{{ table(\"t_in_guard\") }}
<!-- /guard -->
";
    let parsed = parse_report(md).unwrap();
    assert!(parsed.frontmatter.provenance);
    assert!(parsed.frontmatter.title.is_none());

    assert_eq!(
        parsed.nodes,
        vec![
            ReportNode::Markdown("\n".into()),
            ReportNode::Value(ValueBinding {
                reference: ValueRef::TableLookup {
                    table: "t".into(),
                    key_column: "key".into(),
                    key_value: LookupLiteral::Str("a|b]\"c".into()),
                    column: "val".into(),
                },
                format: Some(ValueFormat::Fixed {
                    commas: false,
                    plus: true,
                    decimals: 2,
                }),
                default: Some("x | y".into()),
                line: 4,
                col: 1,
            }),
            ReportNode::Markdown("\n\n".into()),
            ReportNode::Table(TableDirective {
                table: "t_multi".into(),
                cols: Some(vec!["a".into(), "b".into()]),
                limit: 5,
                line: 6,
            }),
            ReportNode::Markdown("\n".into()),
            ReportNode::Guard {
                checks: vec!["c1".into()],
                line: 12,
                children: vec![ReportNode::Table(TableDirective {
                    table: "t_in_guard".into(),
                    cols: None,
                    limit: 50,
                    line: 13,
                })],
            },
        ]
    );
}

#[allow(dead_code)]
fn _assert_types_match_contract(_p: ParsedReport) {}
