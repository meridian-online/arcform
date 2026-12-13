//! End-to-end tests for `arc protocol check`, `arc protocol readme`, and load-time
//! refusal of manifests declaring one file from two steps.
//!
//! Every check is proven able to fail: each refusal case mutates a passing baseline
//! by one change and asserts both the exit status (1 for disagreement/refusal, 2 for
//! walk/input fault) and the reported message.

use std::fs;
use std::path::Path;
use std::process::Command;

use arcform::spec::Manifest;
use sha2::{Digest, Sha256};

const ARC: &str = env!("CARGO_BIN_EXE_arc");

const OPEN_MARKER: &str = "<!-- protocol-steps: generated from arcform.yaml by arc protocol readme - do not edit this block by hand -->";
const CLOSE_MARKER: &str = "<!-- /protocol-steps -->";

fn plain_manifest(name: &str) -> String {
    format!(
        "name: {name}\nengine: duckdb\ndb: build/{name}.db\nsteps:\n  - name: model\n    sql: models/model.sql\n"
    )
}

const FETCHES_MANIFEST: &str = "\
name: fetches
steps:
  - name: fetch
    op: http_fetch@1
    with:
      url: https://example.invalid/data.json
      out: build/data.json
  - name: model
    sql: models/model.sql
    depends_on: [fetch]
";

const ALL_OPS_MANIFEST: &str = "\
# A manifest whose comments mention `command:` on purpose.
name: alpha
engine: duckdb
steps:
  - name: fetch_alpha
    op: http_fetch@1
    with:
      url: https://example.invalid/alpha.parquet
      out: build/alpha.parquet
  - name: load
    sql: models/load.sql
  # This step replaced a `command:` step, and this comment says so.
  - name: describe
    op: datapackage_describe@1
    with:
      parquet: build/alpha.parquet
      overrides: overrides.json
      out: datapackage.json
";

struct Run {
    code: i32,
    stdout: String,
    stderr: String,
}

fn run_arc(args: &[&str], cwd: &Path) -> Run {
    let out = Command::new(ARC)
        .args(args)
        .current_dir(cwd)
        .output()
        .expect("spawn arc");
    Run {
        code: out.status.code().expect("arc exited normally"),
        stdout: String::from_utf8(out.stdout).unwrap(),
        stderr: String::from_utf8(out.stderr).unwrap(),
    }
}

fn write_manifest(root: &Path, rel_dir: &str, yaml: &str) {
    let dir = root.join(rel_dir);
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("arcform.yaml"), yaml).unwrap();
}

fn write_protocol_with_readme(root: &Path, rel_dir: &str, yaml: &str, readme: &str) {
    write_manifest(root, rel_dir, yaml);
    fs::write(root.join(rel_dir).join("README.md"), readme).unwrap();
}

fn build_census(root: &Path) {
    for i in 1..=4 {
        write_manifest(
            root,
            &format!("datasets/d{i}"),
            &plain_manifest(&format!("d{i}")),
        );
    }
    write_manifest(root, "examples/e1", FETCHES_MANIFEST);
    for i in 2..=11 {
        write_manifest(
            root,
            &format!("examples/e{i}"),
            &plain_manifest(&format!("e{i}")),
        );
    }
}

fn fingerprint(command: &str) -> String {
    let hex = format!("{:x}", Sha256::digest(command.as_bytes()));
    format!("`command:` (shell, sha256 `{}`)", &hex[..12])
}

// ----------------------------------------------------------------- arc protocol check

