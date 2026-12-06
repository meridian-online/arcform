#!/usr/bin/env python3
"""Two pieces of wiring a review should never have to catch: every #[ignore]d
test is run somewhere in CI, and every file the crate embeds is in the package.

1. An #[ignore]d test runs only where a workflow asks for it with
   `--include-ignored` (or `--ignored`). A new ignored test, a renamed module or
   a moved file can leave a test that no job ever executes, and `cargo test`
   reports it as `ignored`, which reads like a decision. This reads each Rust
   file under src/ and tests/, finds every #[test] carrying #[ignore], works
   out the name libtest gives it, and requires some `cargo test` command in
   .github/workflows/ that runs ignored tests to select it: the right target
   (`--lib` for src/, `--test <name>` for tests/<name>.rs) and a filter that
   matches. A test CI deliberately leaves alone says so in its reason, which
   then starts `not run by CI:` and gives the why:

       #[ignore = "not run by CI: needs a GPU"]

2. `include_str!`, `include_bytes!` and `include!` read files at compile time,
   so each file one of them names outside test code (src/ and build.rs;
   tests/ is never packaged) must be in Cargo.toml's
   `include` list, or the published crate does not build. So must every file
   build.rs embeds from skills/. CI's `package` job finds the same fault by
   building the packaged crate, tens of minutes in; this finds it in a second.

3. roborev reads REVIEW.md, the review standard shared across Meridian's
   repos, only when .roborev.toml sets no `review_guidelines`. This repo sets
   them, for its own recurring findings, so they must hold REVIEW.md whole:
   when REVIEW.md changes, its copy there changes with it.

Stdlib only and build-free. It reads the Rust sources with a small lexer that
skips comments and string literals, so a `#[ignore]` quoted in a doc comment
does not count. A test a macro generates (`fn $name`) is matched by its
module: some filter must select the whole module it is written in.

    python3 -I scripts/check_wiring.py [--root DIR]

    exit 0  every ignored test runs in CI, every embedded file is packaged
            and the review guidelines carry REVIEW.md
    exit 1  a test or a file is named, with what to change
    exit 2  a file could not be read or parsed
"""

import argparse
import re
import shlex
import sys
import tomllib
from pathlib import Path, PurePosixPath

JUSTIFIED = "not run by CI:"


class Fault(Exception):
    pass


# ---------------------------------------------------------------- Rust lexer

IDENT = re.compile(r"[A-Za-z_][A-Za-z0-9_]*")
RAW_STR = re.compile(r'(?:br|cr|r)(#*)"')
NUMBER = re.compile(r"[0-9][0-9A-Za-z_]*")


def lex(text):
    """Tokens as (kind, value, line): kind is ident, str, or punct. Comments,
    character literals, lifetimes and numbers are dropped; a string token's
    value is its contents, escapes left as written."""
    out = []
    i, n, line = 0, len(text), 1
    while i < n:
        c = text[i]
        if c == "\n":
            line += 1
            i += 1
        elif c.isspace():
            i += 1
        elif text.startswith("//", i):
            j = text.find("\n", i)
            i = n if j < 0 else j
        elif text.startswith("/*", i):
            depth, i = 1, i + 2
            while i < n and depth:
                if text.startswith("/*", i):
                    depth, i = depth + 1, i + 2
                elif text.startswith("*/", i):
                    depth, i = depth - 1, i + 2
                else:
                    line += text[i] == "\n"
                    i += 1
        elif (m := RAW_STR.match(text, i)) and (i == 0 or not (text[i - 1].isalnum() or text[i - 1] == "_")):
            close = '"' + m.group(1)
            start = m.end()
            j = text.find(close, start)
            if j < 0:
                raise Fault(f"unterminated raw string at line {line}")
            out.append(("str", text[start:j], line))
            line += text.count("\n", i, j)
            i = j + len(close)
        elif c == '"' or (c in "bc" and text.startswith('"', i + 1) and (i == 0 or not (text[i - 1].isalnum() or text[i - 1] == "_"))):
            start = i + 1 if c == '"' else i + 2
            j = start
            while j < n and text[j] != '"':
                j += 2 if text[j] == "\\" else 1
            if j >= n:
                raise Fault(f"unterminated string at line {line}")
            out.append(("str", text[start:j], line))
            line += text.count("\n", i, j)
            i = j + 1
        elif c == "'":
            # A char literal ('a', '\n', '\u{1F600}', '{') or a lifetime/label ('a, 'static).
            if text.startswith("\\", i + 1):
                j = i + 2
                while j < n and text[j] != "'":
                    j += 1
                i = j + 1
            elif i + 2 < n and text[i + 2] == "'":
                i += 3
            else:
                m = IDENT.match(text, i + 1)
                i = m.end() if m else i + 1
        elif c.isdigit():
            m = NUMBER.match(text, i)
            i = m.end() if m else i + 1
        elif (m := IDENT.match(text, i)):
            word = m.group(0)
            if word == "r" and text.startswith("#", m.end()) and (m2 := IDENT.match(text, m.end() + 1)):
                word, end = m2.group(0), m2.end()  # raw identifier r#type
            else:
                end = m.end()
            out.append(("ident", word, line))
            i = end
        else:
            out.append(("punct", c, line))
            i += 1
    return out


