#!/usr/bin/env python3
"""Wiring a review should never have to catch: every test file is compiled, every
#[ignore]d test is run somewhere in CI, and every file the crate embeds is in the
package.

1. An #[ignore]d test runs only where a workflow asks for it with
   `cargo test ... -- --include-ignored` (or `--ignored`) or
   `cargo nextest run ... --run-ignored all` (or `only`). A new ignored test,
   a renamed module or a moved file can leave a test that no job ever executes,
   and `cargo test` reports it as `ignored`, which reads like a decision. This
   reads each Rust file under src/ and tests/, finds every #[test] carrying
   #[ignore], works out the name libtest gives it, and requires some `cargo test`
   or `cargo nextest run` command in .github/workflows/ that runs ignored tests
   to select it: the right target
   (`--lib` for src/, `--test <name>` for the test target that compiles a file
   under tests/), a filter that matches, and the Cargo features its `#[cfg(...)]` gates need: those on the
   test, on its enclosing modules, on the file (`#![cfg(...)]`) and on the
   `mod name;` that declares the file. A feature is on when the command names
   it with `--features`, `-F` or `--all-features`, when it is a default the
   command does not turn off, or when a feature that is on pulls it in. A gate
   on anything but `test` and features (`unix`, `target_os`) is taken as met.
   A test CI deliberately leaves alone says so in its reason, which
   then starts `not run by CI:` and gives the why:

       #[ignore = "not run by CI: needs a GPU"]

   The files of tests/ are modules of a few test targets (`tests/cli.rs`
   says why), which brings three faults Cargo does not report, so each fails
   here: a file no target declares, or that no workflow command's features
   reach, which is never compiled; a filter in a workflow that names no test,
   which runs none and passes; and a file sharing an executable with others that
   sets an environment variable or the working directory, which every test in the
   process sees.

   A filter ends in `::`, and in a one-line `run:` a colon before a space or the
   line's end makes the whole workflow invalid YAML, so GitHub runs none of it.
   Such a line fails here. This is not a full YAML check, and ci.yml cannot run it
   when ci.yml is the broken file: run this script before committing.

2. `include_str!`, `include_bytes!` and `include!` read files at compile time,
   so each file one of them names outside test code (src/ and build.rs;
   tests/ is never packaged) must be in Cargo.toml's
   `include` list, or the published crate does not build. So must every file
   build.rs embeds from skills/. CI's `package` job finds the same fault by
   building the packaged crate, tens of minutes in; this finds it in a second.
   Code is test code only when it cannot compile without `test`: under
   `#[cfg(test)]` or `#[cfg(all(test, ...))]`, never `#[cfg(any(test, ...))]`.

3. roborev reads REVIEW.md, the review standard shared across Meridian's
   repos, only when .roborev.toml sets no `review_guidelines`. If .roborev.toml
   sets `review_guidelines`, they must hold REVIEW.md whole so reviews do not
   silently lose the shared standard.

Stdlib only and build-free. It reads the Rust sources with a small lexer that
skips comments and string literals, so a `#[ignore]` quoted in a doc comment
does not count. A test a macro generates (`fn $name`) is matched by its
module: some filter must select the whole module it is written in.

    python3 -I scripts/check_wiring.py [--root DIR]

    exit 0  every test file is compiled, every ignored test runs in CI, every
            filter names a test, no one-line `run:` holds a colon that breaks
            the workflow, every embedded file is packaged
            and the review guidelines carry REVIEW.md
    exit 1  a test or a file is named, with what to change
    exit 2  a file could not be read or parsed
"""

import argparse
import posixpath
import re
import shlex
import sys
import tomllib
from pathlib import Path, PurePosixPath

JUSTIFIED = "not run by CI:"

# Functions that change what every test in the same executable sees.
PROCESS_STATE = {"set_var", "remove_var", "set_current_dir"}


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
    return kinds


def parse_cfg(tokens):
    """The predicate of a `cfg(...)` attribute's tokens, or None when the
    attribute is not one. A predicate is ("test",), ("feature", name),
    ("all", [...]), ("any", [...]), ("not", p) or ("other",) for every gate
    this check does not decide."""
    if len(tokens) < 3 or tokens[0] != ("ident", "cfg") or tokens[1][1] != "(":
        return None
    p, i = _cfg_pred(tokens, 2)
    return p if i < len(tokens) and tokens[i][1] == ")" else ("other",)