#[test]
fn protocol_check_accepts_census_with_floors_and_skips_nested_and_hidden() {
    let tmp = tempfile::tempdir().unwrap();
    build_census(tmp.path());
    // A nested scratch manifest under a Protocol's build/ must be ignored.
    write_manifest(
        tmp.path(),
        "datasets/d1/build/scratch",
        "not: valid: yaml: [",
    );
    // A hidden directory under datasets/ must be ignored.
    write_manifest(tmp.path(), "datasets/.hidden", "not: valid: yaml: [");

    let run = run_arc(
        &[
            "protocol",
            "check",
            "--floor",
            "datasets=4",
            "--floor",
            "examples=11",
            "--min",
            "15",
        ],
        tmp.path(),
    );
    assert_eq!(
        run.code, 0,
        "stdout:\n{}\nstderr:\n{}",
        run.stdout, run.stderr
    );
    assert!(
        run.stdout.contains(
            "protocol check: 15 of 15 manifest(s) loaded, 0 refused; \
             datasets 4 (floor 4), examples 11 (floor 11); min 15"
        ),
        "{}",
        run.stdout
    );
    assert!(
        run.stdout
            .contains("loaded  examples/e1/arcform.yaml (2 step(s))"),
        "{}",
        run.stdout
    );
    assert!(run.stderr.is_empty(), "{}", run.stderr);
    // Passing overlapping dirs deduplicates manifests rather than loading twice.
    let dedup = run_arc(
        &["protocol", "check", "datasets", "datasets/d1"],
        tmp.path(),
    );
    assert_eq!(dedup.code, 0, "{}", dedup.stderr);
    assert!(
        dedup
            .stdout
            .contains("protocol check: 4 of 4 manifest(s) loaded, 0 refused"),
        "{}",
        dedup.stdout
    );
    // Passing the same directory both positionally and as --floor merges the floor.
    let merged_floor = run_arc(
        &["protocol", "check", "datasets", "--floor", "datasets=4"],
        tmp.path(),
    );
    assert_eq!(merged_floor.code, 0, "{}", merged_floor.stderr);
    assert!(
        merged_floor
            .stdout
            .contains("protocol check: 4 of 4 manifest(s) loaded, 0 refused; datasets 4 (floor 4)"),
        "{}",
        merged_floor.stdout
    );
}

#[test]
fn protocol_check_defaults_to_current_directory() {
    let tmp = tempfile::tempdir().unwrap();
    write_manifest(tmp.path(), ".", &plain_manifest("solo"));
    let run = run_arc(&["protocol", "check"], tmp.path());
    assert_eq!(run.code, 0, "{}", run.stderr);
    assert!(
        run.stdout
            .contains("protocol check: 1 of 1 manifest(s) loaded, 0 refused"),
        "{}",
        run.stdout
    );
}

#[test]
fn protocol_check_refuses_bad_precondition_operator_and_two_writers_with_loader_messages() {
    let tmp = tempfile::tempdir().unwrap();
    build_census(tmp.path());

    let bad_precond = format!(
        "{}    preconditions:\n      - not_a_real_precondition: true\n",
        plain_manifest("d2")
    );
    let expected_precond = Manifest::from_yaml_str(&bad_precond)
        .expect_err("loader refuses unknown precondition")
        .to_string();
    write_manifest(tmp.path(), "datasets/d2", &bad_precond);

    let bad_op = "\
name: e3
steps:
  - name: export
    op: parquet_export@9
    with:
      input: t
      dest: build/t.parquet
";
    let expected_op = Manifest::from_yaml_str(bad_op)
        .expect_err("loader refuses parquet_export@9")
        .to_string();
    write_manifest(tmp.path(), "examples/e3", bad_op);

    let two_writers = "\
name: d3
steps:
  - name: export
    op: parquet_export@1
    with:
      input: t
      dest: build/x.parquet
  - name: stamp
    command: echo stamp
    produces: [build/x.parquet]
";
    let expected_two_writers = Manifest::from_yaml_str(two_writers)
        .expect_err("loader refuses two writers")
        .to_string();
    write_manifest(tmp.path(), "datasets/d3", two_writers);

    let run = run_arc(
        &[
            "protocol",
            "check",
            "--floor",
            "datasets=4",
            "--floor",
            "examples=11",
        ],
        tmp.path(),
    );
    assert_eq!(
        run.code, 1,
        "stdout:\n{}\nstderr:\n{}",
        run.stdout, run.stderr
    );
    assert!(
        run.stderr.contains(&format!(
            "REFUSED datasets/d2/arcform.yaml: {expected_precond}"
        )),
        "{}",
        run.stderr
    );
    assert!(
        run.stderr
            .contains(&format!("REFUSED examples/e3/arcform.yaml: {expected_op}")),
        "{}",
        run.stderr
    );
    assert!(
        run.stderr.contains(&format!(
            "REFUSED datasets/d3/arcform.yaml: {expected_two_writers}"
        )),
        "{}",
        run.stderr
    );
    assert!(
        run.stdout
            .contains("protocol check: 12 of 15 manifest(s) loaded, 3 refused"),
        "{}",
        run.stdout
    );
}