# ------------------------------------------------------------ Rust structure


def attr_kind(tokens):
    """What an attribute's tokens (inside #[...]) mean to this check."""
    words = [v for k, v in tokens if k == "ident"]
    if not words:
        return set()
    kinds = set()
    head = []
    for k, v in tokens:  # the attribute's path: idents joined by ::
        if k == "ident" or v == ":":
            head.append(v)
        else:
            break
    path = "".join(head).replace("::", " ").split()
    if path and path[-1] == "test":
        kinds.add("test")
    if words[0] == "ignore":
        kinds.add("ignore")
    if words[0] == "cfg_attr" and "ignore" in words[1:]:
        kinds.add("ignore")
    if words[0] == "cfg" and "test" in words and "not" not in words:
        kinds.add("cfg_test")
    return kinds


def ignore_reason(tokens):
    if tokens and tokens[0][1] == "ignore":
        for k, v, *_ in tokens:
            if k == "str":
                return v
    return None


def scan(path, rel):
    """Walk one Rust file. Returns (tests, embeds, test_mods): tests as dicts
    with mods, name (None for a macro's $name), ignored, reason, line; embeds
    as (macro, literal path, line) outside test code; test_mods as the inline
    module path of each out-of-line `mod name;` compiled only under test."""
    toks = lex(path.read_text(encoding="utf-8"))
    tests, embeds, test_mods = [], [], []
    # Each frame: (is_mod, name, test_only)
    stack = [(False, None, False)]
    pending = []  # attributes waiting for their item: list of (kinds, reason)
    fn = None  # (name, attrs) between `fn` and its body
    mod = None  # (name, attrs) between `mod NAME` and `{`
    i, n = 0, len(toks)

    def test_only():
        return stack[-1][2]

    while i < n:
        k, v, ln = toks[i]
        if v == "#" and k == "punct":
            inner = i + 1 < n and toks[i + 1][1] == "!"
            j = i + (2 if inner else 1)
            if j < n and toks[j][1] == "[":
                depth, j = 1, j + 1
                start = j
                while j < n and depth:
                    if toks[j][1] == "[" and toks[j][0] == "punct":
                        depth += 1
                    elif toks[j][1] == "]" and toks[j][0] == "punct":
                        depth -= 1
                    j += 1
                body = [(t[0], t[1]) for t in toks[start:j - 1]]
                kinds = attr_kind(body)
                if inner:
                    if "cfg_test" in kinds:
                        is_mod, name, _ = stack[-1]
                        stack[-1] = (is_mod, name, True)
                else:
                    pending.append((kinds, ignore_reason(body), ln))
                i = j
                continue
        if k == "ident" and v == "mod" and i + 1 < n and toks[i + 1][0] == "ident":
            mod = (toks[i + 1][1], pending)
            pending = []
            i += 2
            continue
        if k == "ident" and v == "fn":
            if i + 1 < n and toks[i + 1][0] == "ident":
                name, i = toks[i + 1][1], i + 2
            elif i + 2 < n and toks[i + 1][1] == "$" and toks[i + 2][0] == "ident":
                name, i = None, i + 3
            else:
                i += 1
                continue
            fn = (name, pending, ln)
            pending = []
            continue
        if k == "ident" and v in ("include_str", "include_bytes", "include") and i + 2 < n \
                and toks[i + 1][1] == "!" and toks[i + 2][1] == "(":
            if i + 3 < n and toks[i + 3][0] == "str" and not test_only():
                embeds.append((v, toks[i + 3][1], ln))
            i += 3
            continue
        if k == "punct" and v == "{":
            parent_test = test_only()
            if mod is not None:
                name, attrs = mod
                cfg = any("cfg_test" in a[0] for a in attrs)
                stack.append((True, name, parent_test or cfg))
                mod = None
            elif fn is not None:
                name, attrs, fn_line = fn
                kinds = set().union(*(a[0] for a in attrs)) if attrs else set()
                if "test" in kinds:
                    reason = next((a[1] for a in attrs if "ignore" in a[0]), None)
                    tests.append({
                        "mods": [f[1] for f in stack if f[0]],
                        "name": name,
                        "ignored": "ignore" in kinds,
                        "reason": reason,
                        "line": fn_line,
                    })
                stack.append((False, None, parent_test or "test" in kinds or "cfg_test" in kinds))
                fn = None
            else:
                cfg = any("cfg_test" in a[0] for a in pending)
                stack.append((False, None, parent_test or cfg))
            pending = []
            i += 1
            continue
        if k == "punct" and v == "}":
            if len(stack) == 1:
                raise Fault(f"{rel}:{ln}: unbalanced '}}'")
            stack.pop()
            pending, fn, mod = [], None, None
            i += 1
            continue
        if k == "punct" and v == ";":
            if mod is not None and (test_only() or any("cfg_test" in a[0] for a in mod[1])):
                test_mods.append([f[1] for f in stack if f[0]] + [mod[0]])
            pending, fn, mod = [], None, None
        i += 1
    if len(stack) != 1:
        raise Fault(f"{rel}: unbalanced braces ({len(stack) - 1} left open)")
    return tests, embeds, test_mods