def _cfg_pred(toks, i):
    if i >= len(toks) or toks[i][0] != "ident":
        return ("other",), i
    word, i = toks[i][1], i + 1
    if i < len(toks) and toks[i][1] == "(":
        i += 1
        items = []
        while i < len(toks) and toks[i][1] != ")":
            if toks[i][1] == ",":
                i += 1
                continue
            p, j = _cfg_pred(toks, i)
            items.append(p)
            i = j if j > i else i + 1
        i += 1  # the closing ')'
        if word in ("all", "any"):
            return (word, items), i
        if word == "not" and len(items) == 1:
            return ("not", items[0]), i
        return ("other",), i
    if i + 1 < len(toks) and toks[i][1] == "=" and toks[i + 1][0] == "str":
        return (("feature", toks[i + 1][1]) if word == "feature" else ("other",)), i + 2
    return (("test",) if word == "test" else ("other",)), i


def cfg_value(p, test, features):
    """Three-valued: True, False, or None when it turns on a gate not
    decided here. `features` is the set that is on, or None when unknown."""
    kind = p[0]
    if kind == "test":
        return test
    if kind == "feature":
        return None if features is None else p[1] in features
    if kind == "not":
        v = cfg_value(p[1], test, features)
        return None if v is None else not v
    if kind in ("all", "any"):
        vals = [cfg_value(q, test, features) for q in p[1]]
        decided, other = (False, True) if kind == "all" else (True, False)
        if decided in vals:
            return decided
        return None if None in vals else other
    return None


def test_only(cfgs):
    """True when code under these gates cannot compile without `test`."""
    return cfg_value(("all", list(cfgs)), False, None) is False


def cfg_features(p):
    """Every feature a predicate names."""
    if p[0] == "feature":
        return {p[1]}
    if p[0] == "not":
        return cfg_features(p[1])
    if p[0] in ("all", "any"):
        return set().union(set(), *(cfg_features(q) for q in p[1]))
    return set()


def mod_path(tokens):
    """The file a `path = "..."` attribute names, or None."""
    if len(tokens) == 3 and tokens[0] == ("ident", "path") and tokens[2][0] == "str":
        return tokens[2][1]
    return None


def ignore_reason(tokens):
    if tokens and tokens[0][1] == "ignore":
        for k, v, *_ in tokens:
            if k == "str":
                return v
    return None


