//! End-to-end coverage for `describe_write`, driven through the real `arc` binary.
//!
//! The dictionary and schema tests run the real `finetype` and its DuckDB extension, and
//! skip where they are missing unless CI promised them (see `common`). The lineage tests
//! need neither, and run with a `finetype` that does not exist.

use std::path::Path;
use std::process::{Command, Output};

use serde_json::Value;

use crate::common;

fn arc(dir: &Path, args: &[&str], finetype: Option<&str>) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_arc"));
    command.current_dir(dir).args(args);
    if let Some(bin) = finetype {
        command.env("FINETYPE_BIN", bin);
    }
    command.output().expect("spawn arc")
}

fn ok(out: Output) -> (String, String) {
    let text = |bytes| String::from_utf8(bytes).unwrap();
    let (stdout, stderr) = (text(out.stdout), text(out.stderr));
    assert!(out.status.success(), "stdout:\n{stdout}\nstderr:\n{stderr}");
    (stdout, stderr)
}

fn json_file(path: &Path) -> Value {
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

/// 1,000 contacts, one of whose addresses, far down the table, is not an email address.
const CONTACTS: &str = "CREATE OR REPLACE TABLE contacts AS SELECT i AS id,
  CASE WHEN i = 950 THEN 'not an address' ELSE 'user' || i || '@example.com' END AS email,
  DATE '2024-01-01' + (i % 300)::INTEGER AS joined, 'x' AS flag
  FROM range(1000) r(i);
COMMENT ON COLUMN contacts.joined IS 'When they signed up.';
";

fn protocol(with: &str) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("contacts.sql"), CONTACTS).unwrap();
    std::fs::write(dir.path().join("arcform.yaml"), manifest(with)).unwrap();
    dir
}

fn manifest(with: &str) -> String {
    format!(
        "name: people\nengine: duckdb\ndb: people.duckdb\nsteps:\n  - name: load\n    \
         sql: contacts.sql\n  - name: describe\n    op: describe_write@1\n    with: {with}\n"
    )
}