def module_dir(rel):
    """The folder a file's out-of-line child modules live in."""
    p = PurePosixPath(rel)
    if p.name in ("lib.rs", "main.rs", "mod.rs", "build.rs"):
        return p.parent
    return p.parent / p.stem


def target_of(rel):
    """(target, module path) for a Rust file: ('lib', [...]) for src/,
    ('test:<name>', []) for tests/<name>.rs, None for anything else."""
    parts = PurePosixPath(rel).parts
    if parts[0] == "src":
        if parts[1:] in (("lib.rs",), ("main.rs",)):
            return ("lib" if parts[1] == "lib.rs" else "bin", [])
        mods = list(parts[1:])
        last = mods.pop()
        if last != "mod.rs":
            mods.append(last[:-3])
        return ("lib", mods)
    if parts[0] == "tests" and len(parts) == 2:
        return (f"test:{parts[1][:-3]}", [])
    return None


# ----------------------------------------------------- workflow cargo tests

CARGO_VALUE_FLAGS = {
    "-p", "--package", "--features", "-F", "--bin", "--test", "--example", "--bench",
    "--manifest-path", "--target-dir", "--target", "-j", "--jobs", "--profile",
    "--exclude", "--message-format", "--color", "--config", "-Z",
}
HARNESS_VALUE_FLAGS = {"--skip", "--test-threads", "--format", "--color", "--logfile", "-Z", "--shuffle-seed"}


def cargo_test_commands(text):
    """Every `cargo test ...` command in a workflow, continuation lines joined
    and cut at the first shell operator or redirect."""
    joined = re.sub(r"\\\n\s*", " ", text)
    cmds = []
    for raw in joined.splitlines():
        at = raw.find("cargo test")
        if at < 0 or raw.lstrip().startswith("#"):
            continue
        try:
            words = shlex.split(raw[at:], comments=True)
        except ValueError:
            continue
        cut = []
        for w in words:
            if w in ("|", "||", "&&", ";") or re.match(r"^\d?[<>]", w):
                break
            cut.append(w)
        cmds.append(cut[2:])
    return cmds