def scan(path, rel):
    """Walk one Rust file. Returns (tests, embeds, child_mods, process_calls):
    tests as dicts with mods, name (None for a macro's $name), ignored,
    reason, line and cfgs (the gates it sits under); embeds as (macro, literal
    path, line, cfgs); child_mods as (inline module path, cfgs, the file its
    `#[path]` names or None) for each out-of-line `mod name;`; process_calls as (name, line) for each use of a
    function in PROCESS_STATE. A file's own `#![cfg(...)]`
    gates are in each of them."""
    toks = lex(path.read_text(encoding="utf-8"))
    tests, embeds, child_mods = [], [], []
    process_calls = [(v, ln) for k, v, ln in toks if k == "ident" and v in PROCESS_STATE]
    # Each frame: (is_mod, name, cfgs) with cfgs the gates enclosing it.
    stack = [(False, None, ())]
    pending = []  # attributes waiting for their item: list of (kinds, reason, line, cfg, path)
    fn = None  # (name, attrs) between `fn` and its body
    mod = None  # (name, attrs) between `mod NAME` and `{`
    item = None  # (depth, cfgs) of a gated `const`, `static` or `let` until its `;`
    header = ()  # gates of an `impl`, `struct`, `enum`, `trait` or `union` until its `{` or `;`
    attr_end = -1  # the token just after the last outer attribute
    i, n = 0, len(toks)

    def cfgs_of(attrs):
        return tuple(a[3] for a in attrs if a[3] is not None)

    def heads_item(at):
        """True when the keyword at `at` starts the item the pending
        attributes are on: only a visibility or `unsafe` comes between."""
        if not pending:
            return False
        j = attr_end
        if j < n and toks[j][1] == "pub":
            j += 1
            if j < n and toks[j][1] == "(":
                while j < n and toks[j][1] != ")":
                    j += 1
                j += 1
        while j < n and toks[j][1] in ("unsafe", "default", "auto"):
            j += 1
        return j == at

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
                cfg = parse_cfg(body)
                if inner:
                    if cfg is not None:
                        is_mod, name, cfgs = stack[-1]
                        stack[-1] = (is_mod, name, cfgs + (cfg,))
                else:
                    pending.append((kinds, ignore_reason(body), ln, cfg, mod_path(body)))
                    attr_end = j
                i = j
                continue
        if k == "ident" and v == "mod" and i + 1 < n and toks[i + 1][0] == "ident":
            mod = (toks[i + 1][1], pending)
            pending = []
            i += 2
            continue
        if k == "ident" and v in ("const", "static", "let") and heads_item(i) \
                and not (i + 1 < n and toks[i + 1][1] in ("fn", "unsafe", "async", "extern", "{")):
            if item is None and cfgs_of(pending):
                item = (len(stack), cfgs_of(pending))
            pending = []
            i += 1
            continue
        if k == "ident" and v in ("impl", "struct", "enum", "trait", "union") and heads_item(i):
            header = cfgs_of(pending)
            pending = []
            i += 1
            continue
        if k == "punct" and v == ",":
            pending = []  # attributes on an arm, field or element end with it
            i += 1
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
            if i + 3 < n and toks[i + 3][0] == "str":
                # The gates of the blocks it sits in and of the item it is in.
                embeds.append((v, toks[i + 3][1], ln, stack[-1][2] + (item[1] if item else ())))
            i += 3
            continue
        if k == "punct" and v == "{":
            parent = stack[-1][2]
            if mod is not None:
                name, attrs = mod
                stack.append((True, name, parent + cfgs_of(attrs)))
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
                        "cfgs": parent + cfgs_of(attrs),
                    })
                # A #[test] function's body compiles only under test.
                own = cfgs_of(attrs) + ((("test",),) if "test" in kinds else ())
                stack.append((False, None, parent + own))
                fn = None
            else:
                stack.append((False, None, parent + header + cfgs_of(pending)))
            pending, header = [], ()
            i += 1
            continue
        if k == "punct" and v == "}":
            if len(stack) == 1:
                raise Fault(f"{rel}:{ln}: unbalanced '}}'")
            stack.pop()
            pending, fn, mod, header = [], None, None, ()
            if item and len(stack) < item[0]:
                item = None
            i += 1
            continue
        if k == "punct" and v == ";":
            if item and len(stack) == item[0]:
                item = None
            if mod is not None:
                cfgs = stack[-1][2] + cfgs_of(mod[1])
                named = next((a[4] for a in mod[1] if a[4] is not None), None)
                child_mods.append(([f[1] for f in stack if f[0]] + [mod[0]], cfgs, named))
            pending, fn, mod, header = [], None, None, ()
        i += 1
    if len(stack) != 1:
        raise Fault(f"{rel}: unbalanced braces ({len(stack) - 1} left open)")
    return tests, embeds, child_mods, process_calls


def module_dir(rel, roots):
    """The folder a file's out-of-line child modules live in. `roots` are the
    test targets' own files, whose modules sit beside them."""
    p = PurePosixPath(rel)
    if rel in roots or p.name in ("lib.rs", "main.rs", "mod.rs", "build.rs"):
        return p.parent
    return p.parent / p.stem


def child_files(rel, names, named, roots):
    """The files the out-of-line `mod` at `names` in `rel` may be in: the one its
    `#[path]` names, else `name.rs` or `name/mod.rs` in the usual folder."""
    d = module_dir(rel, roots)
    if named is None:
        stem = d.joinpath(*names)
        return [f"{stem}.rs", f"{stem}/mod.rs"]
    base = PurePosixPath(rel).parent if len(names) == 1 else d.joinpath(*names[:-1])
    return [posixpath.normpath((base / named).as_posix())]


