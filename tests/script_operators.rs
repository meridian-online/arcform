//! `bun@1` and `uvr@1`, which run a JavaScript, TypeScript or R script the Protocol
//! carries, driven through the real `arc` binary.
//!
//! What arc itself decides runs everywhere, against stand-ins for the two programs that
//! record being started: a script whose digest has changed starts nothing, a release too
//! old to honour the pins is refused, and a timeout stops the R that uvr started.
//!
//! What only the real programs can show is `#[ignore]`d, and `ci.yml`'s `test-uv-operators` job
//! installs both and runs this file with `--run-ignored all`.

use std::path::Path;
use std::process::Command;

use crate::common;
use common::{step_outcome, strip_ansi};

fn sha256_of(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    format!("{:x}", Sha256::digest(bytes))
}

/// A Protocol of one step, `derive`, running `script` with `op`. `with` and `step` are
/// further lines for the step's `with:` block and the step.
fn protocol(dir: &Path, op: &str, file: &str, script: &str, with: &str, step: &str) {
    for folder in ["scripts", "data", "build"] {
        std::fs::create_dir_all(dir.join(folder)).unwrap();
    }
    std::fs::write(dir.join("scripts").join(file), script).unwrap();
    std::fs::write(dir.join("data/input.txt"), "one\n").unwrap();
    let digest = sha256_of(script.as_bytes());
    std::fs::write(
        dir.join("arcform.yaml"),
        format!(
            r#"name: script_operators_fixture
engine: duckdb
db: build/fixture.duckdb

steps:
  - name: derive
    op: {op}@1
{step}    with:
      script: scripts/{file}
      sha256: "{digest}"
      args: ["data/input.txt", "build/out.txt"]
      reads: ["data/input.txt"]
      produces: ["build/out.txt"]
{with}"#
        ),
    )
    .unwrap();
}

/// `arc run`, with `bin` first on PATH when given: (exit code, stdout, stderr).
fn arc_run(dir: &Path, bin: Option<&Path>, env: &[(&str, &str)]) -> (Option<i32>, String, String) {
    let mut path = std::env::var("PATH").unwrap_or_default();
    if let Some(bin) = bin {
        path = format!("{}:{path}", bin.display());
    }
    let out = Command::new(env!("CARGO_BIN_EXE_arc"))
        .current_dir(dir)
        .env("ARCFORM_DB_DIR", std::env::temp_dir().join("arc-tests-db"))
        .env("PATH", path)
        .envs(env.iter().copied())
        .arg("run")
        .output()
        .expect("spawn arc run");
    (
        out.status.code(),
        strip_ansi(&String::from_utf8_lossy(&out.stdout)),
        strip_ansi(&String::from_utf8_lossy(&out.stderr)),
    )
}

/// A stand-in for `program` that says it is `version`, and otherwise runs `body`.
#[cfg(unix)]
fn stand_in(dir: &Path, program: &str, version: &str, body: &str) -> std::path::PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let bin = dir.join(".stub-bin");
    std::fs::create_dir_all(&bin).unwrap();
    let path = bin.join(program);
    std::fs::write(
        &path,
        format!(
            "#!/bin/sh\ntouch started\nif [ \"$1\" = --version ]; then echo '{version}'; exit 0; fi\n\
             {body}\n"
        ),
    )
    .unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    bin
}

#[cfg(unix)]
const OPERATORS: [(&str, &str, &str); 2] =
    [("bun", "s.ts", ""), ("uvr", "s.R", "      r: 4.5.1\n")];

