#!/usr/bin/env python3
"""Self-test for check_wiring.py: each defect it exists for is planted in a
scratch tree, and the check must exit 1 naming it; each look-alike that is not
a defect must pass. Stdlib only.

    python3 -I scripts/check_wiring_selftest.py
"""

import subprocess
import sys
import tempfile
from pathlib import Path

HERE = Path(__file__).resolve().parent
CHECK = HERE / "check_wiring.py"

CARGO = """[package]
name = "x"
include = ["/src/**", "/build.rs", "/skills/**", "/operators/a/a.py", "/Cargo.toml"]
"""

LIB = "mod engine;\nmod protocol_test;\n"

ENGINE = '''
pub fn f() {}

#[cfg(test)]
mod extension_tests {
    // #[ignore] in a comment is not an attribute.
    const S: &str = "#[ignore] in a string is not one either";
    const C: char = '{';

    #[test]
    #[ignore = "needs a DuckDB 2 CLI"]
    fn real_duckdb_answers() {
        let _ = r#"a raw string with a } brace"#;
    }

    #[test]
    fn runs_everywhere() {}
}
'''

FIXTURE = '''
#[cfg(test)]
mod tests {
    macro_rules! case {
        ($check:ident) => {
            #[test]
            #[ignore = "needs a DuckDB 2 CLI"]
            fn $check() {}
        };
    }
    case!(one);
    case!(two);
}
'''

INTEGRATION = '''
const FIXTURE: &str = include_str!("fixtures/not_packaged.yaml");

#[test]
#[ignore = "needs uv"]
fn a_uv_step_runs() {}
'''

EMBED = '''
const SCRIPT: &str = include_str!("../operators/a/a.py");

#[cfg(test)]
mod tests {
    const FIXTURE: &str = include_str!("../tests/fixtures/f.json");
}
'''

WORKFLOW = """jobs:
  build:
    steps:
      - run: cargo test --workspace
      - run: |
          set -euo pipefail
          cargo test --workspace --lib -- --include-ignored engine::extension_tests protocol_test
          cargo test --workspace --test uv_operator \\
            -- --include-ignored 2>&1 | tee log
"""

REVIEW = "# Review checklist\n\nThe shared standard.\n"
ROBOREV = "review_guidelines = '''\n# Review checklist\n\nThe shared standard.\n\n## arcform\n- a rule\n'''\n"

failures = []


def check(name, ok, detail=""):
    print(("ok    " if ok else "FAIL  ") + name)
    if not ok:
        failures.append(name)
        if detail:
            print("      " + detail.replace("\n", "\n      "))


def run(**replace):
    """Build the passing tree, apply `replace` (relative path -> new text, or
    None to delete), and run the check on it."""
    files = {
        "Cargo.toml": CARGO,
        "src/lib.rs": LIB,
        "src/engine.rs": ENGINE,
        "src/protocol_test/mod.rs": "mod fixture;\n",
        "src/protocol_test/fixture.rs": FIXTURE,
        "src/operator.rs": EMBED,
        "operators/a/a.py": "print(1)\n",
        "tests/uv_operator.rs": INTEGRATION,
        "skills/using/SKILL.md": "# skill\n",
        "skills/using/references/r.md": "ref\n",
        ".github/workflows/ci.yml": WORKFLOW,
        "REVIEW.md": REVIEW,
        ".roborev.toml": ROBOREV,
    }
    for k, v in replace.items():
        k = k.replace("__", "/").replace("DOT", ".")
        if v is None:
            files.pop(k, None)
        else:
            files[k] = v
    with tempfile.TemporaryDirectory() as d:
        d = Path(d)
        for rel, text in files.items():
            (d / rel).parent.mkdir(parents=True, exist_ok=True)
            (d / rel).write_text(text)
        p = subprocess.run([sys.executable, "-I", str(CHECK), "--root", str(d)],
                           capture_output=True, text=True)
        return p.returncode, p.stdout + p.stderr


def expect(name, code, out, want_code, *want):
    ok = code == want_code and all(w in out for w in want)
    check(name, ok, f"exit {code}\n{out}")


code, out = run()
expect("the passing tree passes; a macro's tests count once", code, out, 0, "3 ignored tests run in CI")

wf = WORKFLOW.replace(" engine::extension_tests protocol_test", " protocol_test")
code, out = run(**{"DOTgithub__workflows__ci.yml": wf})
expect("an ignored lib test no filter selects is refused", code, out, 1,
       "src/engine.rs", "engine::extension_tests::real_duckdb_answers", "--lib")

wf = WORKFLOW.replace("--lib -- --include-ignored", "--lib --")
code, out = run(**{"DOTgithub__workflows__ci.yml": wf})
expect("a filter without --include-ignored does not count", code, out, 1, "real_duckdb_answers")

wf = WORKFLOW.replace("--test uv_operator", "--test splink")
code, out = run(**{"DOTgithub__workflows__ci.yml": wf})
expect("an ignored integration test run under another target is refused", code, out, 1,
       "tests/uv_operator.rs", "a_uv_step_runs", "--test uv_operator")

