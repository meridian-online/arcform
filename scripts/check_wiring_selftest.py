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

LIB = "mod engine;\nmod operator;\nmod protocol_test;\n"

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

# Files grouped into one target: `autotests = false` and a root that declares them.
GROUPED = {
    "Cargo.toml": CARGO + 'autotests = false\n\n[features]\ndefault = ["cli"]\ncli = []\n\n[[test]]\nname = "tools"\n'
                          'path = "tests/tools.rs"\nrequired-features = ["cli"]\n',
    "tests__tools.rs": "mod common;\nmod uv_operator;\n",
    "tests__common__mod.rs": "pub fn help() {}\n",
}
TOOLS = "--test tools uv_operator::"


def grouped(tool=TOOLS, **replace):
    wf = WORKFLOW.replace("--test uv_operator", tool)
    return run(**{**GROUPED, "DOTgithub__workflows__ci.yml": wf, **replace})


code, out = grouped()
expect("a file declared by a target's root is that target's module", code, out, 0, "3 ignored tests")
code, out = grouped("--test tools")
expect("a target run whole covers its modules", code, out, 0, "3 ignored tests")
code, out = grouped("--test tools common::")
expect("an ignored test in a grouped file no filter selects is refused", code, out, 1,
       "tests/uv_operator.rs", "uv_operator::a_uv_step_runs", "--test tools")
FULL = "uv_operator::a_uv_step_runs"
wf = WORKFLOW.replace("--test uv_operator \\\n            -- --include-ignored",
                      f"--test tools -- --include-ignored --exact {FULL} --skip SKIPPED")
for skip, want in (("uv_operator::", 0), (FULL, 1)):
    code, out = run(**{**GROUPED, "DOTgithub__workflows__ci.yml": wf.replace("SKIPPED", skip)})
    expect(f"--exact with --skip {skip} {'leaves the test out' if want else 'skips nothing'}", code, out, want)
code, out = grouped("--no-default-features --test tools uv_operator::")
expect("a target whose required feature is off does not run its tests", code, out, 1,
       "a_uv_step_runs", "features: cli")
code, out = grouped(**{"tests__stray.rs": "#[test]\nfn never_compiled() {}\n"})
expect("a test file no target declares is refused", code, out, 1, "tests/stray.rs", "no test target compiles it")
code, out = grouped("--test tools uv_operator:: uv_operatr::")
expect("a filter that names no test is refused", code, out, 1, "uv_operatr::", "names no test")
code, out = grouped(**{"tests__tools.rs": GROUPED["tests__tools.rs"] + "mod other;\n",
                       "tests__other.rs": "#[test]\nfn other() {}\n",
                       "tests__uv_operator.rs": INTEGRATION.replace(
    "fn a_uv_step_runs() {}", "fn a_uv_step_runs() { unsafe { std::env::set_var(\"A\", \"b\") } }")})
expect("a grouped file that sets an environment variable is refused", code, out, 1,
       "tests/uv_operator.rs:6", "set_var")
code, out = run(**{"tests__uv_operator.rs": INTEGRATION.replace(
    "fn a_uv_step_runs() {}", "fn a_uv_step_runs() { unsafe { std::env::set_var(\"A\", \"b\") } }")})
expect("a file with a target of its own may set one", code, out, 0)
code, out = grouped(**{"DOTgithub__workflows__more.yml": "jobs:\n  a:\n    steps:\n"
                       "      - run: cargo test --test tools uv_operator:: -- --include-ignored\n"})
expect("a filter's colon in a one-line run: is refused", code, out, 1, "more.yml:4", "invalid YAML")
SET_VAR = "#[test]\nfn sets_one() { unsafe { std::env::set_var(\"A\", \"b\") } }\n"
code, out = grouped(**{"tests__tools.rs": GROUPED["tests__tools.rs"] + SET_VAR})
expect("a test in a grouping root that sets one is refused", code, out, 1, "tests/tools.rs:4", "set_var")
code, out = grouped(**{"tests__tools.rs": GROUPED["tests__tools.rs"] + '#[cfg(not(feature = "cli"))]\nmod never;\n',
                       "tests__never.rs": "#[test]\nfn unreachable() {}\n"})
expect("a file declared under a gate its target rules out is refused", code, out, 1,
       "tests/never.rs", "nothing in it is ever compiled")
