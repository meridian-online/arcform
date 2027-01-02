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
    assert!(
        !run.stdout.contains("pinned script") && !run.stdout.contains("not verifiable"),
        "plain manifest with no carried scripts must not print script counts:\n{}",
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

// -------------------------------------------------- carried-script sha256 verification

fn sha256_hex(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn write_file(root: &Path, rel: &str, bytes: &[u8]) {
    let path = root.join(rel);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, bytes).unwrap();
}

fn uv_manifest(name: &str, script: &str, sha256: &str) -> String {
    format!(
        "\
name: {name}
steps:
  - name: extract
    op: uv@1
    with:
      script: {script}
      sha256: \"{sha256}\"
      reads: [in.csv]
      produces: [build/out.csv]
"
    )
}

#[test]
fn protocol_check_verifies_uv_script_pins_and_catches_one_byte_edit() {
    let tmp = tempfile::tempdir().unwrap();
    let script = b"\"\"\"Lay a PDF out as CSV.\"\"\"\nprint('hello')\n";
    let digest = sha256_hex(script);

    write_file(tmp.path(), "datasets/alpha/scripts/extract.py", script);
    write_manifest(
        tmp.path(),
        "datasets/alpha",
        &uv_manifest("alpha", "scripts/extract.py", &digest),
    );
    write_file(tmp.path(), "datasets/beta/scripts/extract.py", script);
    write_manifest(
        tmp.path(),
        "datasets/beta",
        &uv_manifest("beta", "scripts/extract.py", &digest),
    );
    // A uv@1 step inside a YAML comment declares nothing and must not be checked.
    write_manifest(
        tmp.path(),
        "examples/plain",
        "name: plain\n# - name: ghost\n#   op: uv@1\n#   with: {script: gone.py, sha256: 00}\nsteps:\n  - name: load\n    sql: models/load.sql\n",
    );

    let pass = run_arc(&["protocol", "check", "datasets", "examples"], tmp.path());
    assert_eq!(
        pass.code, 0,
        "stdout:\n{}\nstderr:\n{}",
        pass.stdout, pass.stderr
    );
    assert!(
        pass.stdout.contains(
            "protocol check: 3 of 3 manifest(s) loaded, 0 refused; \
             datasets 2 (floor 1), examples 1 (floor 1); 2 of 2 pinned script(s) verified"
        ),
        "{}",
        pass.stdout
    );
    assert!(pass.stderr.is_empty(), "{}", pass.stderr);

    // One-byte edit to datasets/alpha's script breaks only datasets/alpha.
    let edited = b"\"\"\"Lay a PDF out as CSV!\"\"\"\nprint('hello')\n";
    let actual = sha256_hex(edited);
    write_file(tmp.path(), "datasets/alpha/scripts/extract.py", edited);

    let fail = run_arc(&["protocol", "check", "datasets", "examples"], tmp.path());
    assert_eq!(
        fail.code, 1,
        "stdout:\n{}\nstderr:\n{}",
        fail.stdout, fail.stderr
    );
    assert!(
        fail.stderr
            .contains("REFUSED datasets/alpha/arcform.yaml: step 'extract': the script ")
            && !fail.stderr.contains("step 'uv' failed"),
        "{}",
        fail.stderr
    );
    assert!(
        fail.stderr.contains("does not match the digest")
            && fail.stderr.contains(&digest)
            && fail.stderr.contains(&actual),
        "{}",
        fail.stderr
    );
    assert!(
        !fail.stderr.contains("datasets/beta"),
        "passing manifest must not appear in stderr:\n{}",
        fail.stderr
    );
    assert!(
        !fail.stdout.contains("loaded  datasets/alpha/arcform.yaml"),
        "refused manifest must not be printed as loaded:\n{}",
        fail.stdout
    );
    assert!(
        fail.stdout.contains(
            "protocol check: 2 of 3 manifest(s) loaded, 1 refused; \
             datasets 2 (floor 1), examples 1 (floor 1); 1 of 2 pinned script(s) verified"
        ),
        "{}",
        fail.stdout
    );
}

#[test]
fn protocol_check_refuses_missing_script_missing_pin_and_multiple_broken_steps() {
    let tmp = tempfile::tempdir().unwrap();
    let script = b"print('ok')\n";
    let digest = sha256_hex(script);

    // Missing script on disk.
    write_manifest(
        tmp.path(),
        "missing_file",
        &uv_manifest("missing_file", "scripts/extract.py", &digest),
    );
    let missing = run_arc(&["protocol", "check", "missing_file"], tmp.path());
    assert_eq!(missing.code, 1, "{}", missing.stderr);
    assert!(
        missing
            .stderr
            .contains("REFUSED missing_file/arcform.yaml: step 'extract':")
            && missing.stderr.contains("is not readable")
            && !missing.stderr.contains("does not match the digest"),
        "{}",
        missing.stderr
    );

    // Missing sha256 pin.
    write_file(tmp.path(), "no_pin/scripts/extract.py", script);
    write_manifest(
        tmp.path(),
        "no_pin",
        "\
name: no_pin
steps:
  - name: extract
    op: uv@1
    with:
      script: scripts/extract.py
      reads: [in.csv]
      produces: [build/out.csv]
",
    );
    let no_pin = run_arc(&["protocol", "check", "no_pin"], tmp.path());
    assert_eq!(no_pin.code, 1, "{}", no_pin.stderr);
    assert!(
        no_pin.stderr.contains("REFUSED no_pin/arcform.yaml:") && no_pin.stderr.contains("sha256"),
        "{}",
        no_pin.stderr
    );

    // Uppercase sha256 pin.
    write_file(tmp.path(), "upper_pin/scripts/extract.py", script);
    write_manifest(
        tmp.path(),
        "upper_pin",
        &uv_manifest("upper_pin", "scripts/extract.py", &digest.to_uppercase()),
    );
    let upper = run_arc(&["protocol", "check", "upper_pin"], tmp.path());
    assert_eq!(upper.code, 1, "{}", upper.stderr);
    assert!(
        upper.stderr.contains("REFUSED upper_pin/arcform.yaml:")
            && upper.stderr.contains("lowercase"),
        "{}",
        upper.stderr
    );

    // Missing script field.
    write_manifest(
        tmp.path(),
        "no_script",
        &format!(
            "\
name: no_script
steps:
  - name: extract
    op: uv@1
    with:
      sha256: \"{digest}\"
      reads: [in.csv]
      produces: [build/out.csv]
"
        ),
    );
    let no_script = run_arc(&["protocol", "check", "no_script"], tmp.path());
    assert_eq!(no_script.code, 1, "{}", no_script.stderr);
    assert!(
        no_script.stderr.contains("REFUSED no_script/arcform.yaml:")
            && no_script.stderr.contains("script"),
        "{}",
        no_script.stderr
    );

    // Multiple broken steps in one manifest: both reported, manifest counted once.
    write_file(tmp.path(), "two_bad/scripts/a.py", b"print('changed')\n");
    write_manifest(
        tmp.path(),
        "two_bad",
        &format!(
            "\
name: two_bad
steps:
  - name: first
    op: uv@1
    with:
      script: scripts/a.py
      sha256: \"{digest}\"
      reads: [in.csv]
      produces: [build/a.csv]
  - name: second
    op: uv@1
    with:
      script: scripts/b.py
      sha256: \"{digest}\"
      reads: [in.csv]
      produces: [build/b.csv]
"
        ),
    );
    let two_bad = run_arc(&["protocol", "check", "two_bad"], tmp.path());
    assert_eq!(two_bad.code, 1, "{}", two_bad.stderr);
    assert!(
        two_bad
            .stderr
            .contains("REFUSED two_bad/arcform.yaml: step 'first':")
            && two_bad.stderr.contains("does not match the digest"),
        "{}",
        two_bad.stderr
    );
    assert!(
        two_bad
            .stderr
            .contains("REFUSED two_bad/arcform.yaml: step 'second':")
            && two_bad.stderr.contains("is not readable"),
        "{}",
        two_bad.stderr
    );
    assert!(
        two_bad.stdout.contains(
            "protocol check: 0 of 1 manifest(s) loaded, 1 refused; 0 of 2 pinned script(s) verified"
        ),
        "{}",
        two_bad.stdout
    );
}

#[test]
fn protocol_check_verifies_uv_steps_inside_blocks() {
    let tmp = tempfile::tempdir().unwrap();
    let script_a = b"print('a')\n";
    let script_b = b"print('b')\n";
    let digest_a = sha256_hex(script_a);
    let digest_b = sha256_hex(script_b);

    // 1. only_if block
    write_file(tmp.path(), "cond/scripts/run.py", script_a);
    write_manifest(
        tmp.path(),
        "cond",
        &format!(
            "\
name: cond
steps:
  - name: maybe
    only_if: \"SELECT true\"
    steps:
      - name: inner_uv
        op: uv@1
        with:
          script: scripts/run.py
          sha256: \"{digest_a}\"
          reads: [in.csv]
          produces: [build/out.csv]
"
        ),
    );
    let ok = run_arc(&["protocol", "check", "cond"], tmp.path());
    assert_eq!(ok.code, 0, "{}", ok.stderr);
    assert!(
        ok.stdout.contains("1 of 1 pinned script(s) verified"),
        "{}",
        ok.stdout
    );
    write_file(tmp.path(), "cond/scripts/run.py", b"print('A')\n");
    let broken = run_arc(&["protocol", "check", "cond"], tmp.path());
    assert_eq!(broken.code, 1, "{}", broken.stderr);
    assert!(
        broken
            .stderr
            .contains("REFUSED cond/arcform.yaml: step 'inner_uv':")
            && broken.stderr.contains("does not match the digest"),
        "{}",
        broken.stderr
    );

    // 2. retry block
    write_file(tmp.path(), "retried/scripts/run.py", script_a);
    write_manifest(
        tmp.path(),
        "retried",
        &format!(
            "\
name: retried
steps:
  - name: again
    retry:
      max_attempts: 2
    steps:
      - name: retry_uv
        op: uv@1
        with:
          script: scripts/run.py
          sha256: \"{digest_a}\"
          reads: [in.csv]
          produces: [build/out.csv]
"
        ),
    );
    assert_eq!(
        run_arc(&["protocol", "check", "retried"], tmp.path()).code,
        0
    );
    fs::remove_file(tmp.path().join("retried/scripts/run.py")).unwrap();
    let missing_retry = run_arc(&["protocol", "check", "retried"], tmp.path());
    assert_eq!(missing_retry.code, 1, "{}", missing_retry.stderr);
    assert!(
        missing_retry
            .stderr
            .contains("REFUSED retried/arcform.yaml: step 'retry_uv':")
            && missing_retry.stderr.contains("is not readable"),
        "{}",
        missing_retry.stderr
    );

    // 3. for_each (table source) with static script and sha256, templated reads/produces.
    write_file(tmp.path(), "list_static/scripts/run.py", script_a);
    write_manifest(
        tmp.path(),
        "list_static",
        &format!(
            "\
name: list_static
steps:
  - name: listed
    sql: listed.sql
  - name: per_item
    for_each: {{ table: listed, key: ticker }}
    steps:
      - name: extract_item
        op: uv@1
        with:
          script: scripts/run.py
          sha256: \"{digest_a}\"
          args: [\"{{{{ticker}}}}\"]
          reads: [\"data/{{{{ticker}}}}.csv\"]
          produces: [\"build/{{{{ticker}}}}/\"]
"
        ),
    );
    let list_ok = run_arc(&["protocol", "check", "list_static"], tmp.path());
    assert_eq!(list_ok.code, 0, "{}", list_ok.stderr);
    assert!(
        list_ok.stdout.contains("1 of 1 pinned script(s) verified"),
        "{}",
        list_ok.stdout
    );
    write_file(tmp.path(), "list_static/scripts/run.py", b"print('a!')\n");
    let list_broken = run_arc(&["protocol", "check", "list_static"], tmp.path());
    assert_eq!(list_broken.code, 1, "{}", list_broken.stderr);
    assert!(
        list_broken
            .stderr
            .contains("REFUSED list_static/arcform.yaml: step 'extract_item':")
            && list_broken.stderr.contains("does not match the digest"),
        "{}",
        list_broken.stderr
    );

    // 4. for_each (inline values) with templated script and sha256.
    write_file(tmp.path(), "list_values/scripts/a.py", script_a);
    write_file(tmp.path(), "list_values/scripts/b.py", script_b);
    write_manifest(
        tmp.path(),
        "list_values",
        &format!(
            "\
name: list_values
steps:
  - name: per_script
    for_each:
      key: id
      values:
        - {{ id: a, file: a.py, sha: \"{digest_a}\" }}
        - {{ id: b, file: b.py, sha: \"{digest_b}\" }}
    steps:
      - name: run_script
        op: uv@1
        with:
          script: \"scripts/{{{{file}}}}\"
          sha256: \"{{{{sha}}}}\"
          reads: [\"in/{{{{id}}}}.csv\"]
          produces: [\"build/{{{{id}}}}.csv\"]
"
        ),
    );
    let values_ok = run_arc(&["protocol", "check", "list_values"], tmp.path());
    assert_eq!(values_ok.code, 0, "{}", values_ok.stderr);
    assert!(
        values_ok
            .stdout
            .contains("2 of 2 pinned script(s) verified"),
        "{}",
        values_ok.stdout
    );
    write_file(tmp.path(), "list_values/scripts/b.py", b"print('B')\n");
    let values_broken = run_arc(&["protocol", "check", "list_values"], tmp.path());
    assert_eq!(values_broken.code, 1, "{}", values_broken.stderr);
    assert!(
        values_broken
            .stderr
            .contains("REFUSED list_values/arcform.yaml: step 'run_script' (item 'b'):")
            && values_broken.stderr.contains("does not match the digest"),
        "{}",
        values_broken.stderr
    );
    assert!(
        values_broken
            .stdout
            .contains("1 of 2 pinned script(s) verified"),
        "{}",
        values_broken.stdout
    );

    // 5. for_each (table source) with static script and templated sha256 reports the
    //    deferred step in stdout and census, and still refuses a missing static script.
    write_file(tmp.path(), "list_dyn_sha/scripts/run.py", script_a);
    write_manifest(
        tmp.path(),
        "list_dyn_sha",
        "\
name: list_dyn_sha
steps:
  - name: listed
    sql: listed.sql
  - name: per_item
    for_each: { table: listed, key: id }
    steps:
      - name: run_dyn
        op: uv@1
        with:
          script: scripts/run.py
          sha256: \"{{sha}}\"
          reads: [\"in/{{id}}.csv\"]
          produces: [\"build/{{id}}.csv\"]
",
    );
    let dyn_ok = run_arc(&["protocol", "check", "list_dyn_sha"], tmp.path());
    assert_eq!(dyn_ok.code, 0, "{}", dyn_ok.stderr);
    assert!(
        dyn_ok.stdout.contains(
            "        step 'run_dyn': pinned script not verifiable until run time (depends on table 'listed')"
        ) && !dyn_ok.stdout.contains("deferred ")
            && dyn_ok
                .stdout
                .contains("1 not verifiable until run time"),
        "{}",
        dyn_ok.stdout
    );
    fs::remove_file(tmp.path().join("list_dyn_sha/scripts/run.py")).unwrap();
    let dyn_missing = run_arc(&["protocol", "check", "list_dyn_sha"], tmp.path());
    assert_eq!(dyn_missing.code, 1, "{}", dyn_missing.stderr);
    assert!(
        dyn_missing
            .stderr
            .contains("REFUSED list_dyn_sha/arcform.yaml: step 'run_dyn':")
            && dyn_missing.stderr.contains("is not readable"),
        "{}",
        dyn_missing.stderr
    );

    // 6. for_each (table source) with templated script reports the deferred step instead
    //    of passing over it silently.
    write_manifest(
        tmp.path(),
        "list_dyn_script",
        &format!(
            "\
name: list_dyn_script
steps:
  - name: listed
    sql: listed.sql
  - name: per_item
    for_each: {{ table: listed, key: id }}
    steps:
      - name: run_dyn_script
        op: uv@1
        with:
          script: \"scripts/{{{{file}}}}\"
          sha256: \"{digest_a}\"
          reads: [\"in/{{{{id}}}}.csv\"]
          produces: [\"build/{{{{id}}}}.csv\"]
"
        ),
    );
    let dyn_script = run_arc(&["protocol", "check", "list_dyn_script"], tmp.path());
    assert_eq!(dyn_script.code, 0, "{}", dyn_script.stderr);
    assert!(
        dyn_script.stdout.contains(
            "step 'run_dyn_script': pinned script not verifiable until run time (depends on table 'listed')"
        ) && dyn_script
            .stdout
            .contains("1 not verifiable until run time"),
        "{}",
        dyn_script.stdout
    );

    // 7. for_each with empty inline `values: []` is refused rather than silently verifying
    //    zero items.
    write_manifest(
        tmp.path(),
        "list_empty_values",
        "\
name: list_empty_values
steps:
  - name: empty_list
    for_each:
      key: id
      values: []
    steps:
      - name: run_empty
        op: uv@1
        with:
          script: scripts/missing.py
          sha256: \"{{sha}}\"
          reads: [\"in/{{id}}.csv\"]
          produces: [\"build/{{id}}.csv\"]
",
    );
    let empty_vals = run_arc(&["protocol", "check", "list_empty_values"], tmp.path());
    assert_eq!(empty_vals.code, 1, "{}", empty_vals.stderr);
    assert!(
        empty_vals
            .stderr
            .contains("REFUSED list_empty_values/arcform.yaml: step 'run_empty':")
            && empty_vals.stderr.contains("the list is empty"),
        "{}",
        empty_vals.stderr
    );

    // 8. for_each with inline `values:` missing a referenced column fails fill cleanly.
    write_file(tmp.path(), "list_missing_col/scripts/a.py", script_a);
    write_manifest(
        tmp.path(),
        "list_missing_col",
        "\
name: list_missing_col
steps:
  - name: per_script
    for_each:
      key: id
      values:
        - { id: a, file: a.py }
    steps:
      - name: run_missing_col
        op: uv@1
        with:
          script: \"scripts/{{file}}\"
          sha256: \"{{sha}}\"
          reads: [\"in/{{id}}.csv\"]
          produces: [\"build/{{id}}.csv\"]
",
    );
    let missing_col = run_arc(&["protocol", "check", "list_missing_col"], tmp.path());
    assert_eq!(missing_col.code, 1, "{}", missing_col.stderr);
    assert!(
        missing_col
            .stderr
            .contains("REFUSED list_missing_col/arcform.yaml: step 'run_missing_col' (item 'a'):")
            && missing_col.stderr.contains("sha"),
        "{}",
        missing_col.stderr
    );

    // 9. Manifest with both a refused static pin and a deferred runtime pin prints both
    //    the refusal on stderr and the deferred step line on stdout.
    write_file(
        tmp.path(),
        "mixed_refuse_defer/scripts/a.py",
        b"print('X')\n",
    );
    write_manifest(
        tmp.path(),
        "mixed_refuse_defer",
        &format!(
            "\
name: mixed_refuse_defer
steps:
  - name: listed
    sql: listed.sql
  - name: bad_static
    op: uv@1
    with:
      script: scripts/a.py
      sha256: \"{digest_a}\"
      reads: [in.csv]
      produces: [build/static.csv]
  - name: per_item
    for_each: {{ table: listed, key: id }}
    steps:
      - name: deferred_uv
        op: uv@1
        with:
          script: \"scripts/{{{{file}}}}\"
          sha256: \"{digest_a}\"
          reads: [\"in/{{{{id}}}}.csv\"]
          produces: [\"build/{{{{id}}}}.csv\"]
"
        ),
    );
    let mixed = run_arc(&["protocol", "check", "mixed_refuse_defer"], tmp.path());
    assert_eq!(mixed.code, 1, "{}", mixed.stderr);
    assert!(
        mixed
            .stderr
            .contains("REFUSED mixed_refuse_defer/arcform.yaml: step 'bad_static':"),
        "{}",
        mixed.stderr
    );
    assert!(
        mixed.stdout.contains(
            "deferred mixed_refuse_defer/arcform.yaml: step 'deferred_uv': pinned script not verifiable until run time (depends on table 'listed')"
        ) && mixed.stdout.contains("1 not verifiable until run time"),
        "{}",
        mixed.stdout
    );
}

#[test]
fn protocol_check_verifies_bun_uvr_and_script_header_rules() {
    let tmp = tempfile::tempdir().unwrap();
    let js = b"console.log('hi');\n";
    let r = b"cat('hi\\n')\n";
    let js_digest = sha256_hex(js);
    let r_digest = sha256_hex(r);

    write_file(tmp.path(), "siblings/scripts/run.ts", js);
    write_file(tmp.path(), "siblings/scripts/run.R", r);
    write_manifest(
        tmp.path(),
        "siblings",
        &format!(
            "\
name: siblings
steps:
  - name: js_step
    op: bun@1
    with:
      script: scripts/run.ts
      sha256: \"{js_digest}\"
      reads: [in.csv]
      produces: [build/js.csv]
  - name: r_step
    op: uvr@1
    with:
      script: scripts/run.R
      sha256: \"{r_digest}\"
      r: \"4.5.1\"
      reads: [in.csv]
      produces: [build/r.csv]
"
        ),
    );
    let ok = run_arc(&["protocol", "check", "siblings"], tmp.path());
    assert_eq!(ok.code, 0, "{}", ok.stderr);
    assert!(
        ok.stdout.contains("2 of 2 pinned script(s) verified"),
        "{}",
        ok.stdout
    );

    // One-byte edit to bun@1 script is caught.
    write_file(
        tmp.path(),
        "siblings/scripts/run.ts",
        b"console.log('HI');\n",
    );
    let bad_js = run_arc(&["protocol", "check", "siblings"], tmp.path());
    assert_eq!(bad_js.code, 1, "{}", bad_js.stderr);
    assert!(
        bad_js
            .stderr
            .contains("REFUSED siblings/arcform.yaml: step 'js_step':")
            && bad_js.stderr.contains("does not match the digest"),
        "{}",
        bad_js.stderr
    );
    write_file(tmp.path(), "siblings/scripts/run.ts", js);

    // One-byte edit to uvr@1 script is caught.
    write_file(tmp.path(), "siblings/scripts/run.R", b"cat('HI\\n')\n");
    let bad_r = run_arc(&["protocol", "check", "siblings"], tmp.path());
    assert_eq!(bad_r.code, 1, "{}", bad_r.stderr);
    assert!(
        bad_r
            .stderr
            .contains("REFUSED siblings/arcform.yaml: step 'r_step':")
            && bad_r.stderr.contains("does not match the digest"),
        "{}",
        bad_r.stderr
    );

    // uvr@1 script carrying its own `# /// script` header is refused even when sha256 matches.
    let r_header = b"# /// script\n# r = \"==4.5.1\"\n# ///\ncat('hi\\n')\n";
    let r_header_digest = sha256_hex(r_header);
    write_file(tmp.path(), "uvr_header/scripts/run.R", r_header);
    write_manifest(
        tmp.path(),
        "uvr_header",
        &format!(
            "\
name: uvr_header
steps:
  - name: r_step
    op: uvr@1
    with:
      script: scripts/run.R
      sha256: \"{r_header_digest}\"
      r: \"4.5.1\"
      reads: [in.csv]
      produces: [build/r.csv]
"
        ),
    );
    let uvr_hdr = run_arc(&["protocol", "check", "uvr_header"], tmp.path());
    assert_eq!(uvr_hdr.code, 1, "{}", uvr_hdr.stderr);
    assert!(
        uvr_hdr.stderr.contains("# /// script"),
        "{}",
        uvr_hdr.stderr
    );

    // uv@1 script with an unpinned PEP 723 dependency is refused even when sha256 matches.
    let unpinned_pep723 = b"# /// script\n# dependencies = [\"requests\"]\n# ///\nprint('hi')\n";
    let pep_digest = sha256_hex(unpinned_pep723);
    write_file(tmp.path(), "pep723/scripts/run.py", unpinned_pep723);
    write_manifest(
        tmp.path(),
        "pep723",
        &uv_manifest("pep723", "scripts/run.py", &pep_digest),
    );
    let pep = run_arc(&["protocol", "check", "pep723"], tmp.path());
    assert_eq!(pep.code, 1, "{}", pep.stderr);
    assert!(
        pep.stderr.contains("PEP 723") && pep.stderr.contains("not pinned"),
        "{}",
        pep.stderr
    );
}

#[test]
fn protocol_check_verifies_shared_parent_scripts_and_refuses_directories() {
    let tmp = tempfile::tempdir().unwrap();
    let script = b"print('shared')\n";
    let digest = sha256_hex(script);
    write_file(tmp.path(), "scripts/shared.py", script);

    // Author-written shared script outside the Protocol folder (`../../scripts/shared.py`)
    // passes when its bytes match the pinned sha256, and fails on a one-byte edit.
    write_manifest(
        tmp.path(),
        "datasets/shared_user",
        &uv_manifest("shared_user", "../../scripts/shared.py", &digest),
    );
    let ok = run_arc(&["protocol", "check", "datasets"], tmp.path());
    assert_eq!(ok.code, 0, "{}", ok.stderr);
    assert!(
        ok.stdout.contains("1 of 1 pinned script(s) verified"),
        "{}",
        ok.stdout
    );

    write_file(tmp.path(), "scripts/shared.py", b"print('SHARED')\n");
    let edited = run_arc(&["protocol", "check", "datasets"], tmp.path());
    assert_eq!(edited.code, 1, "{}", edited.stderr);
    assert!(
        edited
            .stderr
            .contains("REFUSED datasets/shared_user/arcform.yaml: step 'extract':")
            && edited.stderr.contains("does not match the digest"),
        "{}",
        edited.stderr
    );

    // Directory at `script:` refused as not a regular file.
    fs::create_dir_all(tmp.path().join("dir_script/scripts/subdir")).unwrap();
    write_manifest(
        tmp.path(),
        "dir_script",
        &uv_manifest("dir_script", "scripts/subdir", &digest),
    );
    let dir_run = run_arc(&["protocol", "check", "dir_script"], tmp.path());
    assert_eq!(dir_run.code, 1, "{}", dir_run.stderr);
    assert!(
        dir_run.stderr.contains("not a regular file"),
        "{}",
        dir_run.stderr
    );
}

#[test]
fn protocol_check_contains_templated_script_paths_inside_protocol_folder() {
    let tmp = tempfile::tempdir().unwrap();
    let script = b"print('outside')\n";
    let digest = sha256_hex(script);
    write_file(tmp.path(), "outside.py", script);

    // A templated `script:` path whose filled path leaves the Protocol folder lexically
    // (`../{{file}}`) is refused, matching block preflight.
    write_manifest(
        tmp.path(),
        "templated_parent",
        &format!(
            "\
name: templated_parent
steps:
  - name: per_script
    for_each:
      key: id
      values:
        - {{ id: a, file: outside.py, sha: \"{digest}\" }}
    steps:
      - name: run_script
        op: uv@1
        with:
          script: \"../{{{{file}}}}\"
          sha256: \"{{{{sha}}}}\"
          reads: [\"in/{{{{id}}}}.csv\"]
          produces: [\"build/{{{{id}}}}.csv\"]
"
        ),
    );
    let parent = run_arc(&["protocol", "check", "templated_parent"], tmp.path());
    assert_eq!(parent.code, 1, "{}", parent.stderr);
    assert!(
        parent
            .stderr
            .contains("resolves outside the Protocol folder"),
        "{}",
        parent.stderr
    );

    // A templated `script:` path containing a lexical `..` component (`scripts/../scripts/{{file}}`)
    // is refused by `leaves_the_folder` even though it resolves back inside the folder.
    write_file(tmp.path(), "templated_dotdot/scripts/a.py", script);
    write_manifest(
        tmp.path(),
        "templated_dotdot",
        &format!(
            "\
name: templated_dotdot
steps:
  - name: per_script
    for_each:
      key: id
      values:
        - {{ id: a, file: a.py, sha: \"{digest}\" }}
    steps:
      - name: run_script
        op: uv@1
        with:
          script: \"scripts/../scripts/{{{{file}}}}\"
          sha256: \"{{{{sha}}}}\"
          reads: [\"in/{{{{id}}}}.csv\"]
          produces: [\"build/{{{{id}}}}.csv\"]
"
        ),
    );
    let dotdot = run_arc(&["protocol", "check", "templated_dotdot"], tmp.path());
    assert_eq!(dotdot.code, 1, "{}", dotdot.stderr);
    assert!(
        dotdot
            .stderr
            .contains("resolves outside the Protocol folder"),
        "{}",
        dotdot.stderr
    );

    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;

        // A templated `script:` path that escapes via a symbolic link is refused.
        fs::create_dir_all(tmp.path().join("templated_link/scripts")).unwrap();
        symlink(
            tmp.path().join("outside.py"),
            tmp.path().join("templated_link/scripts/escape.py"),
        )
        .unwrap();
        write_manifest(
            tmp.path(),
            "templated_link",
            &format!(
                "\
name: templated_link
steps:
  - name: per_script
    for_each:
      key: id
      values:
        - {{ id: a, file: escape.py, sha: \"{digest}\" }}
    steps:
      - name: run_script
        op: uv@1
        with:
          script: \"scripts/{{{{file}}}}\"
          sha256: \"{{{{sha}}}}\"
          reads: [\"in/{{{{id}}}}.csv\"]
          produces: [\"build/{{{{id}}}}.csv\"]
"
            ),
        );
        let esc = run_arc(&["protocol", "check", "templated_link"], tmp.path());
        assert_eq!(esc.code, 1, "{}", esc.stderr);
        assert!(
            esc.stderr.contains("resolves outside the Protocol folder"),
            "{}",
            esc.stderr
        );
    }
}