def parse_cargo_test(args):
    """What one `cargo test` runs: targets (None for cargo's default set),
    whether ignored tests run, the name filters, --exact and the --skip list."""
    targets, filters, skips = set(), [], []
    explicit = False
    ignored = exact = False
    try:
        split = args.index("--")
    except ValueError:
        split = len(args)
    pre, post = args[:split], args[split + 1:]
    i = 0
    while i < len(pre):
        a = pre[i]
        if a == "--lib":
            targets.add("lib"); explicit = True
        elif a in ("--bins",):
            targets.add("bin"); explicit = True
        elif a == "--bin":
            targets.add("bin"); explicit = True; i += 1
        elif a == "--test":
            targets.add(f"test:{pre[i + 1]}"); explicit = True; i += 1
        elif a in ("--tests", "--all-targets"):
            targets.add("*"); explicit = True
        elif a.startswith("--test="):
            targets.add("test:" + a.split("=", 1)[1]); explicit = True
        elif a in CARGO_VALUE_FLAGS:
            i += 1
        elif a.startswith("-"):
            pass
        else:
            filters.append(a)
        i += 1
    i = 0
    while i < len(post):
        a = post[i]
        if a in ("--include-ignored", "--ignored"):
            ignored = True
        elif a == "--exact":
            exact = True
        elif a == "--skip":
            skips.append(post[i + 1]); i += 1
        elif a in HARNESS_VALUE_FLAGS:
            i += 1
        elif a.startswith("-"):
            pass
        else:
            filters.append(a)
        i += 1
    return {"targets": targets if explicit else None, "ignored": ignored,
            "filters": filters, "exact": exact, "skips": skips}


def selects(cmd, target, mods, name):
    if not cmd["ignored"]:
        return False
    t = cmd["targets"]
    if t is not None and "*" not in t and target not in t:
        return False
    if name is None:
        # A macro-generated test: only a filter that takes its whole module.
        prefix = "::".join(mods) + "::"
        if cmd["exact"]:
            return False
        if cmd["skips"]:
            return False  # a skip may take any of the names the macro makes
        return not cmd["filters"] or any(f in prefix for f in cmd["filters"])
    full = "::".join(mods + [name])
    if any(s in full for s in cmd["skips"]):
        return False
    if not cmd["filters"]:
        return True
    if cmd["exact"]:
        return full in cmd["filters"]
    return any(f in full for f in cmd["filters"])


# ------------------------------------------------------------ Cargo include


def include_matcher(patterns):
    """Cargo's `include` uses gitignore syntax: a pattern with a `/` other than
    a trailing one is anchored at the package root, `**` crosses folders, `*`
    does not, and a pattern naming a folder takes everything beneath it."""
    regs = []
    for p in patterns:
        anchored = "/" in p.rstrip("/")
        p = p.strip("/")
        rx, i = "", 0
        while i < len(p):
            if p.startswith("**/", i):
                rx, i = rx + "(?:.*/)?", i + 3
            elif p.startswith("**", i):
                rx, i = rx + ".*", i + 2
            elif p[i] == "*":
                rx, i = rx + "[^/]*", i + 1
            elif p[i] == "?":
                rx, i = rx + "[^/]", i + 1
            else:
                rx, i = rx + re.escape(p[i]), i + 1
        regs.append(re.compile(("" if anchored else "(?:.*/)?") + rx + "(?:/.*)?$"))

    def matches(rel):
        return any(r.match(rel) for r in regs)

    return matches


def skill_files(root):
    """The files build.rs embeds: everything not hidden under each folder
    directly in skills/ that holds a SKILL.md, the folder itself not hidden."""
    skills = root / "skills"
    if not skills.is_dir():
        return []
    out = []
    for d in sorted(skills.iterdir()):
        if d.name.startswith(".") or not (d / "SKILL.md").is_file():
            continue
        for f in sorted(d.rglob("*")):
            rel = f.relative_to(root)
            if f.is_file() and not any(part.startswith(".") for part in f.relative_to(d).parts):
                out.append(rel.as_posix())
    return out


# ------------------------------------------------------ review guidelines


def review_guidelines_problem(root):
    """roborev reads REVIEW.md only when .roborev.toml sets no
    `review_guidelines`, so guidelines set there must carry REVIEW.md whole,
    or every review silently loses the shared standard."""
    config, review = root / ".roborev.toml", root / "REVIEW.md"
    if not config.is_file() or not review.is_file():
        return None
    try:
        cfg = tomllib.loads(config.read_text(encoding="utf-8"))
    except tomllib.TOMLDecodeError as e:
        return f".roborev.toml does not parse, so roborev reviews with no guidelines at all: {e}"
    text = cfg.get("review_guidelines")
    if not isinstance(text, str) or not text.strip():
        return None
    shared = review.read_text(encoding="utf-8").strip()
    if shared not in text:
        return (".roborev.toml: `review_guidelines` replaces REVIEW.md in every review, and it does not "
                "hold REVIEW.md as it now stands: copy REVIEW.md into it again, unchanged, above the "
                "arcform rules")
    return None


# ------------------------------------------------------------------- main