def test_targets(manifest, files):
    """Each integration test target's root file, as {rel: (name, required
    features)}: the `[[test]]` tables, and every tests/<name>.rs unless
    `autotests = false`."""
    roots = {}
    if manifest.get("package", {}).get("autotests", True):
        for rel in files:
            p = PurePosixPath(rel)
            if len(p.parts) == 2 and p.parts[0] == "tests":
                roots[rel] = (p.stem, [])
    for t in manifest.get("test", []):
        rel = PurePosixPath(t.get("path", f"tests/{t['name']}.rs")).as_posix()
        roots[rel] = (t["name"], t.get("required-features", []))
    return roots


CRATE_ROOTS = {"src/lib.rs": "lib", "src/main.rs": "bin"}


def module_places(roots, children):
    """{rel: [(target, module path, gates)]} for every file the library, the binary
    or a test target compiles, following each file's `mod name;` from its root.
    `children` is {rel: child_mods}."""
    places = {}

    def visit(rel, target, mods, cfgs):
        places.setdefault(rel, []).append((target, mods, cfgs))
        for names, own, named in children[rel]:
            for child in child_files(rel, names, named, roots):
                if child in children:
                    visit(child, target, mods + names, cfgs + own)

    for rel, target in CRATE_ROOTS.items():
        if rel in children:
            visit(rel, target, [], ())
    for rel, (name, features) in roots.items():
        if rel in children:
            visit(rel, f"test:{name}", [], tuple(("feature", f) for f in features))
    return places


# ----------------------------------------------------- workflow cargo tests

CARGO_VALUE_FLAGS = {
    "-p", "--package", "--features", "-F", "--bin", "--test", "--example", "--bench",
    "--manifest-path", "--target-dir", "--target", "-j", "--jobs", "--profile",
    "--exclude", "--message-format", "--color", "--config", "-Z",
}
NEXTEST_VALUE_FLAGS = {
    "--partition", "--no-tests", "--test-threads",
    "--retries", "--flaky-result", "--max-fail", "--failure-output",
    "--success-output", "--status-level", "--final-status-level",
    "--show-progress", "--max-progress-running", "--message-format-version",
    "--config-file", "--user-config-file", "--tool-config-file", "-P",
    "--cargo-profile", "--build-jobs", "--cargo-message-format",
    "--archive-file", "--archive-format", "--extract-to", "--cargo-metadata",
    "--workspace-remap", "--binaries-metadata", "--target-dir-remap",
    "--build-dir-remap", "--stress-count", "--stress-duration", "--debugger",
    "--tracer", "-R", "--rerun",
}
HARNESS_VALUE_FLAGS = {"--skip", "--test-threads", "--format", "--color", "--logfile", "-Z", "--shuffle-seed"}


def run_scripts(text):
    """The shell script of each `run:` in a workflow: a block, a quoted string or
    a plain value, which may go on over deeper-indented lines."""
    lines = text.splitlines()
    out = []
    i = 0
    while i < len(lines):
        m = re.match(r"(\s*)(- +)?run:(?:\s+(.*))?$", lines[i])
        i += 1
        if not m:
            continue
        indent = len(m[1]) + len(m[2] or "")
        value, body = (m[3] or "").strip(), []
        while i < len(lines) and (not lines[i].strip() or len(lines[i]) - len(lines[i].lstrip()) > indent):
            body.append(lines[i].strip())
            i += 1
        if value[:1] == "|":
            out.append("\n".join(body))
        elif value[:1] == ">":
            out.append(" ".join(body))
        else:
            value = " ".join([value, *body]).strip()
            if q := re.match(r"'((?:[^']|'')*)'", value):
                value = q[1].replace("''", "'")
            elif q := re.match(r'"((?:[^"\\]|\\.)*)"', value):
                value = re.sub(r"\\(.)", r"\1", q[1])
            out.append(value)
    return out


# Words that may stand before the command a shell line runs.
BEFORE_COMMAND = re.compile(r"[A-Za-z_]\w*=.*|!|if|then|else|do|time|exec|env|command")