#[cfg(unix)]
#[test]
fn a_script_whose_digest_has_changed_starts_nothing() {
    for (op, file, with) in OPERATORS {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        protocol(dir, op, file, "# one\n", with, "");
        std::fs::write(dir.join("scripts").join(file), "# two\n").unwrap();
        let bin = stand_in(dir, op, "9.9.9", "exit 0");

        let (code, stdout, stderr) = arc_run(dir, Some(&bin), &[]);
        assert_ne!(code, Some(0), "{op}:\n{stdout}\n{stderr}");
        let found = sha256_of(b"# two\n");
        assert!(
            stderr.contains("does not match the digest") && stderr.contains(&found),
            "{op}: the refusal gives the digest found:\n{stderr}"
        );
        assert!(!dir.join("started").exists(), "{op} was started");
    }
}

#[cfg(unix)]
#[test]
fn a_release_too_old_to_honour_the_pins_is_refused() {
    for ((op, file, with), (old, oldest)) in OPERATORS.into_iter().zip([
        ("1.3.2", "bun 1.3.3 or later"),
        ("uvr 0.4.7", "uvr 0.4.8 or later"),
    ]) {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        protocol(dir, op, file, "# one\n", with, "");
        let bin = stand_in(dir, op, old, "echo ran > build/out.txt");

        let (code, stdout, stderr) = arc_run(dir, Some(&bin), &[]);
        assert_ne!(code, Some(0), "{op}:\n{stdout}\n{stderr}");
        assert!(stderr.contains(oldest) && stderr.contains(old), "{stderr}");
        assert!(!dir.join("build/out.txt").exists(), "{op} ran the script");
    }
}

/// uvr runs R as a child and leaves it running when it is stopped itself. The stand-in's
/// child would write the step's output after the timeout, and the second one ignores being
/// asked to stop, as R can inside native code.
#[cfg(unix)]
#[test]
fn a_timed_out_uvr_step_stops_the_r_it_started() {
    for ignores in ["", "trap \"\" TERM; "] {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let with = "      r: 4.5.1\n";
        protocol(dir, "uvr", "s.R", "# one\n", with, "    timeout_sec: 1\n");
        let body = format!(
            "sh -c '{ignores}echo $$ > r-pid; sleep 30; echo late > build/out.txt' &\nwait"
        );
        let bin = stand_in(dir, "uvr", "uvr 0.4.9", &body);

        let (code, stdout, stderr) = arc_run(dir, Some(&bin), &[]);
        assert_ne!(code, Some(0), "{stdout}\n{stderr}");
        assert!(stderr.contains("timed out"), "{stderr}");
        let pid = std::fs::read_to_string(dir.join("r-pid")).expect("the child started");
        let running = Command::new("kill")
            .args(["-0", pid.trim()])
            .output()
            .unwrap();
        assert!(
            !running.status.success(),
            "the child outlived the step (ignoring SIGTERM: {})",
            !ignores.is_empty()
        );
        assert!(!dir.join("build/out.txt").exists());
    }
}

/// Even when the caller opts into user startup files and points R at `.Rprofile` and
/// `.Renviron` in the Protocol's folder, `uvr@1` turns the uvr opt-ins off and points R
/// at empty files in its own temporary directory, which is removed once the step ends.
#[cfg(unix)]
#[test]
fn a_uvr_step_isolates_r_startup_files_and_uvr_opt_ins() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    protocol(dir, "uvr", "s.R", "# one\n", "      r: 4.5.1\n", "");
    std::fs::write(dir.join(".Rprofile"), "options(arc.leaked = 'profile')\n").unwrap();
    std::fs::write(dir.join(".Renviron"), "FROM_RENVIRON=leaked\n").unwrap();
    let body = r#"
