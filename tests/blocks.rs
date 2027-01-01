//! End to end: a Protocol may hold a block of steps and a wait. arc reads each, refuses one
//! that breaks a rule by name before anything runs, and refuses to run one whose setting
//! this version reads and can't run yet. Through the real `arc` binary.

use crate::common;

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
    refused(
        &protocol(
            "  - name: w\n    wait:\n      for: { url: \"s3://bucket/done\" }\n      at_most_sec: 60\n",
        ),
        "step 'w': wait's url is an address that starts http:// or https://",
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
        &protocol(
            "  - name: company_files\n    for_each: { values: [ACME], key: ticker }\n    steps:\n      - name: s\n        sql: s.sql\n",
        ),
        "block 'company_files': this version of arc can't run SQL inside a list yet",
    );
    let inner = "    steps:\n      - name: s\n        sql: s.sql\n";
    unbuilt(
        &protocol(&format!(
            "  - name: again\n    retry: {{ max_attempts: 2 }}\n{inner}      - name: c\n        check: c.sql\n        risk: a wrong table\n"
        )),
        "block 'again': this version of arc reads retry but can't run it yet",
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

// ---------------------------------------------------------------- readers see inside a block

/// What still stops a run that holds a block once every check has passed it.
const NOT_BUILT: &str = "can't run it yet";

/// `step`, an entry of `steps:` written at two spaces, standing alone in a Protocol.
fn outside(step: &str) -> String {
    protocol(step)
}

/// `step`, as [`outside`] takes it, inside a block with a condition.
fn inside(step: &str) -> String {
    let inner: String = step.lines().map(|line| format!("    {line}\n")).collect();
    protocol(&format!(
        "  - name: gate\n    only_if: \"SELECT true\"\n    steps:\n{inner}"
    ))
}

/// One `arc run` on `manifest` beside `files`.
fn run_with(manifest: &str, files: &[(&str, &str)]) -> (Option<i32>, String) {
    let mut all = vec![("arcform.yaml", manifest)];
    all.extend_from_slice(files);
    let dir = folder(&all);
    let (code, _, stderr) = run(dir.path());
    (code, stderr)
}

/// `arc` with `args` in `dir`: its exit code, stdout and stderr.
fn arc(dir: &std::path::Path, args: &[&str]) -> (Option<i32>, String, String) {
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_arc"))
        .current_dir(dir)
        .args(args)
        .output()
        .expect("spawn arc");
    (
        out.status.code(),
        common::strip_ansi(&String::from_utf8_lossy(&out.stdout)),
        common::strip_ansi(&String::from_utf8_lossy(&out.stderr)),
    )
}

#[test]
fn a_command_inside_a_block_meets_the_allow_list() {
    let step = "  - name: s\n    command: \"curl https://example.com\"\n";
    let (alone_code, alone) = run_with(&outside(step), &[]);
    let (code, stderr) = run_with(&inside(step), &[]);
    let refusal = "step 's', command: program 'curl' is not in the allowed set";
    assert!(alone.contains(refusal), "{alone}");
    assert!(stderr.contains(refusal), "{stderr}");
    assert_eq!(code, alone_code, "{stderr}");
    assert!(!stderr.contains(NOT_BUILT), "{stderr}");
}

#[test]
fn a_secret_inside_a_block_is_asked_for() {
    use arcform::spec::{Manifest, required_secrets};

    let asked = |manifest: &str| -> Vec<(String, String)> {
        let manifest = Manifest::from_yaml_str(manifest).expect("the Protocol loads");
        required_secrets(&manifest)
            .unwrap()
            .into_iter()
            .flat_map(|secret| {
                let var = secret.env_var.clone();
                secret
                    .consumers
                    .into_iter()
                    .map(move |consumer| (var.clone(), consumer.step_name))
            })
            .collect()
    };
    let step = "  - name: s\n    command: \"true\"\n    secrets: [API_TOKEN]\n";
    let wanted = [("API_TOKEN".to_string(), "s".to_string())];
    assert_eq!(asked(&outside(step)), wanted);
    assert_eq!(asked(&inside(step)), wanted);

    // A list's step holds `{{column}}` where its operator reads a setting, and is still asked.
    let list = protocol(
        "  - name: b\n    for_each: { values: [a, b], key: k }\n    steps:\n      - name: f\n        op: http_fetch@1\n        with:\n          url: \"https://example.com/{{k}}.csv\"\n          out: \"build/{{k}}.csv\"\n          headers_env: { Authorization: SITE_TOKEN }\n",
    );
    assert_eq!(asked(&list), [("SITE_TOKEN".to_string(), "f".to_string())]);

    // A wait takes no `secrets:`; the variables its headers name are asked for.
    let wait = "  - name: w\n    wait:\n      for:\n        url: https://example.com/ready\n        headers_env:\n          Authorization: { env: WAIT_TOKEN, prefix: \"Bearer \" }\n      at_most_sec: 60\n";
    let wanted = [("WAIT_TOKEN".to_string(), "w".to_string())];
    assert_eq!(asked(&outside(wait)), wanted);
    assert_eq!(asked(&inside(wait)), wanted);
}

/// A block that makes a table, publishes it and then tests it; with `check_block`, the
/// test is in a second block with that condition, which makes the table too.
fn publish_then_check(check_block: Option<&str>) -> String {
    let lake = lake_write(6);
    let check = "- name: c\n  check: c.sql\n  risk: a wrong table\n";
    let at = |indent: usize| -> String {
        let pad = " ".repeat(indent);
        check.lines().map(|line| format!("{pad}{line}\n")).collect()
    };
    let head = "  - name: gate\n    only_if: \"SELECT true\"\n    steps:\n      - name: make\n        sql: make.sql\n      - name: export\n        sql: export.sql\n";
    match check_block {
        None => protocol(&format!("{head}{lake}{}", at(6))),
        Some(condition) => protocol(&format!(
            "{head}{lake}  - name: other\n    only_if: \"{condition}\"\n    steps:\n      - name: make_too\n        sql: make_too.sql\n{}",
            at(6)
        )),
    }
}

#[test]
fn a_publish_before_a_check_in_one_block_is_refused() {
    let files = [
        ("make.sql", "CREATE OR REPLACE TABLE t AS SELECT 1 AS n"),
        (
            "export.sql",
            "COPY t TO 'build/t.parquet' (FORMAT parquet);",
        ),
        ("make_too.sql", "CREATE OR REPLACE TABLE t AS SELECT 2 AS n"),
        ("c.sql", "SELECT * FROM t WHERE n IS NULL"),
    ];
    let (code, stderr) = run_with(&publish_then_check(None), &files);
    assert_eq!(code, Some(1), "{stderr}");
    assert!(
        stderr.contains("step 'p' publishes before the error check 'c'"),
        "{stderr}"
    );

    // A check in another block with a condition tests only what that block makes, so it is
    // not late for this block's publish: two blocks with opposite conditions may make one
    // table.
    let (_, stderr) = run_with(&publish_then_check(Some("SELECT false")), &files);
    assert!(!stderr.contains("publishes before"), "{stderr}");

    // A condition around a check doesn't turn the rule off: a block that makes nothing
    // and tests a table made and published outside it is late as any check is.
    let outer = protocol(&format!(
        "  - name: make\n    sql: make.sql\n  - name: export\n    sql: export.sql\n{}  - name: later\n    only_if: \"SELECT true\"\n    steps:\n      - name: c\n        check: c.sql\n        risk: a wrong table\n",
        lake_write(2)
    ));
    let (code, stderr) = run_with(&outer, &files);
    assert_eq!(code, Some(1), "{stderr}");
    assert!(
        stderr.contains("step 'p' publishes before the error check 'c'"),
        "{stderr}"
    );

    // Nor does a block that only adds rows to the outer table, or rebuilds it after its
    // check: the check still tests what was published.
    let check = "      - name: c\n        check: c.sql\n        risk: a wrong table\n";
    let adds = format!("      - name: add\n        sql: add.sql\n{check}");
    let rebuilds = format!("{check}      - name: make_too\n        sql: make_too.sql\n");
    for inner in [adds, rebuilds] {
        let outer = protocol(&format!(
            "  - name: make\n    sql: make.sql\n  - name: export\n    sql: export.sql\n{}  - name: later\n    only_if: \"SELECT true\"\n    steps:\n{inner}",
            lake_write(2)
        ));
        let mut all = files.to_vec();
        all.push(("add.sql", "INSERT INTO t VALUES (3)"));
        let (code, stderr) = run_with(&outer, &all);
        assert_eq!(code, Some(1), "{stderr}");
        assert!(
            stderr.contains("step 'p' publishes before the error check 'c'"),
            "{stderr}"
        );
    }
}

#[test]
fn sql_that_publishes_from_a_list_is_refused_by_the_blocks_name() {
    let list = protocol(
        "  - name: b\n    for_each: { values: [a, b], key: k }\n    steps:\n      - name: s\n        sql: out.sql\n",
    );
    let (code, stderr) = run_with(
        &list,
        &[(
            "out.sql",
            "COPY (SELECT 1 AS n) TO 's3://bucket/{{k}}.parquet' (FORMAT parquet);",
        )],
    );
    assert_eq!(code, Some(1), "{stderr}");
    assert!(
        stderr.contains(
            "block 'b': 's' publishes, so it can't be inside a list or a block with a retry: put it after the block"
        ),
        "{stderr}"
    );
    // Reading the Protocol without running it refuses it in the same words.
    let refused = reading(
        &list,
        &[(
            "out.sql",
            "COPY (SELECT 1 AS n) TO 's3://bucket/{{k}}.parquet' (FORMAT parquet);",
        )],
    )
    .expect_err("a publish inside a list");
    assert!(
        refused.contains("block 'b': 's' publishes, so it can't be inside a list"),
        "{refused}"
    );
}

#[test]
fn a_child_path_inside_a_block_stays_inside_the_folder() {
    let parent =
        protocol("  - name: call\n    op: run_protocol@1\n    with: { protocol: ./child }\n");
    let step = "  - name: s\n    sql: ../outside.sql\n";
    for child in [outside(step), inside(step)] {
        let (code, stderr) = run_with(
            &parent,
            &[("child/arcform.yaml", &child), ("outside.sql", "SELECT 1")],
        );
        assert_eq!(code, Some(1), "{stderr}");
        assert!(
            stderr.contains(
                "step 's' uses path '../outside.sql', which leaves the child protocol's folder"
            ),
            "{stderr}"
        );
        assert!(!stderr.contains(NOT_BUILT), "{stderr}");
    }

    // What a block's condition reads is held to the folder as a step's SQL is.
    let asks = protocol(
        "  - name: gate\n    only_if: \"SELECT count(*) > 0 FROM read_csv('../outside.csv')\"\n    steps:\n      - name: s\n        command: \"true\"\n",
    );
    let (code, stderr) = run_with(
        &parent,
        &[("child/arcform.yaml", &asks), ("outside.csv", "n\n1\n")],
    );
    assert_eq!(code, Some(1), "{stderr}");
    assert!(
        stderr.contains(
            "step 'gate' accesses path '../outside.csv', which leaves the child protocol's folder"
        ),
        "{stderr}"
    );
    // A rooted path that looks like one of a list's files is still a path outside the folder.
    let rooted = protocol(
        "  - name: b\n    for_each: { values: [a, b], key: k }\n    steps:\n      - name: w\n        sql: w.sql\n  - name: gate\n    only_if: \"SELECT count(*) > 0 FROM read_csv('/build/x.csv')\"\n    steps:\n      - name: s\n        command: \"true\"\n",
    );
    let (code, stderr) = run_with(
        &parent,
        &[
            ("child/arcform.yaml", &rooted),
            (
                "child/w.sql",
                "COPY (SELECT 1 AS n) TO 'build/{{k}}.csv' (FORMAT csv);",
            ),
        ],
    );
    assert_eq!(code, Some(1), "{stderr}");
    assert!(
        stderr.contains("'/build/x.csv', which leaves the child protocol's folder"),
        "{stderr}"
    );
}

/// The README of the Protocol `manifest`, after `arc protocol readme --write`, and what
/// `arc protocol check` prints for it.
fn readme_and_check(manifest: &str) -> (String, String) {
    let dir = folder(&[("arcform.yaml", manifest), ("README.md", "# p\n")]);
    let (code, stdout, stderr) = arc(dir.path(), &["protocol", "readme", "--write", "."]);
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    let readme = std::fs::read_to_string(dir.path().join("README.md")).unwrap();
    let (code, stdout, stderr) = arc(dir.path(), &["protocol", "check", "."]);
    assert_eq!(code, Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    (readme, stdout)
}

#[test]
fn a_shell_step_inside_a_block_is_counted() {
    let step = "  - name: s\n    command: \"true\"\n  - name: t\n    command: \"true\"\n";
    let (readme, check) = readme_and_check(&inside(step));
    assert!(
        !readme.contains("runs no opaque `command:`/shell step"),
        "{readme}"
    );
    assert!(
        readme.contains("of which 2 run through an opaque `command:`/shell step: `s`, `t`."),
        "{readme}"
    );
    // The steps that run something are counted, and not the block that holds them.
    assert!(check.contains("(2 step(s))"), "{check}");
}

#[test]
fn a_list_isnt_known_before_the_run() {
    let manifest = protocol(
        "  - name: listed\n    sql: listed.sql\n  - name: company_files\n    only_if: \"SELECT count(*) > 0\n      FROM listed\"\n    for_each: { table: listed, key: ticker }\n    steps:\n      - name: s\n        sql: s.sql\n",
    );
    let (readme, check) = readme_and_check(&manifest);
    let list = "for each row of listed, read when the run reaches it";
    let condition = "only if: SELECT count(*) > 0 FROM listed, asked when the run reaches it";
    for said in [list, condition] {
        assert!(readme.contains(said), "expected `{said}`:\n{readme}");
        assert!(check.contains(said), "expected `{said}`:\n{check}");
    }
    assert!(check.contains("block 'company_files': "), "{check}");

    // A list typed in the Protocol is known, and says how long it is.
    let (readme, _) = readme_and_check(&COMPANIES.replace("SITE", "https://example.com"));
    assert!(readme.contains("for each of 3 values"), "{readme}");
}

/// arc's reading of the Protocol `manifest` beside `files`.
fn reading(
    manifest: &str,
    files: &[(&str, &str)],
) -> Result<arcform::spec::ProtocolReading, String> {
    let mut all = vec![("arcform.yaml", manifest)];
    all.extend_from_slice(files);
    let dir = folder(&all);
    arcform::spec::read_protocol(dir.path(), &arcform::spec::ReadOptions::default())
        .map_err(|e| e.to_string())
}

#[test]
fn each_thing_a_block_touches_has_one_maker() {
    let manifest = format!(
        "{}  - name: one_company\n    sql: one.sql\n",
        COMPANIES.replace("SITE", "https://example.com").replace(
            "  - name: all_companies",
            "      - name: read_company\n        sql: read.sql\n  - name: all_companies"
        )
    );
    let files = [
        ("all.sql", ALL_COMPANIES_SQL),
        (
            "read.sql",
            "CREATE OR REPLACE TABLE company AS SELECT * FROM read_csv('build/companies/{{ticker}}.csv')",
        ),
        (
            "one.sql",
            "CREATE OR REPLACE TABLE acme AS SELECT * FROM read_csv('build/companies/ACME.csv')",
        ),
    ];
    let read = reading(&manifest, &files).expect("the Protocol reads");
    let asset = |name: &str| {
        read.assets
            .iter()
            .find(|asset| asset.name == name)
            .unwrap_or_else(|| panic!("no asset {name} in {:?}", read.assets))
    };
    let reads = |step: &str| -> &Vec<String> {
        &read
            .steps
            .iter()
            .find(|s| s.name == step)
            .unwrap_or_else(|| panic!("no step {step}"))
            .reads
    };

    // The files a list writes are one asset, the pattern over every item, with one maker.
    let files_made = "build/companies/*.csv";
    assert_eq!(asset(files_made).kind, "file");
    assert_eq!(asset(files_made).created_by, ["fetch_company"]);
    assert!(asset(files_made).changed_by.is_empty());
    // A step of the list that reads its item's file, a step that reads them all, and a step
    // that reads one of them by name each read that asset.
    for step in ["read_company", "all_companies", "one_company"] {
        assert!(
            reads(step).iter().any(|name| name == files_made),
            "{step} reads {:?}",
            reads(step)
        );
    }
    // The block makes its items table, and reads nothing: its list is typed in the Protocol.
    assert_eq!(asset("company_files_items").kind, "table");
    assert_eq!(asset("company_files_items").created_by, ["company_files"]);
    assert!(reads("company_files").is_empty());
    for asset in &read.assets {
        assert!(
            !asset.name.contains("{{") && !asset.name.contains("arcitem"),
            "an asset is named with an item's place: {}",
            asset.name
        );
        assert_ne!(asset.name, "build/companies/acme.csv");
    }

    // A list and a condition read what they name, and a table made after the block that
    // reads it is out of order.
    let after = |setting: &str| {
        protocol(&format!(
            "  - name: b\n    {setting}\n    steps:\n      - name: s\n        sql: s.sql\n  - name: listed\n    sql: listed.sql\n"
        ))
    };
    let files = [
        ("s.sql", "CREATE OR REPLACE TABLE t AS SELECT 1 AS n"),
        (
            "listed.sql",
            "CREATE OR REPLACE TABLE listed AS SELECT 'ACME' AS ticker",
        ),
    ];
    for setting in [
        "for_each: { table: listed, key: ticker }",
        "only_if: \"SELECT count(*) > 0 FROM listed\"",
    ] {
        let refusal = reading(&after(setting), &files).expect_err("out of order");
        assert!(
            refusal.contains("'b'") && refusal.contains("listed"),
            "{setting}: {refusal}"
        );
    }
    let before = protocol(
        "  - name: listed\n    sql: listed.sql\n  - name: b\n    only_if: \"SELECT count(*) > 0 FROM listed\"\n    for_each: { table: listed, key: ticker }\n    steps:\n      - name: s\n        sql: s.sql\n",
    );
    let read = reading(&before, &files).expect("in order");
    let block = read.steps.iter().find(|s| s.name == "b").unwrap();
    assert_eq!(block.reads, ["listed"]);
    assert_eq!(block.creates, ["b_items"]);
}

#[test]
fn reading_a_protocol_lists_inner_steps_with_their_block() {
    use arcform::spec::StepKind;

    let manifest = protocol(
        "  - name: gate\n    only_if: \"SELECT true\"\n    steps:\n      - name: inner\n        sql: s.sql\n        depends_on: [build/in.csv]\n  - name: w\n    wait:\n      for: { sec: 1 }\n",
    );
    let read = reading(
        &manifest,
        &[("s.sql", "CREATE OR REPLACE TABLE t AS SELECT 1 AS n")],
    )
    .expect("the Protocol reads");
    let listed: Vec<(&str, StepKind, Option<&str>)> = read
        .steps
        .iter()
        .map(|step| (step.name.as_str(), step.kind, step.block.as_deref()))
        .collect();
    assert_eq!(
        listed,
        [
            ("gate", StepKind::Block, None),
            ("inner", StepKind::Sql, Some("gate")),
            ("w", StepKind::Wait, None),
        ]
    );
    // A step inside a block is read with its own entry of the file, not its neighbour's.
    let inner = &read.steps[1];
    assert_eq!(
        inner.depends_on,
        arcform::spec::Declared::Names(vec!["build/in.csv".to_string()])
    );
    assert_eq!(inner.creates, ["t"]);
}

#[test]
fn a_file_that_was_there_before_a_list_isnt_one_of_its_files() {
    // The list is read from a file beside the files it writes, which is not one of them
    // whoever reads it. A step before the list reading one of the files the list writes
    // is refused by dependency order; a step after it reads the pattern the list writes.
    let out_of_order = protocol(
        "  - name: seed\n    sql: seed.sql\n  - name: b\n    for_each: { file: build/companies/list.csv, key: ticker }\n    steps:\n      - name: write\n        sql: write.sql\n",
    );
    let manifest = protocol(
        "  - name: other\n    sql: other.sql\n  - name: b\n    for_each: { file: build/companies/list.csv, key: ticker }\n    steps:\n      - name: write\n        sql: write.sql\n  - name: after\n    sql: after.sql\n  - name: again\n    sql: again.sql\n",
    );
    let files = [
        (
            "again.sql",
            "CREATE OR REPLACE TABLE again AS SELECT * FROM read_csv('build/companies/list.csv')",
        ),
        (
            "seed.sql",
            "CREATE OR REPLACE TABLE seed AS SELECT * FROM read_csv('build/companies/ACME.csv')",
        ),
        (
            "other.sql",
            "CREATE OR REPLACE TABLE other AS SELECT * FROM read_json('build/companies/*.json')",
        ),
        (
            "write.sql",
            "COPY (SELECT 1 AS n) TO 'build/companies/{{ticker}}.csv' (FORMAT csv);",
        ),
        (
            "after.sql",
            "CREATE OR REPLACE TABLE one AS SELECT * FROM read_csv('build/companies/ACME.csv')",
        ),
    ];
    let err = reading(&out_of_order, &files)
        .expect_err("reading list output before block is out of order");
    assert!(err.contains("seed") && err.contains("write"), "{err}");

    let read = reading(&manifest, &files).expect("the Protocol reads");
    let reads = |step: &str| -> Vec<String> {
        read.steps
            .iter()
            .find(|s| s.name == step)
            .unwrap_or_else(|| panic!("no step {step}"))
            .reads
            .clone()
    };
    assert_eq!(reads("other"), ["build/companies/*.json"]);
    assert_eq!(reads("b"), ["build/companies/list.csv"]);
    assert_eq!(reads("after"), ["build/companies/*.csv"]);
    // A later step that reads the list's own file reads that file, not one the list made.
    assert_eq!(reads("again"), ["build/companies/list.csv"]);

    // A file one list writes and a later list is read from is the first list's file.
    let two = protocol(
        "  - name: a\n    for_each: { values: [emea, apac], key: region }\n    steps:\n      - name: write_list\n        sql: write_list.sql\n  - name: b\n    for_each: { file: ./build/lists/emea.csv, key: ticker }\n    steps:\n      - name: write\n        sql: write.sql\n",
    );
    let read = reading(
        &two,
        &[
            (
                "write_list.sql",
                "COPY (SELECT 'ACME' AS ticker) TO 'build/lists/{{region}}.csv' (FORMAT csv);",
            ),
            (
                "write.sql",
                "COPY (SELECT 1 AS n) TO 'build/companies/{{ticker}}.csv' (FORMAT csv);",
            ),
        ],
    )
    .expect("the Protocol reads");
    let b = read.steps.iter().find(|s| s.name == "b").unwrap();
    assert_eq!(b.reads, ["build/lists/*.csv"]);

    // When two lists write the same files, a step between them reads the first one's.
    let twice = protocol(
        "  - name: a\n    for_each: { values: [emea, apac], key: region }\n    steps:\n      - name: write_list\n        sql: write_list.sql\n  - name: between\n    sql: between.sql\n  - name: c\n    for_each: { values: [emea, apac], key: region }\n    steps:\n      - name: write_again\n        sql: write_list.sql\n",
    );
    let read = reading(
        &twice,
        &[
            (
                "write_list.sql",
                "COPY (SELECT 'ACME' AS ticker) TO 'build/lists/{{region}}.csv' (FORMAT csv);",
            ),
            (
                "between.sql",
                "CREATE OR REPLACE TABLE one AS SELECT * FROM read_csv('build/lists/emea.csv')",
            ),
        ],
    )
    .expect("the Protocol reads");
    let between = read.steps.iter().find(|s| s.name == "between").unwrap();
    assert_eq!(between.reads, ["build/lists/*.csv"]);
    // A list over another list's items table reads it by the name written, though SQL
    // would need the name quoted.
    let chained = protocol(
        "  - name: load-prices\n    for_each: { values: [a, b], key: k }\n    steps:\n      - name: first\n        command: \"true\"\n  - name: again\n    for_each: { table: load-prices_items, key: k }\n    steps:\n      - name: second\n        command: \"true\"\n",
    );
    let read = reading(&chained, &[]).expect("the Protocol reads");
    let again = read.steps.iter().find(|s| s.name == "again").unwrap();
    assert_eq!(again.reads, ["load-prices_items"]);
    assert!(read.warnings.is_empty(), "{:?}", read.warnings);

    // So does one whose name starts with a digit.
    let read =
        reading(&chained.replace("load-prices", "2024_load"), &[]).expect("the Protocol reads");
    let again = read.steps.iter().find(|s| s.name == "again").unwrap();
    assert_eq!(again.reads, ["2024_load_items"]);
    assert!(read.warnings.is_empty(), "{:?}", read.warnings);
}