#[test]
fn protocol_check_refuses_missing_empty_or_under_floor_walks_with_exit_2() {
    let tmp = tempfile::tempdir().unwrap();
    build_census(tmp.path());

    // Missing directory.
    let missing = run_arc(&["protocol", "check", "absent"], tmp.path());
    assert_eq!(missing.code, 2, "{}", missing.stderr);
    assert!(
        missing.stderr.contains("walk refused") && missing.stderr.contains("is not a directory"),
        "{}",
        missing.stderr
    );

    // Empty directory.
    fs::create_dir_all(tmp.path().join("empty")).unwrap();
    let empty = run_arc(&["protocol", "check", "empty"], tmp.path());
    assert_eq!(empty.code, 2, "{}", empty.stderr);
    assert!(
        empty.stderr.contains("holds 0 arcform.yaml"),
        "{}",
        empty.stderr
    );

    // Subtree under its floor even when total meets --min.
    fs::remove_dir_all(tmp.path().join("datasets/d4")).unwrap();
    write_manifest(tmp.path(), "examples/e12", &plain_manifest("e12"));
    let under_subtree = run_arc(
        &[
            "protocol",
            "check",
            "--floor",
            "datasets=4",
            "--floor",
            "examples=11",
            "--min",
            "15",
        ],
        tmp.path(),
    );
    assert_eq!(under_subtree.code, 2, "{}", under_subtree.stderr);
    assert!(
        under_subtree
            .stderr
            .contains("datasets holds 3 arcform.yaml file(s), floor is 4"),
        "{}",
        under_subtree.stderr
    );

    // Total below --min.
    let under_total = run_arc(&["protocol", "check", "datasets", "--min", "5"], tmp.path());
    assert_eq!(under_total.code, 2, "{}", under_total.stderr);
    assert!(
        under_total
            .stderr
            .contains("3 arcform.yaml file(s) found, minimum is 5"),
        "{}",
        under_total.stderr
    );

    // Duplicate --floor and --min 0.
    let dup = run_arc(
        &[
            "protocol",
            "check",
            "datasets",
            "--floor",
            "datasets=1",
            "--floor",
            "datasets=2",
        ],
        tmp.path(),
    );
    assert_eq!(dup.code, 2, "{}", dup.stderr);
    assert!(dup.stderr.contains("duplicate --floor"), "{}", dup.stderr);

    let zero_min = run_arc(&["protocol", "check", "datasets", "--min", "0"], tmp.path());
    assert_eq!(zero_min.code, 2, "{}", zero_min.stderr);
    assert!(
        zero_min.stderr.contains("--min must be at least 1"),
        "{}",
        zero_min.stderr
    );
}

#[cfg(unix)]
#[test]
fn protocol_check_does_not_follow_symlinked_directories() {
    use std::os::unix::fs::symlink;

    let tmp = tempfile::tempdir().unwrap();
    write_manifest(tmp.path(), "tree/p1", &plain_manifest("p1"));
    // A cycle symlink back to the root must not loop or duplicate.
    symlink(tmp.path().join("tree"), tmp.path().join("tree/loop")).unwrap();

    let run = run_arc(&["protocol", "check", "tree"], tmp.path());
    assert_eq!(run.code, 0, "{}", run.stderr);
    assert!(
        run.stdout
            .contains("protocol check: 1 of 1 manifest(s) loaded, 0 refused"),
        "{}",
        run.stdout
    );
}

// ---------------------------------------------------------------- arc protocol readme