def main():
    ap = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    ap.add_argument("--root", type=Path, default=Path(__file__).resolve().parent.parent)
    root = ap.parse_args().root.resolve()

    try:
        manifest = tomllib.loads((root / "Cargo.toml").read_text(encoding="utf-8"))
        include = manifest.get("package", {}).get("include")
        workflows = sorted((root / ".github" / "workflows").glob("*.y*ml"))
        commands = []
        for wf in workflows:
            for args in cargo_test_commands(wf.read_text(encoding="utf-8")):
                commands.append(parse_cargo_test(args))
        sources = sorted(p for d in ("src", "tests") if (root / d).is_dir()
                         for p in (root / d).rglob("*.rs"))
        if (root / "build.rs").is_file():
            sources.append(root / "build.rs")
        scanned = []
        for p in sources:
            rel = p.relative_to(root).as_posix()
            scanned.append((rel, *scan(p, rel)))
    except (OSError, tomllib.TOMLDecodeError, Fault) as e:
        print(f"check_wiring: {e}", file=sys.stderr)
        return 2

    problems = []
    ran = justified = 0
    for rel, tests, _, _ in scanned:
        for t in tests:
            if not t["ignored"]:
                continue
            place = target_of(rel)
            base = place[1] if place else []
            label = f"{rel}:{t['line']}: " + "::".join(base + t["mods"] + [t["name"] or "<macro-generated>"])
            if t["reason"] and t["reason"].lstrip().startswith(JUSTIFIED):
                justified += 1
                continue
            if place is None:
                problems.append(f"{label} is #[ignore]d in a file that is not a test target of its own; "
                                "move it into src/ or tests/<name>.rs")
                continue
            target = place[0]
            mods = base + t["mods"]
            if any(selects(c, target, mods, t["name"]) for c in commands):
                ran += 1
                continue
            how = "--lib" if target == "lib" else ("--bin arc" if target == "bin" else f"--test {target[5:]}")
            problems.append(
                f"{label} is #[ignore]d and no workflow runs it: add `cargo test {how} -- --include-ignored "
                f"<filter>` to the job that has what it needs, or start its reason with "
                f"\"{JUSTIFIED} <why>\"")

    if include is None:
        problems.append("Cargo.toml: [package] has no `include` list, so this check has nothing to hold "
                        "embedded files against")
        packaged = lambda rel: True  # noqa: E731
    else:
        packaged = include_matcher(include)
    embedded = 0
    # Files of modules declared `#[cfg(test)] mod name;`, and everything beneath them.
    test_files, test_dirs = set(), []
    for rel, _, _, test_mods in scanned:
        for mods in test_mods:
            d = module_dir(rel).joinpath(*mods)
            test_files.add(f"{d}.rs")
            test_dirs.append(f"{d}/")
    for rel, _, embeds, _ in scanned:
        if rel.startswith("tests/"):
            continue  # integration tests are never packaged or built from the crate
        if rel in test_files or any(rel.startswith(d) for d in test_dirs):
            continue
        base = PurePosixPath(rel).parent
        for macro, lit, ln in embeds:
            target = PurePosixPath(*(base / lit).parts)
            parts = []
            for part in target.parts:
                if part == "..":
                    if not parts:
                        break
                    parts.pop()
                elif part != ".":
                    parts.append(part)
            else:
                resolved = "/".join(parts)
                embedded += 1
                if not packaged(resolved):
                    problems.append(f"{rel}:{ln}: {macro}!(\"{lit}\") embeds {resolved}, which Cargo.toml's "
                                    "`include` leaves out of the published crate: add it to `include`, or "
                                    "move the embed into #[cfg(test)] code")
                continue
            problems.append(f"{rel}:{ln}: {macro}!(\"{lit}\") reaches outside the package root")
    skills = skill_files(root)
    for rel in skills:
        if not packaged(rel):
            problems.append(f"{rel}: build.rs embeds it in the binary, and Cargo.toml's `include` leaves it "
                            "out of the published crate")

    guidelines = review_guidelines_problem(root)
    if guidelines:
        problems.append(guidelines)

    for p in problems:
        print("FAIL  " + p)
    print(f"{ran} ignored tests run in CI, {justified} marked '{JUSTIFIED}'; "
          f"{embedded} embedded files and {len(skills)} skill files checked against `include`; "
          f"{len(commands)} cargo test commands read from {len(workflows)} workflows")
    return 1 if problems else 0


if __name__ == "__main__":
    sys.exit(main())