PLAIN = "#[test]\nfn plain() {}\n"
for name, command, want in (
        ("a misspelt filter over every target is refused", "cargo test --workspace -- plian::", 1),
        ("a misspelt filter over --tests is refused", "cargo test --tests -- plian::", 1),
        ("a filter over every target that names a test passes", "cargo test --workspace -- plain::", 0),
        ("--ignored on a file with no ignored test is refused", "cargo test --test tools -- --ignored plain::", 1),
        ("--include-ignored on one runs its tests", "cargo test --test tools -- --include-ignored plain::", 0),
        ("a filter whose every test is skipped is refused", "cargo test --test tools -- plain:: --skip plain::", 1)):
    code, out = grouped(**{"tests__tools.rs": GROUPED["tests__tools.rs"] + "mod plain;\n", "tests__plain.rs": PLAIN,
                           "DOTgithub__workflows__more.yml": f"jobs:\n  a:\n    steps:\n      - run: |\n          {command}\n"})
    expect(name, code, out, want, *(["names no test"] if want else []))
MORE = "jobs:\n  a:\n    steps:\n      - run: "
for name, command, want, text in (
        ("a misspelt filter in a single-quoted run: is refused", "'cargo test --test tools uv_operatr::'", 1, "names no test"),
        ("a misspelt filter in a double-quoted run: is refused", '"cargo test --test tools uv_operatr::"', 1, "names no test"),
        ("a quoted run: that names a test passes", '"cargo test --test tools -- --include-ignored uv_operator::"', 0, ""),
        ("a command whose quotes do not close is an error", "|\n          cargo test --test tools 'uv", 2, "cannot read"),
        ("printed text over several lines that names a command is an error",
         '|\n          echo "run\n          cargo test --test tools\n          "', 2, "cannot read"),
        ("cargo and test may stand further apart", "cargo  test --lib enginee", 1, "the filter enginee"),
        ("the second command of a line is read too",
         "cargo test --test tools -- --include-ignored uv_operator:: && cargo test --lib enginee", 1, "names no test"),
        ("a command after an assignment and before a redirect is read",
         "|\n          A=1 cargo test --lib enginee 2>&1 | tee log", 1, "the filter enginee"),
        ("a command printed and not run is not read", 'echo "cargo test --lib enginee"', 0, ""),
        ("a plain run: over two lines is one command", "cargo test --lib\n          enginee", 1, "the filter enginee"),
        ("--exact with a macro's module names no test", "cargo test --lib -- --exact --include-ignored protocol_test::fixture::tests", 1,
         "names no test"),
        ("a name past a macro's module is not taken on trust",
         "cargo test --lib -- --include-ignored protocol_test::fixture::tests::twoo", 1, "names no test")):
    code, out = run(**{**GROUPED, "DOTgithub__workflows__ci.yml": WORKFLOW.replace("--test uv_operator", TOOLS),
                       "DOTgithub__workflows__more.yml": MORE + command + "\n"})
    expect(name, code, out, want, text)
code, out = grouped("--test tools common::", **{"DOTgithub__workflows__more.yml":
                    "jobs:\n  a:\n    steps:\n      - name: cargo test --test tools -- --include-ignored\n        run: true\n"})
expect("a step's name covers nothing", code, out, 1, "uv_operator::a_uv_step_runs")
for name, script in (
        ("a command that only lists tests covers none", "cargo test --test tools -- --list --ignored"),
        ("a command that only builds tests covers none", "cargo test --no-run --test tools -- --ignored")):
    code, out = grouped("--test tools common::", **{"DOTgithub__workflows__more.yml": MORE + "|\n          " + script + "\n"})
    expect(name, code, out, 1, "uv_operator::a_uv_step_runs")
for name, line in (("a heredoc", "cat <<EOF\n          text\n          EOF"),
                   ("a quoted <<", "echo 'VALUE<<EOF' >> \"$GITHUB_ENV\"")):
    for then, want, text in (("cargo test --lib enginee", 2, "a step of its own"), ("true", 0, "")):
        code, out = run(**{"DOTgithub__workflows__more.yml": MORE + f"|\n          {line}\n          {then}\n"})
        expect(f"{name} in a step that runs `{then}` is {'refused' if want else 'fine'}", code, out, want, text)
for flag in ("--doc", "--examples", "--example=e", "--bench b"):
    code, out = grouped("--test tools common::", **{"DOTgithub__workflows__more.yml":
                        MORE + f"cargo test {flag} -- --ignored\n"})
    expect(f"{flag} covers no integration test", code, out, 1, "uv_operator::a_uv_step_runs")