#[test]
fn protocol_readme_write_check_and_idempotence() {
    let tmp = tempfile::tempdir().unwrap();
    write_protocol_with_readme(
        tmp.path(),
        "datasets/alpha",
        ALL_OPS_MANIFEST,
        "# alpha\n\nProse a human wrote.\n",
    );

    // Without a block, check refuses with exit 2 and points to --write.
    let missing_block = run_arc(&["protocol", "readme", "datasets"], tmp.path());
    assert_eq!(missing_block.code, 2, "{}", missing_block.stderr);
    assert!(
        missing_block.stderr.contains("arc protocol readme --write"),
        "{}",
        missing_block.stderr
    );
    assert!(
        missing_block
            .stdout
            .contains("protocol readme: examined 0 manifest(s) of 1 found"),
        "{}",
        missing_block.stdout
    );

    // --write creates the block under ## The step list.
    let wrote = run_arc(&["protocol", "readme", "--write", "datasets"], tmp.path());
    assert_eq!(
        wrote.code, 0,
        "stdout:\n{}\nstderr:\n{}",
        wrote.stdout, wrote.stderr
    );
    assert!(
        wrote.stdout.contains("rewrote 1 block(s)"),
        "{}",
        wrote.stdout
    );
    let readme_after = fs::read_to_string(tmp.path().join("datasets/alpha/README.md")).unwrap();
    assert!(
        readme_after.contains("## The step list\n\n"),
        "{readme_after}"
    );
    assert!(readme_after.contains(OPEN_MARKER), "{readme_after}");
    assert!(readme_after.contains(CLOSE_MARKER), "{readme_after}");
    // Comments containing `command:` must NOT produce a shell-step claim.
    assert!(
        readme_after.contains("This Protocol runs no opaque `command:`/shell step."),
        "{readme_after}"
    );
    assert!(!readme_after.contains("(shell"), "{readme_after}");

    // Check now passes, and a second --write is a byte-for-byte no-op.
    let check = run_arc(&["protocol", "readme", "datasets"], tmp.path());
    assert_eq!(
        check.code, 0,
        "stdout:\n{}\nstderr:\n{}",
        check.stdout, check.stderr
    );
    assert!(
        check
            .stdout
            .contains("protocol readme: examined 1 manifest(s) of 1 found"),
        "{}",
        check.stdout
    );

    let rewrite = run_arc(&["protocol", "readme", "--write", "datasets"], tmp.path());
    assert_eq!(rewrite.code, 0, "{}", rewrite.stderr);
    assert!(
        rewrite
            .stdout
            .contains("every block was already what the manifest declares"),
        "{}",
        rewrite.stdout
    );
    assert_eq!(
        fs::read_to_string(tmp.path().join("datasets/alpha/README.md")).unwrap(),
        readme_after
    );
}

#[test]
fn protocol_readme_migrates_legacy_marker_in_place() {
    let tmp = tempfile::tempdir().unwrap();
    let legacy = "\
# alpha

<!-- protocol-steps: generated from arcform.yaml by scripts/check_protocol_readme.py — do not edit this block by hand -->

stale body

<!-- /protocol-steps -->

Footer prose.
";
    write_protocol_with_readme(tmp.path(), "alpha", ALL_OPS_MANIFEST, legacy);

    // Check mode finds the legacy block and reports disagreement (exit 1).
    let check = run_arc(&["protocol", "readme", "alpha"], tmp.path());
    assert_eq!(
        check.code, 1,
        "stdout:\n{}\nstderr:\n{}",
        check.stdout, check.stderr
    );
    assert!(check.stderr.contains("-stale body"), "{}", check.stderr);

    // --write replaces the legacy block in place and preserves Footer prose.
    let wrote = run_arc(&["protocol", "readme", "--write", "alpha"], tmp.path());
    assert_eq!(wrote.code, 0, "{}", wrote.stderr);
    let after = fs::read_to_string(tmp.path().join("alpha/README.md")).unwrap();
    assert_eq!(after.matches("<!-- protocol-steps").count(), 1, "{after}");
    assert!(after.contains(OPEN_MARKER), "{after}");
    assert!(after.contains("Footer prose.\n"), "{after}");

    let pass = run_arc(&["protocol", "readme", "alpha"], tmp.path());
    assert_eq!(pass.code, 0, "{}", pass.stderr);
}