def cargo_test_commands(text):
    """The (runner, args) of every `cargo test` or `cargo nextest run` the `run:`
    scripts of a workflow run, each command of a line apart and its redirects left
    out. One that only builds or lists tests runs none. A script that runs one is a
    Fault when a line of it leaves a quote open or it holds a `<<`: telling quoted
    text over several lines, or a heredoc's, from commands takes a shell, and passed
    over it would go unchecked."""
    cmds = []
    for script in run_scripts(text):
        if not re.search(r"\bcargo\s+(?:test|nextest\s+run)\b", script):
            continue
        if "<<" in script:
            raise Fault("cannot read a `run:` that has both a cargo test/nextest command and `<<`: "
                        "give each a step of its own")
        for line in re.sub(r"\\\n\s*", " ", script).splitlines():
            # GitHub Actions `${{ expr }}` substitutes before the shell runs and
            # often contains spaces inside the braces; collapse it to one token.
            line = re.sub(r"\$\{\{[^}]*\}\}", "__gha_expr__", line)
            lexer = shlex.shlex(line, posix=True, punctuation_chars=True)
            lexer.whitespace_split = True
            try:
                tokens = list(lexer)
            except ValueError as e:
                raise Fault(f"cannot read the command `{line.strip()}`: {e}")
            commands, target = [[]], False
            for t in tokens:
                if target:
                    target = False  # the file or descriptor a redirect names
                elif re.fullmatch(r"[<>&|]*[<>][<>&|]*", t):
                    if commands[-1] and commands[-1][-1].isdigit():
                        commands[-1].pop()  # the 2 of `2>`
                    target = True
                elif re.fullmatch(r"[|&;()]+", t):
                    commands.append([])
                else:
                    commands[-1].append(t)
            for words in commands:
                while words and BEFORE_COMMAND.fullmatch(words[0]):
                    words = words[1:]
                if words[:2] == ["cargo", "test"] and not {"--list", "--no-run"} & set(words):
                    cmds.append(("cargo test", words[2:]))
                elif words[:3] == ["cargo", "nextest", "run"] and not {"--list", "--no-run"} & set(words):
                    cmds.append(("cargo nextest run", words[3:]))
    return cmds


def broken_run_lines(text):
    """The lines of a workflow whose one-line `run:` holds a colon YAML reads as a
    key, such as the filter in `run: cargo test tools uv_operator:: -- --ignored`.
    GitHub cannot parse such a file, so it runs no job of it and no check fails."""
    return [n for n, line in enumerate(text.splitlines(), 1)
            if (m := re.match(r"\s*(?:- )?run:\s+([^|>\"'\s].*)$", line))
            and re.search(r":(?:\s|$)", m.group(1).split(" #", 1)[0])]


def feature_names(value):
    """The features one --features value names, `pkg/feat` taken as feat."""
    return [w.rsplit("/", 1)[-1] for w in re.split(r"[,\s]+", value) if w]


def enabled_features(cmd, table):
    """The features one command turns on, following each feature's list in
    Cargo.toml's [features], or every one under --all-features."""
    todo = list(cmd["features"])
    if cmd["all_features"]:
        todo += list(table)
    if cmd["default_features"]:
        todo.append("default")
    on = set()
    while todo:
        f = todo.pop()
        if f in on:
            continue
        on.add(f)
        for dep in table.get(f, []):
            if isinstance(dep, str) and not dep.startswith("dep:") and "/" not in dep:
                todo.append(dep)
    return on