code, out = run(**{"DOTgithub__workflows__more.yml": MORE + "cargo test --doc some_item\n"})
expect("a filter on documentation tests is not judged", code, out, 0)
code, out = run(**{"src__lib.rs": LIB.replace("mod engine;\n", "")})
expect("a source file no module declares is refused, with its filter", code, out, 1,
       "src/engine.rs: neither the library nor the binary compiles it", "the filter engine::extension_tests")
AT_PATH = {"tests__tools.rs": GROUPED["tests__tools.rs"] + '#[path = "elsewhere/real.rs"]\nmod named;\n',
           "tests__elsewhere__real.rs": PLAIN}
code, out = grouped(**AT_PATH)
expect("a file a #[path] names is compiled", code, out, 0)
code, out = grouped(**{**AT_PATH, "tests__named.rs": PLAIN})
expect("the usual file beside a #[path] is not", code, out, 1, "tests/named.rs", "no test target compiles it")
code, out = grouped(**{"tests__tools.rs": None})
expect("a target whose root is missing is refused", code, out, 1, "tests/tools.rs", "not there")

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
                   "src__operator__reference.rs": 'const F: &str = include_str!("../../tests/fixtures/f.json");\nmod deep;\n',
                   "src__operator__reference__deep.rs": 'const G: &str = include_str!("../../../tests/g.json");\n'})
expect("an embed in a file declared #[cfg(test)] mod name; is not required", code, out, 0)
code, out = run(**{"src__operator.rs": EMBED + "\nmod reference;\n",
                   "src__operator__reference.rs": 'const F: &str = include_str!("../../tests/fixtures/f.json");\n'})
expect("an embed in an out-of-line module compiled into the crate is required", code, out, 1,
       "src/operator/reference.rs", "tests/fixtures/f.json")

code, out = run(**{"src__lib.rs": LIB + '#[cfg(test)]\n#[path = "operator.rs"]\nmod operator_tests;\n',
                   "Cargo.toml": CARGO.replace(', "/operators/a/a.py"', "")})
expect("an embed in a file compiled into the crate and its tests is required", code, out, 1, "operators/a/a.py")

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

FEATURES = '\n[features]\ndefault = ["cli"]\ncli = ["http", "dep:clap"]\nhttp = []\nx = ["cli"]\n'
GATED = ENGINE.replace("    fn runs_everywhere() {}\n", """    fn runs_everywhere() {}

    #[cfg(GATE)]
    mod gated {
        #[test]
        #[ignore = "needs a service"]
        fn gated_one() {}
    }
""")
LIB_LINE = "cargo test --workspace --lib -- --include-ignored"


def gated(gate, flags=""):
    return run(**{"Cargo.toml": CARGO + FEATURES, "src__engine.rs": GATED.replace("GATE", gate),
                  "DOTgithub__workflows__ci.yml": WORKFLOW.replace(LIB_LINE, LIB_LINE.replace(" --lib", f" --lib{flags}"))})


code, out = gated('feature = "x"')
expect("an ignored test gated on a feature no command turns on is refused", code, out, 1,
       "engine::extension_tests::gated::gated_one", "features: x")
for flags in (" --features x", " -F x", " --features=cli,x", " -Fx", " --all-features"):
    code, out = gated('feature = "x"', flags)
    expect(f"a feature turned on by{flags} lets the command run the test", code, out, 0, "4 ignored tests run")
code, out = gated('feature = "http"')
expect("a feature a default pulls in is on", code, out, 0, "4 ignored tests run")
code, out = gated('feature = "http"', " --no-default-features")
expect("--no-default-features turns the defaults off", code, out, 1, "gated_one", "features: http")
code, out = gated('feature = "cli"', " --no-default-features --features x")
expect("a feature another feature pulls in is on", code, out, 0, "4 ignored tests run")
code, out = gated('not(feature = "x")', " --features x")
expect("a test gated off by a feature the command turns on is refused", code, out, 1, "gated_one")
code, out = gated('not(feature = "x")', " --all-features")
expect("--all-features turns on every feature, so not(feature) is off", code, out, 1, "gated_one")
code, out = gated('feature = "typo"', " --all-features")
expect("--all-features does not turn on a feature Cargo.toml lacks", code, out, 1, "gated_one", "features: typo")
code, out = gated('all(unix, any(feature = "x", feature = "nope"))', " -F x")
expect("a gate this check does not decide counts as met", code, out, 0, "4 ignored tests run")