#[test]
fn protocol_readme_break_tests_catch_rename_add_remove_kind_and_command_edits() {
    let tmp = tempfile::tempdir().unwrap();
    write_protocol_with_readme(tmp.path(), "datasets/alpha", ALL_OPS_MANIFEST, "# alpha\n");
    assert_eq!(
        run_arc(&["protocol", "readme", "--write", "datasets"], tmp.path()).code,
        0
    );

    // 1. Renamed step.
    fs::write(
        tmp.path().join("datasets/alpha/arcform.yaml"),
        ALL_OPS_MANIFEST.replace("name: fetch_alpha", "name: pull_alpha"),
    )
    .unwrap();
    let renamed = run_arc(&["protocol", "readme", "datasets"], tmp.path());
    assert_eq!(renamed.code, 1, "{}", renamed.stderr);
    assert!(
        renamed.stderr.contains("-| 1 | `fetch_alpha` |"),
        "{}",
        renamed.stderr
    );
    assert!(
        renamed.stderr.contains("+| 1 | `pull_alpha` |"),
        "{}",
        renamed.stderr
    );

    // 2. Added step.
    fs::write(
        tmp.path().join("datasets/alpha/arcform.yaml"),
        format!(
            "{ALL_OPS_MANIFEST}  - name: validate\n    op: finetype_validate@1\n    with:\n      parquet: build/alpha.parquet\n      schema: schema.json\n"
        ),
    )
    .unwrap();
    let added = run_arc(&["protocol", "readme", "datasets"], tmp.path());
    assert_eq!(added.code, 1, "{}", added.stderr);
    assert!(
        added
            .stderr
            .contains("+| 4 | `validate` | `op: finetype_validate@1` |"),
        "{}",
        added.stderr
    );
    assert!(
        added.stderr.contains("-All 3 steps are"),
        "{}",
        added.stderr
    );
    assert!(
        added.stderr.contains("+All 4 steps are"),
        "{}",
        added.stderr
    );

    // 3. Removed step.
    let trimmed = &ALL_OPS_MANIFEST[..ALL_OPS_MANIFEST.find("  - name: load").unwrap()];
    fs::write(tmp.path().join("datasets/alpha/arcform.yaml"), trimmed).unwrap();
    let removed = run_arc(&["protocol", "readme", "datasets"], tmp.path());
    assert_eq!(removed.code, 1, "{}", removed.stderr);
    assert!(
        removed.stderr.contains("-| 2 | `load` |"),
        "{}",
        removed.stderr
    );

    // 4. Op turned into shell step -> sentence names the new shell step + fingerprint.
    let shelled = ALL_OPS_MANIFEST.replace(
        "  - name: describe\n    op: datapackage_describe@1\n    with:\n      parquet: build/alpha.parquet\n      overrides: overrides.json\n      out: datapackage.json\n",
        "  - name: describe\n    command: \"python3 describe.py\"\n",
    );
    fs::write(tmp.path().join("datasets/alpha/arcform.yaml"), &shelled).unwrap();
    let to_shell = run_arc(&["protocol", "readme", "datasets"], tmp.path());
    assert_eq!(to_shell.code, 1, "{}", to_shell.stderr);
    assert!(
        to_shell.stderr.contains(
            "+3 steps, of which 1 runs through an opaque `command:`/shell step: `describe`."
        ),
        "{}",
        to_shell.stderr
    );
    assert!(
        to_shell.stderr.contains(&format!(
            "+| 3 | `describe` | {} |",
            fingerprint("python3 describe.py")
        )),
        "{}",
        to_shell.stderr
    );

    // 5. Editing a multi-line `command:` step by one character changes its fingerprint.
    let multi_v1 = "\
name: alpha
steps:
  - name: stamp
    command: |
      echo line one
      echo line two
";
    let multi_v2 = multi_v1.replace("echo line two", "echo line two!");
    fs::write(tmp.path().join("datasets/alpha/arcform.yaml"), multi_v1).unwrap();
    assert_eq!(
        run_arc(&["protocol", "readme", "--write", "datasets"], tmp.path()).code,
        0
    );
    fs::write(tmp.path().join("datasets/alpha/arcform.yaml"), &multi_v2).unwrap();
    let cmd_edit = run_arc(&["protocol", "readme", "datasets"], tmp.path());
    assert_eq!(cmd_edit.code, 1, "{}", cmd_edit.stderr);
    assert!(
        cmd_edit.stderr.contains(&format!(
            "-| 1 | `stamp` | {} |",
            fingerprint("echo line one\necho line two\n")
        )),
        "{}",
        cmd_edit.stderr
    );
    assert!(
        cmd_edit.stderr.contains(&format!(
            "+| 1 | `stamp` | {} |",
            fingerprint("echo line one\necho line two!\n")
        )),
        "{}",
        cmd_edit.stderr
    );
}