wf = WORKFLOW.replace("engine::extension_tests protocol_test", "engine::extension_tests protocol_test::fixture::tests::one")
code, out = run(**{"DOTgithub__workflows__ci.yml": wf})
expect("a filter naming one of a macro's tests does not cover them", code, out, 1,
       "protocol_test::fixture::tests::<macro-generated>")
wf = WORKFLOW.replace("engine::extension_tests protocol_test", "engine::extension_tests")
code, out = run(**{"DOTgithub__workflows__ci.yml": wf})
expect("a macro's tests with no filter on their module are refused", code, out, 1,
       "protocol_test::fixture::tests::<macro-generated>")

wf = WORKFLOW.replace("protocol_test\n", "protocol_test --skip real_duckdb\n")
code, out = run(**{"DOTgithub__workflows__ci.yml": wf})
expect("a test --skip leaves out is refused", code, out, 1, "real_duckdb_answers")

wf = WORKFLOW.replace("--include-ignored engine::extension_tests protocol_test",
                      "--include-ignored --exact engine::extension_tests protocol_test")
code, out = run(**{"DOTgithub__workflows__ci.yml": wf})
expect("--exact needs the whole name", code, out, 1, "real_duckdb_answers")

engine = ENGINE.replace('"needs a DuckDB 2 CLI"', '"not run by CI: needs a GPU"')
wf = WORKFLOW.replace(" engine::extension_tests protocol_test", " protocol_test")
code, out = run(**{"src__engine.rs": engine, "DOTgithub__workflows__ci.yml": wf})
expect("a reason starting 'not run by CI:' excuses a test", code, out, 0, "1 marked")

code, out = run(**{"src__engine.rs": ENGINE.replace("#[test]\n    #[ignore", "#[tokio::test]\n    #[ignore")})
expect("#[tokio::test] is a test", code, out, 0, "3 ignored tests")
wf = WORKFLOW.replace(" engine::extension_tests protocol_test", " protocol_test")
code, out = run(**{"src__engine.rs": ENGINE.replace("#[test]\n    #[ignore", "#[tokio::test]\n    #[ignore"),
                   "DOTgithub__workflows__ci.yml": wf})
expect("an uncovered #[tokio::test] is refused", code, out, 1, "real_duckdb_answers")

code, out = run(**{"tests__nested__helper.rs": "#[test]\n#[ignore]\nfn stray() {}\n"})
expect("an ignored test outside a test target is refused", code, out, 1, "tests/nested/helper.rs")

code, out = run(**{"Cargo.toml": CARGO.replace(', "/operators/a/a.py"', "")})
expect("an embedded file left out of include is refused", code, out, 1,
       "src/operator.rs", "operators/a/a.py")

code, out = run(**{"Cargo.toml": CARGO.replace('"/skills/**", ', "")})
expect("a skill file left out of include is refused", code, out, 1, "skills/using/SKILL.md")

code, out = run(**{"Cargo.toml": CARGO.replace('"/skills/**", ', '"/skills/*/SKILL.md", ')})
expect("a skill reference left out of include is refused", code, out, 1, "skills/using/references/r.md")

code, out = run(**{"skills__README.md": "maintainer notes\n",
                   "Cargo.toml": CARGO.replace('"/skills/**", ', '"/skills/using/**", ')})
expect("a file build.rs does not embed is not required", code, out, 0)

code, out = run(**{"src__operator.rs": EMBED + "\n#[cfg(test)]\nmod reference;\n",
                   "src__operator__reference.rs": 'const F: &str = include_str!("../../tests/fixtures/f.json");\n',
                   "src__operator__reference__deep.rs": 'const G: &str = include_str!("../../../tests/g.json");\n'})
expect("an embed in a file declared #[cfg(test)] mod name; is not required", code, out, 0)
code, out = run(**{"src__operator.rs": EMBED + "\nmod reference;\n",
                   "src__operator__reference.rs": 'const F: &str = include_str!("../../tests/fixtures/f.json");\n'})
expect("an embed in an out-of-line module compiled into the crate is required", code, out, 1,
       "src/operator/reference.rs", "tests/fixtures/f.json")

wf = WORKFLOW.replace("engine::extension_tests protocol_test\n", "engine::extension_tests protocol_test --skip one\n")
code, out = run(**{"DOTgithub__workflows__ci.yml": wf})
expect("a --skip that may take one of a macro's tests leaves them uncovered", code, out, 1,
       "protocol_test::fixture::tests::<macro-generated>")

code, out = run(**{"src__operator.rs": 'const X: &str = include_str!("../../outside.txt");\n'})
expect("an embed outside the package root is refused", code, out, 1, "outside the package root")

code, out = run(**{"REVIEW.md": REVIEW.replace("shared standard", "shared standard, amended")})
expect("review guidelines that no longer carry REVIEW.md are refused", code, out, 1, ".roborev.toml", "REVIEW.md")

code, out = run(**{"DOTroborevDOTtoml": "[kata_context]\nmode = \"open\"\n"})
expect("a .roborev.toml with no review_guidelines leaves REVIEW.md to roborev", code, out, 0)

code, out = run(**{"src__engine.rs": ENGINE + "\n}\n"})
expect("an unbalanced file is an error, not a pass", code, out, 2, "unbalanced")

if failures:
    print(f"\n{len(failures)} case(s) failed")
    sys.exit(1)
print("\nevery case behaved")