code, out = run(**{"src__lib.rs": LIB + '#[cfg(feature = "x")]\nmod gated;\n',
                   "src__gated.rs": '#[test]\n#[ignore = "needs a service"]\nfn one() {}\n',
                   "DOTgithub__workflows__ci.yml": WORKFLOW.replace("protocol_test\n", "protocol_test gated\n")})
expect("a file declared under a feature gate carries it", code, out, 1, "src/gated.rs", "features: x")
code, out = run(**{"src__lib.rs": LIB + '#[cfg(feature = "x")]\nmod gated;\n',
                   "src__gated.rs": '#[test]\n#[ignore = "needs a service"]\nfn one() {}\n',
                   "Cargo.toml": CARGO + FEATURES,
                   "DOTgithub__workflows__ci.yml": WORKFLOW.replace("protocol_test\n", "protocol_test gated\n")
                   .replace(LIB_LINE, LIB_LINE.replace(" --lib", " --lib --features x"))})
expect("a file declared under a feature gate runs where the feature is on", code, out, 0, "4 ignored tests run")
code, out = run(**{"tests__uv_operator.rs": '#![cfg(feature = "x")]\n' + INTEGRATION})
expect("an integration test file gated with #![cfg(feature)] carries it", code, out, 1,
       "a_uv_step_runs", "features: x")

code, out = run(**{"src__operator.rs": EMBED + '\n#[cfg(any(test, feature = "mcp"))]\nmod more {\n'
                   '    const G: &str = include_str!("../tests/fixtures/g.json");\n}\n'})
expect("an embed under cfg(any(test, ...)) compiles into the crate and is required", code, out, 1,
       "src/operator.rs", "tests/fixtures/g.json")
code, out = run(**{"src__operator.rs": EMBED + '\n#[cfg(all(unix, test))]\nmod more {\n'
                   '    const G: &str = include_str!("../tests/fixtures/g.json");\n}\n'})
expect("an embed under cfg(all(test, ...)) is test code", code, out, 0)
code, out = run(**{"src__operator.rs": EMBED + '\n#[cfg(any(test, feature = "mcp"))]\n'
                   'const G: &str = include_str!("../tests/fixtures/g.json");\n'})
expect("an embed in an item under cfg(any(test, ...)) is required", code, out, 1, "tests/fixtures/g.json")
code, out = run(**{"src__operator.rs": EMBED + '\n#[cfg(test)]\nconst G: &str = include_str!("../tests/fixtures/g.json");\n'})
expect("an embed in an item gated #[cfg(test)] is test code", code, out, 0)
for text in ("fn f(x: u8) -> &'static str {" '\n    match x {\n        #[cfg(test)]\n        0 => "a",\n'
             '        _ => include_str!("../tests/fixtures/g.json"),\n    }\n}\n',
             'const A: &[&str] = &[#[cfg(test)] "a", include_str!("../tests/fixtures/g.json")];\n'):
    code, out = run(**{"src__operator.rs": EMBED + text})
    expect("a gate on an earlier arm or element does not reach a later embed", code, out, 1,
           "tests/fixtures/g.json")
code, out = run(**{"src__operator.rs": EMBED + '\n#[cfg(test)]\nconst R: Result<&str, ()> = '
                   'Ok(include_str!("../tests/fixtures/g.json"));\n'})
expect("a gated item's commas do not end its gate", code, out, 0)
G = 'include_str!("../tests/fixtures/g.json")'
for name, text, want in (
        ("an `if let` under a gate does not gate what follows it",
         f"fn f(o: Option<u8>) -> &'static str {{\n    #[cfg(test)]\n    if let Some(_) = o {{}}\n    {G}\n}}\n", 1),
        ("a gated struct with a const generic does not gate later items",
         f"#[cfg(test)]\nstruct S<const N: usize> {{ a: [u8; N] }}\nfn f() -> &'static str {{ {G} }}\n", 1),
        ("a gated const block holds its own gate only",
         f"fn f() {{\n    #[cfg(test)]\n    const {{ let _ = {G}; }}\n}}\nfn g() -> &'static str {{ {G} }}\n", 1),
        ("a gated const block is test code",
         f"fn f() {{\n    #[cfg(test)]\n    const {{ let _ = {G}; }}\n}}\n", 0),
        ("an ungated struct with a const generic leaves a later gated const to its gate",
         f"#[derive(Debug)]\nstruct S<const N: usize> {{ a: [u8; N] }}\n#[cfg(test)]\nconst X: &str = {G};\n", 0),
        ("a gated generic impl keeps its gate past the commas in its header",
         f"struct Foo<A, B>(A, B);\n#[cfg(test)]\nimpl<A, B> Foo<A, B> where A: Clone, {{\n"
         f"    fn f() -> &'static str {{ {G} }}\n}}\n", 0),
        ("a pub(crate) gated static is test code",
         f"#[cfg(test)]\npub(crate) static X: &str = {G};\n", 0)):
    code, out = run(**{"src__operator.rs": EMBED + text})
    expect(name, code, out, want, *(["tests/fixtures/g.json"] if want else []))