#[test]
fn protocol_readme_collects_faults_and_still_examines_other_manifests() {
    let tmp = tempfile::tempdir().unwrap();
    // 1. Good protocol with a matching README.
    write_protocol_with_readme(
        tmp.path(),
        "datasets/a_good",
        &plain_manifest("a_good"),
        "# a\n",
    );
    assert_eq!(
        run_arc(
            &["protocol", "readme", "--write", "datasets/a_good"],
            tmp.path()
        )
        .code,
        0
    );
    // 2. Protocol with a stale README (disagreement).
    write_protocol_with_readme(
        tmp.path(),
        "datasets/b_stale",
        &plain_manifest("b_stale"),
        &format!("# b\n\n{OPEN_MARKER}\nold\n{CLOSE_MARKER}\n"),
    );
    // 3. Protocol with NO README at all (fault).
    write_manifest(
        tmp.path(),
        "datasets/c_no_readme",
        &plain_manifest("c_no_readme"),
    );
    // 4. Protocol with two opening markers (fault in both check and --write).
    write_protocol_with_readme(
        tmp.path(),
        "datasets/d_two_openers",
        &plain_manifest("d_two_openers"),
        &format!("# d\n\n{OPEN_MARKER}\n{OPEN_MARKER}\n{CLOSE_MARKER}\n"),
    );
    // 5. Protocol with reversed markers (fault).
    write_protocol_with_readme(
        tmp.path(),
        "datasets/e_reversed",
        &plain_manifest("e_reversed"),
        &format!("# e\n\n{CLOSE_MARKER}\n{OPEN_MARKER}\n"),
    );
    // 6. Protocol with an invalid manifest (fault, collected without stopping the rest).
    write_protocol_with_readme(
        tmp.path(),
        "datasets/f_invalid",
        "name: Bad-Name\nsteps: []\n",
        &format!("# f\n\n{OPEN_MARKER}\n{CLOSE_MARKER}\n"),
    );

    let check = run_arc(&["protocol", "readme", "datasets"], tmp.path());
    assert_eq!(
        check.code, 2,
        "stdout:\n{}\nstderr:\n{}",
        check.stdout, check.stderr
    );
    // 2 of 6 examined (a_good and b_stale); 4 faults collected without hiding any.
    assert!(
        check
            .stdout
            .contains("protocol readme: examined 2 manifest(s) of 6 found"),
        "{}",
        check.stdout
    );
    assert!(
        check.stderr.contains("has no README.md beside it"),
        "{}",
        check.stderr
    );
    assert!(
        check
            .stderr
            .contains("found 2 opening marker(s) and 1 closing marker(s)"),
        "{}",
        check.stderr
    );
    assert!(
        check
            .stderr
            .contains("closing marker comes before the opening one"),
        "{}",
        check.stderr
    );
    assert!(
        check.stderr.contains("f_invalid/arcform.yaml"),
        "{}",
        check.stderr
    );
    assert!(
        check
            .stderr
            .contains("b_stale/README.md: its step block is not the step list"),
        "{}",
        check.stderr
    );

    // --write also refuses ambiguous markers rather than guessing.
    let write_ambig = run_arc(
        &["protocol", "readme", "--write", "datasets/d_two_openers"],
        tmp.path(),
    );
    assert_eq!(write_ambig.code, 2, "{}", write_ambig.stderr);

    // --write on an empty README starts directly with ## The step list (no leading blank lines).
    write_protocol_with_readme(
        tmp.path(),
        "empty_readme",
        &plain_manifest("empty_readme"),
        "",
    );
    let wrote_empty = run_arc(
        &["protocol", "readme", "--write", "empty_readme"],
        tmp.path(),
    );
    assert_eq!(wrote_empty.code, 0, "{}", wrote_empty.stderr);
    let empty_content = fs::read_to_string(tmp.path().join("empty_readme/README.md")).unwrap();
    assert!(
        empty_content.starts_with("## The step list\n\n"),
        "{empty_content}"
    );

    // --min refuses a tree with fewer manifests than requested.
    let under_min = run_arc(
        &["protocol", "readme", "empty_readme", "--min", "2"],
        tmp.path(),
    );
    assert_eq!(under_min.code, 2, "{}", under_min.stderr);
    assert!(
        under_min
            .stderr
            .contains("1 arcform.yaml file(s) found, minimum is 2"),
        "{}",
        under_min.stderr
    );
}