printf 'UVR_USER_PROFILE=%s\n' "$UVR_USER_PROFILE" > build/out.txt
printf 'UVR_USER_ENVIRON=%s\n' "$UVR_USER_ENVIRON" >> build/out.txt
printf 'R_PROFILE_USER=%s\n' "$R_PROFILE_USER" >> build/out.txt
printf 'R_PROFILE_BYTES=%s\n' "$([ -f "$R_PROFILE_USER" ] && wc -c < "$R_PROFILE_USER" | tr -d ' ' || echo missing)" >> build/out.txt
printf 'R_ENVIRON_USER=%s\n' "$R_ENVIRON_USER" >> build/out.txt
printf 'R_ENVIRON_BYTES=%s\n' "$([ -f "$R_ENVIRON_USER" ] && wc -c < "$R_ENVIRON_USER" | tr -d ' ' || echo missing)" >> build/out.txt
"#;
    let bin = stand_in(dir, "uvr", "uvr 0.4.9", body);
    let ambient = [
        ("UVR_USER_PROFILE", "1"),
        ("UVR_USER_ENVIRON", "1"),
        ("R_PROFILE_USER", ".Rprofile"),
        ("R_ENVIRON_USER", ".Renviron"),
    ];
    let (code, stdout, stderr) = arc_run(dir, Some(&bin), &ambient);
    assert_eq!(code, Some(0), "{stdout}\n{stderr}");

    let report = std::fs::read_to_string(dir.join("build/out.txt")).unwrap();
    let field = |key: &str| {
        report
            .lines()
            .find_map(|line| line.strip_prefix(&format!("{key}=")))
            .unwrap_or_else(|| panic!("missing {key} in:\n{report}"))
            .to_string()
    };
    assert_eq!(field("UVR_USER_PROFILE"), "0", "{report}");
    assert_eq!(field("UVR_USER_ENVIRON"), "0", "{report}");
    assert_eq!(field("R_PROFILE_BYTES"), "0", "{report}");
    assert_eq!(field("R_ENVIRON_BYTES"), "0", "{report}");
    let canon_dir = std::fs::canonicalize(dir).unwrap();
    for key in ["R_PROFILE_USER", "R_ENVIRON_USER"] {
        let path = Path::new(&field(key)).to_path_buf();
        assert!(path.is_absolute(), "{key} must be absolute: {path:?}");
        assert!(
            !path.starts_with(dir) && !path.starts_with(&canon_dir),
            "{key} must live outside the Protocol: {path:?}"
        );
        assert!(
            !path.exists(),
            "{key} must be removed once the step finishes: {path:?}"
        );
    }
}

/// `program` on PATH, or a hard failure: a run that asked for the ignored tests claimed
/// it is installed.
fn require(program: &str) {
    let found = Command::new(program).arg("--version").output();
    assert!(
        found.is_ok_and(|out| out.status.success()),
        "`{program}` must be on PATH to run this test with --include-ignored"
    );
}

/// The step runs, is skipped unchanged, and refuses the script once it is edited.
fn runs_then_skips_then_refuses_an_edit(
    dir: &Path,
    file: &str,
    wrote: &str,
    extra_env: &[(&str, &str)],
) {
    let mut env = vec![("ARC_TEST_TOKEN", "token-value-4471")];
    env.extend_from_slice(extra_env);
    let (code, stdout, stderr) = arc_run(dir, None, &env);
    assert_eq!(code, Some(0), "{stdout}\n{stderr}");
    let out = dir.join("build/out.txt");
    assert_eq!(std::fs::read_to_string(&out).unwrap().trim(), wrote);

    let (code, stdout, stderr) = arc_run(dir, None, &env);
    assert_eq!(code, Some(0), "{stdout}\n{stderr}");
    assert_ne!(step_outcome(&stdout, "derive"), "ran", "nothing changed");

    std::fs::remove_file(&out).unwrap();
    let script = dir.join("scripts").join(file);
    let mut edited = std::fs::read_to_string(&script).unwrap();
    edited.push('\n');
    std::fs::write(&script, edited).unwrap();
    let (code, _, stderr) = arc_run(dir, None, &env);
    assert_ne!(code, Some(0), "an edited script runs");
    assert!(stderr.contains("does not match the digest"), "{stderr}");
    assert!(!out.exists(), "an edited script ran");
}

