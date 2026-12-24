//! End to end: a Protocol may hold a block of steps and a wait. arc reads each, refuses one
//! that breaks a rule by name before anything runs, and refuses to run one whose setting
//! this version reads and can't run yet. Through the real `arc` binary.

#[allow(dead_code)]
mod common;

use common::blocks::{ALL_COMPANIES_SQL, COMPANIES, folder, has_log, run};

/// A Protocol named `p` whose `steps:` are `steps`, written at two spaces' indent.
fn protocol(steps: &str) -> String {
    format!("name: p\ndb: build/p.duckdb\nsteps:\n{steps}")
}

/// A step that would publish a table to a lake, named `p`, at `indent` spaces.
fn lake_write(indent: usize) -> String {
    let pad = " ".repeat(indent);
    [
        "- name: p",
        "  op: ducklake_write@1",
        "  with:",
        "    public_base: https://lake.example/",
        "    catalog: catalog/open.ducklake",
        "    data_path: lake/",
        "    local_catalog: build/lake/open.ducklake",
        "    tables:",
        "      - table: main.t",
        "        from: build/t.parquet",
        "        descriptor: t.datapackage.json",
        "        readable_copy: main/t.parquet",
        "    credential:",
        "      type: r2",
        "      bucket: lake",
        "      env: { key_id: K, secret: S, account_id: A }",
    ]
    .iter()
    .map(|line| format!("{pad}{line}\n"))
    .collect()
}

/// `arc run` on `manifest` is refused with `message` in what it prints, exits 1 and leaves
/// no run log.
#[track_caller]
fn refused(manifest: &str, message: &str) {
    let dir = folder(&[("arcform.yaml", manifest), ("s.sql", "SELECT 1")]);
    let (code, stdout, stderr) = run(dir.path());
    assert_eq!(
        code,
        Some(1),
        "expected a refusal of:\n{manifest}\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(
        stderr.contains(message),
        "expected `{message}` for:\n{manifest}\nstderr:\n{stderr}"
    );
    assert!(!has_log(dir.path()), "a refused Protocol left a run log");
}

#[test]
fn a_block_that_breaks_a_rule_is_refused_by_name() {
    let list = "    for_each: { values: [a, b], key: k }\n";
    let retry = "    retry: { max_attempts: 2 }\n";
    let inner = "    steps:\n      - name: s\n        sql: s.sql\n";

    // A list or a condition goes on a block, not on a step.
    for setting in [
        "only_if: \"SELECT true\"",
        "for_each: { values: [a], key: k }",
    ] {
        let word = setting.split(':').next().unwrap();
        refused(
            &protocol(&format!("  - name: s\n    sql: s.sql\n    {setting}\n")),
            &format!(
                "step 's': {word} goes on a block: give the block a name and put this step under its steps:"
            ),
        );
    }

    // What a block is.
    refused(
        &protocol("  - name: b\n    only_if: \"SELECT true\"\n    steps: []\n"),
        "block 'b': has no steps",
    );
    refused(
        &protocol("  - name: b\n    only_if: \"SELECT true\"\n    sql: s.sql\n    steps: []\n"),
        "block 'b': has no steps",
    );
    refused(
        &protocol(&format!("  - name: b\n{inner}")),
        "block 'b': needs for_each, only_if or retry; without one, its steps can stand on their own",
    );
    refused(
        &protocol(&format!(
            "  - name: b\n    only_if: \"SELECT true\"\n    sql: other.sql\n{inner}"
        )),
        "block 'b': holds steps, so it can't also have sql",
    );
    refused(
        &protocol(
            "  - name: b\n    only_if: \"SELECT true\"\n    steps:\n      - name: inner\n        only_if: \"SELECT true\"\n        steps:\n          - name: s\n            sql: s.sql\n",
        ),
        "block 'b': can't hold another block ('inner'); an item can run a whole Protocol with run_protocol",
    );
    refused(
        "name: p\ndb: build/p.duckdb\nhooks:\n  on_success:\n    name: h\n    only_if: \"SELECT true\"\n    steps:\n      - name: t\n        sql: s.sql\nsteps:\n  - name: s\n    sql: s.sql\n",
        "hook on_success can't be a block",
    );

    // What a list is.
    refused(
        &protocol(&format!(
            "  - name: b\n    for_each: {{ values: [a], table: t, key: k }}\n{inner}"
        )),
        "block 'b': for_each takes exactly one of values, table or file",
    );
    refused(
        &protocol(&format!("  - name: b\n    for_each: {{ key: k }}\n{inner}")),
        "block 'b': for_each takes exactly one of values, table or file",
    );
    refused(
        &protocol(&format!(
            "  - name: b\n    for_each: {{ values: [a, a], key: k }}\n{inner}"
        )),
        "block 'b': item 2 of the list repeats the key 'a'",
    );
    refused(
        &protocol(&format!(
            "  - name: b\n    for_each: {{ values: [a, \"\"], key: k }}\n{inner}"
        )),
        "block 'b': item 2 of the list has an empty key",
    );

    // What a list or a block with a retry may hold.
    refused(
        &protocol(&format!(
            "  - name: b\n{list}    steps:\n      - name: m\n        measure: s.sql\n"
        )),
        "block 'b': can't hold the measure 'm': a measure is one number for the run, so put it after the block",
    );
    for setting in [list, retry] {
        refused(
            &protocol(&format!(
                "  - name: b\n{setting}    steps:\n{}",
                lake_write(6)
            )),
            "block 'b': 'p' publishes, so it can't be inside a list or a block with a retry: put it after the block",
        );
        refused(
            &protocol(&format!(
                "  - name: b\n{setting}    steps:\n      - name: p\n        op: http_fetch@1\n        with: {{ url: \"https://example.org/x\", out: build/x.json, method: POST, body: \"{{}}\" }}\n"
            )),
            "block 'b': 'p' sends a request body, so it can't be inside a list or a block with a retry",
        );
    }
    refused(
        &protocol(&format!(
            "  - name: b\n{list}    steps:\n      - name: p\n        op: run_protocol@1\n        with: {{ protocol: ./child, allow_publish: true }}\n"
        )),
        "block 'b': 'p' publishes, so it can't be inside a list or a block with a retry: put it after the block",
    );
    refused(
        &protocol(
            "  - name: b\n    for_each: { values: [a], key: k, not_found: [404] }\n    steps:\n      - name: s\n        command: \"true\"\n",
        ),
        "block 'b': not_found needs a step that fetches: http_fetch, opendal_fetch or dlt",
    );
    refused(
        &protocol(&format!(
            "  - name: b\n    retry: {{ max_attempts: 2, on: [http] }}\n{inner}"
        )),
        "block 'b': on isn't used here: only a failed check starts a block's retry",
    );

    // What a wait is.
    refused(
        &protocol("  - name: w\n    wait:\n      for: { file: build/done.txt }\n"),
        "step 'w': wait needs at_most_sec, the longest it may take",
    );
    refused(
        &protocol(
            "  - name: w\n    wait:\n      for: { file: build/done.txt, sec: 5 }\n      at_most_sec: 60\n",
        ),
        "step 'w': wait takes exactly one of file, url, query or sec",
    );

    // A step's name is its own across the Protocol, inside a block and out.
    refused(
        &protocol(&format!(
            "  - name: s\n    sql: s.sql\n  - name: b\n    only_if: \"SELECT true\"\n{inner}"
        )),
        "duplicate step name: 's'",
    );
}