#[cfg(unix)]
#[test]
fn protocol_readme_refuses_symlinked_readme_escaping_protocol_folder() {
    use std::os::unix::fs::symlink;

    let tmp = tempfile::tempdir().unwrap();
    let outside = tmp.path().join("outside.md");
    fs::write(&outside, "secret outside content\n").unwrap();
    write_manifest(tmp.path(), "proto", &plain_manifest("proto"));
    symlink(&outside, tmp.path().join("proto/README.md")).unwrap();

    let run = run_arc(&["protocol", "readme", "--write", "proto"], tmp.path());
    assert_eq!(run.code, 2, "{}", run.stderr);
    assert!(
        run.stderr.contains("resolves outside the Protocol folder"),
        "{}",
        run.stderr
    );
    assert_eq!(
        fs::read_to_string(&outside).unwrap(),
        "secret outside content\n"
    );
}

#[test]
fn protocol_readme_preserves_crlf_and_reports_partial_writes_on_fault() {
    let tmp = tempfile::tempdir().unwrap();
    write_protocol_with_readme(
        tmp.path(),
        "datasets/crlf_proto",
        ALL_OPS_MANIFEST,
        "# alpha\r\n\r\nProse with CRLF.\r\n",
    );
    // A second protocol with no README triggers a fault alongside the rewrite.
    write_manifest(
        tmp.path(),
        "datasets/missing_readme",
        &plain_manifest("missing_readme"),
    );

    let partial = run_arc(&["protocol", "readme", "--write", "datasets"], tmp.path());
    assert_eq!(
        partial.code, 2,
        "stdout:\n{}\nstderr:\n{}",
        partial.stdout, partial.stderr
    );
    assert!(
        partial.stdout.contains("rewrote 1 block(s)")
            && partial
                .stdout
                .contains("wrote datasets/crlf_proto/README.md"),
        "partial write must be reported before fault exit:\n{}",
        partial.stdout
    );
    assert!(
        partial.stderr.contains("has no README.md beside it"),
        "{}",
        partial.stderr
    );

    let written = fs::read_to_string(tmp.path().join("datasets/crlf_proto/README.md")).unwrap();
    assert!(
        written.contains("\r\n"),
        "CRLF should be preserved: {written:?}"
    );
    assert!(
        !written.replace("\r\n", "").contains('\n'),
        "every line ending in a CRLF README should remain CRLF: {written:?}"
    );

    // Check mode accepts the CRLF README without false disagreement.
    let check = run_arc(&["protocol", "readme", "datasets/crlf_proto"], tmp.path());
    assert_eq!(
        check.code, 0,
        "stdout:\n{}\nstderr:\n{}",
        check.stdout, check.stderr
    );
}