code, out = run(**{"src__operator.rs": EMBED + '\n#[cfg(test)]\nconst fn f() -> u8 { 1 }\n'
                   'static G: &str = include_str!("../tests/fixtures/g.json");\n'})
expect("a gated const fn's gate ends with its body", code, out, 1, "tests/fixtures/g.json")
code, out = run(**{"src__operator.rs": '#![cfg(test)]\nconst G: &str = include_str!("../tests/fixtures/g.json");\n'})
expect("an embed in a file gated #![cfg(test)] is test code", code, out, 0)

code, out = run(**{"src__engine.rs": ENGINE + "\n}\n"})
expect("an unbalanced file is an error, not a pass", code, out, 2, "unbalanced")

# cargo nextest run commands are checked alongside cargo test.
code, out = run(**{
    ".github/workflows/ci.yml": """jobs:
  build:
    steps:
      - run: cargo nextest run --workspace --no-fail-fast --partition count:${{ matrix.shard }}/2
      - run: |
          cargo nextest run --workspace --lib --run-ignored all -- engine::extension_tests protocol_test
          cargo nextest run --workspace --test uv_operator --run-ignored=all
"""
})
expect("cargo nextest run with --run-ignored all and --partition passes", code, out, 0)

code, out = run(**{
    ".github/workflows/ci.yml": """jobs:
  build:
    steps:
      - run: cargo nextest run --workspace --no-fail-fast
      - run: |
          cargo nextest run --workspace --lib -- engine::extension_tests protocol_test
          cargo nextest run --workspace --test uv_operator --run-ignored all
"""
})
expect("cargo nextest run without --run-ignored does not cover ignored tests", code, out, 1, "real_duckdb_answers")

code, out = run(**{
    ".github/workflows/ci.yml": """jobs:
  build:
    steps:
      - run: cargo nextest run --workspace --no-fail-fast
      - run: |
          cargo nextest run --workspace --lib --run-ignored all -- engine::extension_tests protocol_test
          cargo nextest run --workspace --test uv_operator --run-ignored only -- a_uv_step_runs
"""
})
expect("cargo nextest run with --run-ignored only covers ignored tests", code, out, 0)

code, out = run(**{
    ".github/workflows/ci.yml": """jobs:
  build:
    steps:
      - run: cargo nextest run --workspace --no-fail-fast
      - run: |
          cargo nextest run --workspace --lib --run-ignored all -- engine::extension_tests protocol_test
          cargo nextest run --workspace --test uv_operator --run-ignored all -- no_such_nextest_filter
"""
})
expect("a misspelt filter in cargo nextest run is refused", code, out, 1, "no_such_nextest_filter")

code, out = run(**{
    ".github/workflows/ci.yml": """jobs:
  build:
    steps:
      - run: cargo nextest run --workspace --no-run
      - run: |
          cargo nextest run --workspace --lib --run-ignored all -- engine::extension_tests protocol_test
          cargo nextest run --workspace --test uv_operator --run-ignored all --no-run
"""
})
expect("cargo nextest run --no-run covers no tests", code, out, 1, "a_uv_step_runs")

code, out = run(**{
    ".github/workflows/ci.yml": WORKFLOW + """
      - run: |
          cat <<EOF
          hello
          EOF
          cargo nextest run --lib enginee
"""
})
expect("a heredoc in a step that runs `cargo nextest run` is refused", code, out, 2)

code, out = run(**{
    ".github/workflows/ci.yml": WORKFLOW + """
      - run: |
          cargo nextest run --workspace --test uv_operator --run-ignored all -E 'test(a_uv_step_runs)'
"""
})
expect("a nextest filterset (-E) is refused rather than read as no filter", code, out, 2, "filterset")

if failures:
    print(f"\n{len(failures)} case(s) failed")
    sys.exit(1)
print("\nevery case behaved")