#[test]
fn a_block_setting_that_isnt_built_is_refused_at_run() {
    let unbuilt = |manifest: &str, message: &str| {
        let dir = folder(&[
            ("arcform.yaml", manifest),
            ("all.sql", ALL_COMPANIES_SQL),
            ("s.sql", "CREATE OR REPLACE TABLE t AS SELECT 1 AS n"),
            ("c.sql", "SELECT 1 WHERE false"),
        ]);
        let (code, stdout, stderr) = run(dir.path());
        assert_eq!(code, Some(1), "stdout:\n{stdout}\nstderr:\n{stderr}");
        assert!(stderr.contains(message), "expected `{message}`:\n{stderr}");
        assert!(!has_log(dir.path()), "a refused Protocol left a run log");
        assert!(
            !dir.path().join("build/p.duckdb").exists(),
            "a refused Protocol ran a step"
        );
    };
    unbuilt(
        &COMPANIES.replace("SITE", "http://127.0.0.1:9"),
        "block 'company_files': this version of arc reads for_each but can't run it yet",
    );
    let inner = "    steps:\n      - name: s\n        sql: s.sql\n";
    unbuilt(
        &protocol(&format!(
            "  - name: gate\n    only_if: \"SELECT true\"\n{inner}"
        )),
        "block 'gate': this version of arc reads only_if but can't run it yet",
    );
    unbuilt(
        &protocol(&format!(
            "  - name: again\n    retry: {{ max_attempts: 2 }}\n{inner}      - name: c\n        check: c.sql\n        risk: a wrong table\n"
        )),
        "block 'again': this version of arc reads retry but can't run it yet",
    );
    unbuilt(
        &protocol("  - name: w\n    wait:\n      for: { sec: 1 }\n  - name: s\n    sql: s.sql\n"),
        "step 'w': this version of arc reads wait but can't run it yet",
    );
}

/// A Protocol with a block loads through the library and says what it holds.
#[test]
fn a_protocol_says_which_steps_are_inside_a_block() {
    use arcform::spec::Manifest;

    let manifest = Manifest::from_yaml_str(&format!(
        "{COMPANIES}  - name: w\n    wait:\n      for: {{ sec: 1 }}\n"
    ))
    .expect("a Protocol with a list and a wait loads");
    let names = |steps: Vec<&arcform::spec::Step>| -> Vec<String> {
        steps.iter().map(|step| step.name.clone()).collect()
    };
    assert_eq!(
        names(manifest.top_level_steps().iter().collect()),
        ["company_files", "all_companies", "w"]
    );
    assert_eq!(
        names(manifest.leaves()),
        ["fetch_company", "all_companies", "w"]
    );
    assert_eq!(
        names(manifest.in_run_order()),
        ["company_files", "fetch_company", "all_companies", "w"]
    );
    assert_eq!(names(manifest.blocks().collect()), ["company_files"]);
    assert_eq!(
        manifest
            .block_of("fetch_company")
            .map(|block| block.name.as_str()),
        Some("company_files")
    );
    assert!(manifest.block_of("all_companies").is_none());
    assert!(manifest.block_of("company_files").is_none());
    assert!(manifest.top_level_steps()[0].is_block());

    // Written back, the block is as it was read.
    let yaml = serde_yaml::to_string(&manifest).unwrap();
    let again = Manifest::from_yaml_str(&yaml).expect("what arc writes, it reads");
    assert_eq!(names(again.in_run_order()), names(manifest.in_run_order()));
    let list = again.top_level_steps()[0].for_each.as_ref().unwrap();
    assert_eq!(list.key, "ticker");
    assert_eq!(list.not_found, [arcform::spec::NotFound::Status(404)]);
}