def parse_cargo_test(args, is_nextest=False):
    """What one `cargo test` or `cargo nextest run` runs: targets (None for
    cargo's default set), whether ignored tests run, the name filters, --exact,
    the --skip list and the features it asks for."""
    targets, filters, skips, features = set(), [], [], []
    explicit = False
    ignored = only_ignored = exact = all_features = False
    default_features = True
    try:
        split = args.index("--")
    except ValueError:
        split = len(args)
    pre, post = args[:split], args[split + 1:]
    value_flags = CARGO_VALUE_FLAGS | NEXTEST_VALUE_FLAGS if is_nextest else CARGO_VALUE_FLAGS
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
        elif a in ("--features", "-F"):
            if i + 1 < len(pre):
                features += feature_names(pre[i + 1])
            i += 1
        elif a.startswith("--features="):
            features += feature_names(a.split("=", 1)[1])
        elif a.startswith("-F") and not a.startswith("--"):
            features += feature_names(a[2:])
        elif is_nextest and (a in ("-E", "--filterset") or a.startswith(("--filterset=", "-E"))):
            raise Fault(
                f"cannot read nextest filterset `{a}` in `cargo nextest run {' '.join(args)}`: "
                "use plain name filters after `--` so wiring can verify every test"
            )
        elif is_nextest and (a == "--run-ignored" or a.startswith("--run-ignored=")):
            val = pre[i + 1] if a == "--run-ignored" and i + 1 < len(pre) else a.split("=", 1)[-1]
            if a == "--run-ignored":
                i += 1
            if val in ("all", "only"):
                ignored = True
                only_ignored = only_ignored or val == "only"
        elif a in ("--doc", "--examples", "--benches") or a.startswith(("--example=", "--bench=")):
            explicit = True  # none of the targets this check reads
        elif a in ("--example", "--bench"):
            explicit = True; i += 1
        elif a == "--all-features":
            all_features = True
        elif a == "--no-default-features":
            default_features = False
        elif a in value_flags:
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
            only_ignored = only_ignored or a == "--ignored"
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
    return {"targets": targets if explicit else None, "ignored": ignored, "only_ignored": only_ignored,
            "filters": filters, "exact": exact, "skips": skips,
            "features": features, "all_features": all_features,
            "default_features": default_features}


def skipped(cmd, full):
    """True when a `--skip` of `cmd` leaves out the test of this full name."""
    return full in cmd["skips"] if cmd["exact"] else any(s in full for s in cmd["skips"])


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
    if skipped(cmd, full):
        return False
    if not cmd["filters"]:
        return True
    if cmd["exact"]:
        return full in cmd["filters"]
    return any(f in full for f in cmd["filters"])


def builds(cmd, target):
    """True when `cmd` builds `target`: it names it, or names none or all."""
    return cmd["targets"] is None or "*" in cmd["targets"] or target in cmd["targets"]