/// The Protocol's folder holds what Bun would pick up by itself: a `.env`, and a
/// `bunfig.toml` that runs a file first.
#[test]
#[ignore = "needs `bun` and npm — run by ci.yml's test-uv-operators job, which installs it"]
fn a_bun_step_runs_a_pinned_script_with_its_pinned_packages() {
    require("bun");
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let script = r#"import isOdd from "is-odd";
import version from "is-odd/package.json";
const [src, dest]: string[] = process.argv.slice(2);
const text = (await Bun.file(src).text()).trim();
await Bun.write(dest, [text, isOdd(3), version.version, process.env.FROM_DOTENV,
  (globalThis as any).preloaded, process.env.ARC_TEST_TOKEN].join(" "));
"#;
    protocol(
        dir,
        "bun",
        "s.ts",
        script,
        "      deps: [\"is-odd@3.0.0\"]\n",
        "    secrets: [ARC_TEST_TOKEN]\n",
    );
    std::fs::write(dir.join(".env"), "FROM_DOTENV=leaked\n").unwrap();
    std::fs::write(dir.join("bunfig.toml"), "preload = [\"./first.ts\"]\n").unwrap();
    std::fs::write(dir.join("first.ts"), "globalThis.preloaded = 'first';\n").unwrap();
    runs_then_skips_then_refuses_an_edit(dir, "s.ts", "one true 3.0.0   token-value-4471", &[]);
    for left in ["node_modules", "package.json", "bun.lock"] {
        assert!(!dir.join(left).exists(), "{left} is left in the Protocol");
    }
}

/// Bun fetches the newest version of an undeclared import unless told not to.
#[test]
#[ignore = "needs `bun` — run by ci.yml's test-uv-operators job, which installs it"]
fn a_bun_step_does_not_fetch_a_package_it_does_not_declare() {
    require("bun");
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let script =
        "import isOdd from \"is-odd\";\nawait Bun.write(\"build/out.txt\", `${isOdd(3)}`);\n";
    protocol(dir, "bun", "s.ts", script, "", "");
    let (code, stdout, stderr) = arc_run(dir, None, &[]);
    assert_ne!(code, Some(0), "{stdout}\n{stderr}");
    assert!(stderr.contains("is-odd"), "names the package:\n{stderr}");
    assert!(!dir.join("build/out.txt").exists());
}

/// R6 is small and pure R, and is pinned behind its newest release to show that the pin
/// decides. The Protocol's folder holds a `.Rprofile` and `.Renviron` and the caller has
/// uvr's opt-ins set, none of which may reach the script.
#[test]
#[ignore = "needs `uvr`, and downloads R — run by ci.yml's test-uv-operators job, which installs it"]
fn a_uvr_step_runs_a_pinned_script_with_its_pinned_r_and_packages() {
    require("uvr");
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let script = r#"library(R6)
args <- commandArgs(trailingOnly = TRUE)
cat(readLines(args[1]), as.character(getRversion()), as.character(packageVersion("R6")),
    Sys.getenv("FROM_RENVIRON"), getOption("arc.leaked", ""),
    Sys.getenv("ARC_TEST_TOKEN"), file = args[2])
"#;
    protocol(
        dir,
        "uvr",
        "s.R",
        script,
        "      r: 4.5.1\n      deps: [\"R6==2.5.1\"]\n",
        "    secrets: [ARC_TEST_TOKEN]\n",
    );
    std::fs::write(dir.join(".Rprofile"), "options(arc.leaked = \"profile\")\n").unwrap();
    std::fs::write(dir.join(".Renviron"), "FROM_RENVIRON=leaked\n").unwrap();
    runs_then_skips_then_refuses_an_edit(
        dir,
        "s.R",
        "one 4.5.1 2.5.1   token-value-4471",
        &[
            ("UVR_USER_PROFILE", "1"),
            ("UVR_USER_ENVIRON", "1"),
            ("R_PROFILE_USER", ".Rprofile"),
            ("R_ENVIRON_USER", ".Renviron"),
        ],
    );
}