#[cfg(unix)]
#[test]
fn protocol_check_refuses_symlinked_manifest_without_descending_into_build() {
    use std::os::unix::fs::symlink;

    let tmp = tempfile::tempdir().unwrap();
    fs::create_dir_all(tmp.path().join("tree/linked")).unwrap();
    let real = tmp.path().join("real.yaml");
    fs::write(&real, plain_manifest("linked")).unwrap();
    symlink(&real, tmp.path().join("tree/linked/arcform.yaml")).unwrap();
    // Even if build/ holds a valid manifest, the walk must refuse the symlinked
    // arcform.yaml rather than skipping it and counting build/.
    write_manifest(
        tmp.path(),
        "tree/linked/build/nested",
        &plain_manifest("nested"),
    );

    let run = run_arc(&["protocol", "check", "tree"], tmp.path());
    assert_eq!(
        run.code, 2,
        "stdout:\n{}\nstderr:\n{}",
        run.stdout, run.stderr
    );
    assert!(
        run.stderr.contains("is not a regular file"),
        "{}",
        run.stderr
    );
}

#[cfg(unix)]
#[test]
fn protocol_readme_write_preserves_internal_symlink_and_updates_target() {
    use std::os::unix::fs::symlink;

    let tmp = tempfile::tempdir().unwrap();
    write_manifest(tmp.path(), "proto", &plain_manifest("proto"));
    fs::create_dir_all(tmp.path().join("proto/docs")).unwrap();
    let target = tmp.path().join("proto/docs/index.md");
    fs::write(&target, "# proto\n\nInternal doc.\n").unwrap();
    let link = tmp.path().join("proto/README.md");
    symlink("docs/index.md", &link).unwrap();

    let run = run_arc(&["protocol", "readme", "--write", "proto"], tmp.path());
    assert_eq!(
        run.code, 0,
        "stdout:\n{}\nstderr:\n{}",
        run.stdout, run.stderr
    );
    assert!(
        fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink(),
        "README.md must remain a symlink"
    );
    let updated = fs::read_to_string(&target).unwrap();
    assert!(updated.contains(OPEN_MARKER), "{updated}");
    assert!(updated.contains("Internal doc."), "{updated}");

    let check = run_arc(&["protocol", "readme", "proto"], tmp.path());
    assert_eq!(check.code, 0, "{}", check.stderr);
}

#[test]
fn protocol_readme_reports_command_hooks_and_catches_hook_edits() {
    let tmp = tempfile::tempdir().unwrap();
    let hook_v1 = "\
name: hooked
steps:
  - name: load
    sql: models/load.sql
hooks:
  on_success:
    name: notify
    command: \"echo done\"
";
    write_protocol_with_readme(tmp.path(), "hooked", hook_v1, "# hooked\n");
    let wrote = run_arc(&["protocol", "readme", "--write", "hooked"], tmp.path());
    assert_eq!(wrote.code, 0, "{}", wrote.stderr);

    let readme = fs::read_to_string(tmp.path().join("hooked/README.md")).unwrap();
    assert!(
        readme.contains(
            "1 step (plus 1 lifecycle hook), of which 1 runs through an opaque `command:`/shell step: `notify` (`hooks.on_success`)."
        ),
        "{readme}"
    );
    assert!(
        readme.contains(&format!(
            "| hook (on_success) | `notify` | {} |",
            fingerprint("echo done")
        )),
        "{readme}"
    );

    // Editing the hook's command line makes check mode fail with exit 1.
    fs::write(
        tmp.path().join("hooked/arcform.yaml"),
        hook_v1.replace("echo done", "echo done!"),
    )
    .unwrap();
    let drift = run_arc(&["protocol", "readme", "hooked"], tmp.path());
    assert_eq!(
        drift.code, 1,
        "stdout:\n{}\nstderr:\n{}",
        drift.stdout, drift.stderr
    );
    assert!(
        drift.stderr.contains(&format!(
            "-| hook (on_success) | `notify` | {} |",
            fingerprint("echo done")
        )),
        "{}",
        drift.stderr
    );
    assert!(
        drift.stderr.contains(&format!(
            "+| hook (on_success) | `notify` | {} |",
            fingerprint("echo done!")
        )),
        "{}",
        drift.stderr
    );
}