def names_a_test(filt, cmd, target, mods, test):
    """True when `filt` selects this test under `cmd`, which runs it. A macro's
    tests have no name here, so only a filter that takes their whole module does."""
    if not builds(cmd, target) or (cmd["only_ignored"] if not test["ignored"] else not cmd["ignored"]):
        return False
    if test["name"] is None:
        prefix = "::".join(mods) + "::"
        return not cmd["exact"] and not cmd["skips"] and filt in prefix
    full = "::".join(mods + [test["name"]])
    if skipped(cmd, full):
        return False
    return filt == full if cmd["exact"] else filt in full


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
        feature_table = manifest.get("features", {})
        workflows = sorted((root / ".github" / "workflows").glob("*.y*ml"))
        commands = []
        broken_runs = []
        for wf in workflows:
            text = wf.read_text(encoding="utf-8")
            broken_runs += [f"{wf.relative_to(root).as_posix()}:{n}" for n in broken_run_lines(text)]
            for runner, args in cargo_test_commands(text):
                cmd = parse_cargo_test(args, is_nextest=(runner == "cargo nextest run"))
                cmd["on"] = enabled_features(cmd, feature_table)
                cmd["workflow"], cmd["runner"], cmd["args"] = wf.relative_to(root).as_posix(), runner, args
                commands.append(cmd)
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

    roots = test_targets(manifest, [s[0] for s in scanned])
    places = module_places(roots, {s[0]: s[3] for s in scanned})

    problems = []
    problems += [f"{at}: a colon in this one-line `run:` makes the workflow invalid YAML, so GitHub runs "
                 "none of it: put the command on its own line under `run: |`" for at in broken_runs]
    for rel in roots:
        if not (root / rel).is_file():
            problems.append(f"Cargo.toml: the test target {roots[rel][0]} names {rel}, which is not there")
    compiled = []  # (target, module path, gate, test) for every test
    test_files = {}  # {target: the files under tests/ in it that hold a test}
    for rel, tests, *_ in scanned:
        for target, _, _ in places.get(rel, []) if tests and rel.startswith("tests/") else []:
            test_files.setdefault(target, set()).add(rel)
    for rel, tests, _, _, process_calls in scanned:
        if rel.startswith("tests/") and rel not in places:
            problems.append(f"{rel}: no test target compiles it, so nothing in it runs: declare it with "
                            "`mod <name>;` in one of the test targets' files, as tests/cli.rs says")
        if rel.startswith("src/") and tests and rel not in places:
            problems.append(f"{rel}: neither the library nor the binary compiles it, so its tests never run: "
                            "declare it with `mod <name>;` in the module above it")
        if rel.startswith("tests/") and tests and rel in places and not any(
                builds(cmd, target) and cfg_value(("all", list(cfgs + t["cfgs"])), True, cmd["on"]) is not False
                for target, _, cfgs in places[rel] for t in tests for cmd in commands):
            problems.append(f"{rel}: no workflow command turns on the features it is declared under, so "
                            "nothing in it is ever compiled")
        if any(test_files.get(target, set()) - {rel} for target, _, _ in places.get(rel, [])):
            for name, ln in process_calls:
                problems.append(f"{rel}:{ln}: {name} changes what every test in the same executable sees: "
                                "give the file a `[[test]]` of its own in Cargo.toml, or set it on the "
                                "command the test starts")
        for target, base, cfgs in places.get(rel, []):
            compiled += [(target, base + t["mods"], ("all", list(cfgs + t["cfgs"])), t) for t in tests]
    for cmd in commands:
        if cmd["targets"] == set():
            continue  # documentation, example or benchmark tests, which are not read here
        for filt in cmd["filters"]:
            if not any(names_a_test(filt, cmd, target, mods, t)
                       and cfg_value(gate, True, cmd["on"]) is not False
                       for target, mods, gate, t in compiled):
                problems.append(f"{cmd['workflow']}: the filter {filt} in `{cmd['runner']} {' '.join(cmd['args'])}` "
                                "names no test the command runs, so it would pass having run none")

    ran = justified = 0
    for rel, tests, _, _, _ in scanned:
        found = places.get(rel, [])
        for t in tests:
            if not t["ignored"]:
                continue
            base = found[0][1] if found else []
            label = f"{rel}:{t['line']}: " + "::".join(base + t["mods"] + [t["name"] or "<macro-generated>"])
            if t["reason"] and t["reason"].lstrip().startswith(JUSTIFIED):
                justified += 1
                continue
            if not found:
                if not rel.startswith(("src/", "tests/")):  # one under those is reported above
                    problems.append(f"{label} is #[ignore]d in a file no test target compiles")
                continue
            chosen = [(c, ("all", list(cfgs + t["cfgs"]))) for target, mods, cfgs in found for c in commands
                      if selects(c, target, mods + t["mods"], t["name"])]
            if any(cfg_value(gate, True, c["on"]) is not False for c, gate in chosen):
                ran += 1
                continue
            target = found[0][0]
            gate = ("all", list(found[0][2] + t["cfgs"]))
            how = "--lib" if target == "lib" else ("--bin arc" if target == "bin" else f"--test {target[5:]}")
            if chosen:
                needs = ", ".join(sorted(cfg_features(gate))) or "a gate no command meets"
                problems.append(
                    f"{label} is #[ignore]d and every workflow command that selects it leaves its cfg "
                    f"gate off (features: {needs}): add `--features <feature>` to one, or start its "
                    f"reason with \"{JUSTIFIED} <why>\"")
                continue
            problems.append(
                f"{label} is #[ignore]d and no workflow runs it: add `cargo nextest run {how} "
                f"--run-ignored all -- <filter>` (or `cargo test {how} -- --include-ignored "
                f"<filter>`) to the job that has what it needs, or start its reason with "
                f"\"{JUSTIFIED} <why>\"")

    if include is None:
        problems.append("Cargo.toml: [package] has no `include` list, so this check has nothing to hold "
                        "embedded files against")
        packaged = lambda rel: True  # noqa: E731
    else:
        packaged = include_matcher(include)
    embedded = 0
    for rel, _, embeds, _, _ in scanned:
        if rel.startswith("tests/"):
            continue  # integration tests are never packaged or built from the crate
        # The gates on each way the library or the binary reaches this file.
        inherited = [cfgs for target, _, cfgs in places.get(rel, []) if target in CRATE_ROOTS.values()] or [()]
        base = PurePosixPath(rel).parent
        for macro, lit, ln, cfgs in embeds:
            if all(test_only(gates + cfgs) for gates in inherited):
                continue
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