#[test]
fn a_table_passes_the_schema_written_for_it_and_its_dictionary_describes_it() {
    if !common::finetype_cli_present() || !common::finetype_extension_present() {
        return;
    }
    let dir = protocol(
        "{input: contacts, dictionary: docs/contacts.json, schema: schemas/contacts.json, \
         descriptions: {id: Our own number.}}",
    );
    let (_, said) = ok(arc(dir.path(), &["run"], None));
    assert!(said.contains("1 of 1000 values in email"), "{said}");

    let schema = json_file(&dir.path().join("schemas/contacts.json"));
    let email = &schema["properties"]["email"];
    assert_eq!(schema["$id"], "finetype://contacts");
    assert_eq!(email["x-arc-rules-dropped"]["rejected_rows"], 1);
    assert!(email.get("pattern").is_none(), "{email}");
    assert!(
        schema["properties"]["joined"].get("pattern").is_some(),
        "a column that keeps its rules has them: {schema}"
    );
    let (report, _) = ok(arc(
        dir.path(),
        &[
            "table",
            "validate",
            "contacts",
            "--schema",
            "schemas/contacts.json",
        ],
        None,
    ));
    let report: Value = serde_json::from_str(&report).unwrap();
    assert_eq!(report["valid"], true, "{report}");
    assert!(
        report["columns"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c["total"] == 1000),
        "{report}"
    );

    let dictionary = json_file(&dir.path().join("docs/contacts.json"));
    let columns = dictionary["columns"].as_array().unwrap();
    let held: Vec<(&str, &str)> = columns
        .iter()
        .map(|c| {
            (
                c["name"].as_str().unwrap(),
                c["storage_type"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        held,
        [
            ("id", "BIGINT"),
            ("email", "VARCHAR"),
            ("joined", "DATE"),
            ("flag", "VARCHAR")
        ]
    );
    assert_eq!(columns[1]["finetype_label"], "identity.person.email");
    assert_eq!(columns[0]["description"], "Our own number.");
    assert_eq!(columns[2]["description"], "When they signed up.");
    let from_finetype = columns[1]["description"].as_str().unwrap();
    assert!(
        from_finetype.to_lowercase().contains("email"),
        "{from_finetype}"
    );
}

#[test]
fn an_empty_table_has_a_dictionary_and_no_schema() {
    if !common::finetype_cli_present() {
        return;
    }
    let dir = protocol("{input: contacts, dictionary: d.csv}");
    let sql = "CREATE OR REPLACE TABLE contacts (a VARCHAR, b DECIMAL(9, 2));";
    std::fs::write(dir.path().join("contacts.sql"), sql).unwrap();
    ok(arc(dir.path(), &["run"], None));
    assert_eq!(
        std::fs::read_to_string(dir.path().join("d.csv")).unwrap(),
        "name,storage_type,finetype_label,description\na,VARCHAR,,\nb,\"DECIMAL(9,2)\",,\n"
    );

    let with = "{input: contacts, dictionary: e.csv, schema: s.json}";
    std::fs::write(dir.path().join("arcform.yaml"), manifest(with)).unwrap();
    let out = arc(dir.path(), &["run"], None);
    assert!(!out.status.success());
    let said = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(said.contains("no rows to infer a schema from"), "{said}");
    assert!(
        !dir.path().join("e.csv").exists(),
        "a failed step writes nothing"
    );
}

// A failure outside FineType's own command is still the step's failure: it is retried, and
// the failure hook is told which step failed and with what code.
#[test]
fn a_schema_that_cannot_be_checked_fails_as_the_step() {
    if !common::finetype_cli_present() {
        return;
    }
    let dir = protocol("{input: contacts, schema: contacts.json}");
    let mut spec = manifest("{input: contacts, schema: contacts.json}");
    spec.push_str(
        "    retry: {max_attempts: 2, backoff_sec: 0.01}\nhooks:\n  on_failure:\n    name: alert\n    \
         command: echo \"$ARC_FAILED_STEP $ARC_EXIT_CODE\" > failed.txt\n",
    );
    std::fs::write(dir.path().join("arcform.yaml"), spec).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_arc"))
        .current_dir(dir.path())
        .arg("run")
        .env(
            "FINETYPE_DUCKDB_EXT",
            "/nonexistent/finetype.duckdb_extension",
        )
        .output()
        .expect("spawn arc");
    assert!(!out.status.success());
    let said = String::from_utf8(out.stderr).unwrap();
    assert!(said.contains("describe_write: "), "{said}");
    let told = std::fs::read_to_string(dir.path().join("failed.txt")).unwrap();
    assert_eq!(told.trim(), "describe 1", "{said}");
    assert!(!dir.path().join("contacts.json").exists());
}

#[test]
fn a_description_of_no_column_is_refused() {
    if !common::finetype_cli_present() {
        return;
    }
    let dir = protocol("{input: contacts, dictionary: d.csv, descriptions: {emial: x}}");
    let out = arc(dir.path(), &["run"], None);
    assert!(!out.status.success());
    let said = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(said.contains("names emial"), "{said}");
    assert!(said.contains("id, email, joined, flag"), "{said}");
}

/// The lineage file says what `arc protocol read` says, before and after another step
/// joins the Protocol, and an unchanged Protocol does not write it again.
#[test]
fn lineage_matches_protocol_read_and_follows_the_protocol() {
    const NONE: Option<&str> = Some("/no/such/finetype");
    let dir = protocol("{lineage: docs/lineage.json}");
    let matches = || {
        let (read, _) = ok(arc(dir.path(), &["protocol", "read", "--json"], NONE));
        let read: Value = serde_json::from_str(&read).unwrap();
        let written = json_file(&dir.path().join("docs/lineage.json"));
        assert_eq!(written["protocol"], read["name"]);
        assert_eq!(written["assets"], read["assets"]);
        assert_eq!(written["warnings"], read["warnings"]);
        let steps = written["steps"].as_array().unwrap();
        assert_eq!(steps.len(), read["steps"].as_array().unwrap().len());
        for (step, read) in steps.iter().zip(read["steps"].as_array().unwrap()) {
            for key in ["name", "kind", "reads", "creates", "changes"] {
                assert_eq!(step[key], read[key], "{key}");
            }
            // `protocol read` leaves an empty list of sources out.
            assert_eq!(step["sources"].as_array().unwrap().len(), 0);
            assert!(read.get("sources").is_none());
        }
        written
    };
    ok(arc(dir.path(), &["run"], NONE));
    let first = matches();
    assert_eq!(first["steps"][0]["creates"][0], "contacts");
    let (again, _) = ok(arc(dir.path(), &["run"], NONE));
    assert_ne!(common::step_outcome(&again, "describe"), "ran");

    std::fs::write(
        dir.path().join("export.sql"),
        "COPY contacts TO 'contacts.csv';",
    )
    .unwrap();
    std::fs::write(
        dir.path().join("init.sql"),
        "CREATE OR REPLACE TABLE seed AS SELECT 1 AS n;",
    )
    .unwrap();
    let longer = manifest("{lineage: docs/lineage.json}")
        + "  - name: export\n    sql: export.sql\n\
           hooks:\n  on_init:\n    name: setup\n    sql: init.sql\n";
    std::fs::write(dir.path().join("arcform.yaml"), longer).unwrap();
    let (third, _) = ok(arc(dir.path(), &["run"], NONE));
    assert_eq!(common::step_outcome(&third, "describe"), "ran");
    let second = matches();
    assert_eq!(second["steps"][0]["creates"][0], "seed");
    assert_eq!(second["steps"][3]["reads"][0], "contacts");
    assert_eq!(second["steps"][3]["creates"][0], "contacts.csv");

    // Editing a SQL hook's file makes `describe` stale so lineage.json stays in step.
    let (fourth, _) = ok(arc(dir.path(), &["run"], NONE));
    assert_ne!(common::step_outcome(&fourth, "describe"), "ran");
    std::fs::write(
        dir.path().join("init.sql"),
        "CREATE OR REPLACE TABLE renamed_seed AS SELECT 1 AS n;",
    )
    .unwrap();
    let (fifth, _) = ok(arc(dir.path(), &["run"], NONE));
    assert_eq!(common::step_outcome(&fifth, "describe"), "ran");
    let third_lineage = matches();
    assert_eq!(third_lineage["steps"][0]["creates"][0], "renamed_seed");
}

#[cfg(unix)]
#[test]
fn a_link_cannot_carry_a_file_out_of_the_protocol() {
    let outside = tempfile::tempdir().unwrap();
    let dir = protocol("{lineage: docs/lineage.json}");
    std::os::unix::fs::symlink(outside.path(), dir.path().join("docs")).unwrap();
    let out = arc(dir.path(), &["run"], None);
    assert!(!out.status.success());
    let said = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(said.contains("outside the Protocol folder"), "{said}");
    assert_eq!(std::fs::read_dir(outside.path()).unwrap().count(), 0);
}

#[test]
fn a_dictionary_reads_set_column_metadata_comments_and_falls_back_when_description_is_absent() {
    if !common::finetype_cli_present() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("arcform.yaml"),
        "name: orders_doc\nengine: duckdb\ndb: orders.duckdb\nsteps:\n  - name: raw\n    \
         sql: raw.sql\n",
    )
    .unwrap();
    std::fs::write(
        dir.path().join("raw.sql"),
        "CREATE OR REPLACE TABLE raw AS SELECT \
         i AS id, \
         (i * 10.50)::DOUBLE AS amount, \
         'user' || i || '@example.com' AS email, \
         'note ' || i AS note \
         FROM range(25) r(i);\n",
    )
    .unwrap();

    // Record a real `set-column-metadata` step setting both a described column and a
    // metadata-only column (no `description`), plus an extra plain-text column comment.
    let columns_arg = r#"columns=[{"column":"amount","description":"Order total","role":"measure","unit":"USD"},{"column":"email","role":"identifier"},{"column":"id","description":"Raw id","role":"identifier"}]"#;
    ok(arc(
        dir.path(),
        &[
            "operation",
            "record",
            "set-column-metadata",
            "--name",
            "annotated",
            "--on",
            "raw",
            "--arg",
            columns_arg,
        ],
        None,
    ));

    let mut spec = std::fs::read_to_string(dir.path().join("arcform.yaml")).unwrap();
    std::fs::write(
        dir.path().join("note_comment.sql"),
        "COMMENT ON COLUMN annotated.note IS 'Plain text note.';\n",
    )
    .unwrap();
    spec.push_str(
        "  - name: comment_note\n    sql: note_comment.sql\n  \
         - name: describe\n    op: describe_write@1\n    \
         with: {input: annotated, dictionary: docs/annotated.json, \
         descriptions: {id: Step description wins.}}\n",
    );
    std::fs::write(dir.path().join("arcform.yaml"), spec).unwrap();

    ok(arc(dir.path(), &["run"], None));

    let dictionary = json_file(&dir.path().join("docs/annotated.json"));
    let columns = dictionary["columns"].as_array().unwrap();
    let desc = |name: &str| {
        columns.iter().find(|c| c["name"] == name).unwrap()["description"]
            .as_str()
            .unwrap()
    };

    assert_eq!(desc("id"), "Step description wins.");
    assert_eq!(desc("amount"), "Order total");
    assert_eq!(desc("note"), "Plain text note.");
    let email_desc = desc("email");
    assert!(
        !email_desc.starts_with('{') && email_desc.to_lowercase().contains("email"),
        "JSON metadata without description must fall back to FineType, got: {email_desc}"
    );
}

#[test]
fn editing_a_comment_only_sql_step_reruns_describe_write_dictionary() {
    const NONE: Option<&str> = Some("/no/such/finetype");
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("load.sql"),
        "CREATE OR REPLACE TABLE contacts (id BIGINT, joined DATE);\n",
    )
    .unwrap();
    std::fs::write(
        dir.path().join("annotate.sql"),
        "COMMENT ON COLUMN contacts.joined IS 'When they signed up.';\n",
    )
    .unwrap();
    std::fs::write(
        dir.path().join("other.sql"),
        "CREATE OR REPLACE TABLE other AS SELECT 1 AS n;\n",
    )
    .unwrap();
    std::fs::write(
        dir.path().join("arcform.yaml"),
        "name: people\nengine: duckdb\ndb: people.duckdb\nsteps:\n  \
         - name: load\n    sql: load.sql\n  \
         - name: annotate\n    sql: annotate.sql\n  \
         - name: describe\n    op: describe_write@1\n    \
         with: {input: contacts, dictionary: docs/contacts.json}\n  \
         - name: other\n    sql: other.sql\n",
    )
    .unwrap();

    ok(arc(dir.path(), &["run"], NONE));
    let read_joined_desc = || {
        let dictionary = json_file(&dir.path().join("docs/contacts.json"));
        dictionary["columns"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["name"] == "joined")
            .unwrap()["description"]
            .as_str()
            .map(str::to_string)
    };
    assert_eq!(read_joined_desc().as_deref(), Some("When they signed up."));

    // Unchanged rerun skips `describe`.
    let (second, _) = ok(arc(dir.path(), &["run"], NONE));
    assert_ne!(common::step_outcome(&second, "describe"), "ran");

    // Editing the comment-only SQL step reruns both `annotate` and `describe` and
    // updates the dictionary.
    std::fs::write(
        dir.path().join("annotate.sql"),
        "COMMENT ON COLUMN contacts.joined IS '{\"description\":\"Date the contact joined.\",\"role\":\"dimension\"}';\n",
    )
    .unwrap();
    let (third, _) = ok(arc(dir.path(), &["run"], NONE));
    assert_eq!(common::step_outcome(&third, "annotate"), "ran");
    assert_eq!(common::step_outcome(&third, "describe"), "ran");
    assert_eq!(
        read_joined_desc().as_deref(),
        Some("Date the contact joined.")
    );

    // Editing an unrelated SQL step without `COMMENT ON` does not rerun `describe`.
    std::fs::write(
        dir.path().join("other.sql"),
        "CREATE OR REPLACE TABLE other AS SELECT 2 AS n;\n",
    )
    .unwrap();
    let (fourth, _) = ok(arc(dir.path(), &["run"], NONE));
    assert_eq!(common::step_outcome(&fourth, "other"), "ran");
    assert_ne!(common::step_outcome(&fourth, "describe"), "ran");
}
