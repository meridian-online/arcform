#!/usr/bin/env python3
"""Prove `check-mutation-coverage.py` can return each of its verdicts.

A gate that cannot fail is green against working code and green against broken
code, and the two runs are indistinguishable — so the only evidence that a gate
works is watching it go red on purpose.  This is that evidence, checked in and run
by CI BEFORE the gate itself: a checker fails silently in both directions, and
"the tree is clean" means nothing until "the checker still bites" is established.

Two layers, because the failure modes are different.

The pure cases exercise the parts that decide WHAT to mutate — the string and
comment mask, the `#[cfg(test)]` skip, each operator, the content-addressed key,
and the two places the harness must refuse rather than proceed: an anchor that
does not match, and a mutation that changes nothing.  A mutation that silently
fails to apply produces exactly the same green as a test that cannot fail, so
those two are errors here and not warnings.

The end-to-end cases build real, tiny cargo crates and run the whole gate against
them.  The first has three functions differing only in how the tests treat them —
one asserted on, one called and not asserted on, one never called.  The second
repeats that shape with a token swap rather than a guard, because a token swap is
tiered by `_statement_probe` and a guard is not: with only the first crate here,
`op_token_swap` could be deleted and the probe could stop emitting its `panic!`,
both with this file green.  The third puts the mutated line in a struct literal's
field, where no probe for a token swap compiles, which is the case that has to
reach UNPROBED rather than the blocking tier; the same field's FIELD_DEFAULT
carries a probe that wraps the value, and lands UNPINNED beside it.  The fourth repeats the first's shape for the arm
operators, with one match per function, and adds an arm whose deletion and
widening the compiler refuses.  The fifth has guarded arms led by a string and a
char literal, whose widenings have to compile and survive, where a widening that
kept the literal was refused and set aside.

This is the layer that pins the verdict path: that a caught mutation exits 0, that
a survivor the tests execute exits 1, that a survivor nothing executes is
separated from it rather than listed beside it, that a survivor nothing measured
is separated from BOTH, that a ruling moves a survivor out of the failing tier,
that an arm mutation the compiler refuses is set aside rather than killed, and
that a red baseline is a setup error rather than a pass.  Nothing short of
running the real thing distinguishes those.

Exit 0 all cases passed · 1 at least one failed · 3 the harness could not run.
"""

from __future__ import annotations

import contextlib
import importlib.util
import io
import json
import os
import shutil
import signal
import subprocess
import sys
import tempfile
import time
from pathlib import Path

sys.dont_write_bytecode = True  # see the pyc trap note below

HERE = Path(__file__).resolve().parent
GATE = HERE / "check-mutation-coverage.py"

# CPython decides a cached .pyc is fresh from the source's mtime (one-second
# resolution) and byte length.  A mutation loop rewrites one line, runs, restores
# and rewrites another — which violates both at once, so a mutant of equal length
# written in the same second can silently import the previous mutant's bytecode
# and misattribute the kill.  Belt and braces: no new pyc, and clear any left by
# an earlier session.
os.environ["PYTHONDONTWRITEBYTECODE"] = "1"
shutil.rmtree(HERE / "__pycache__", ignore_errors=True)

spec = importlib.util.spec_from_file_location("mutation_coverage", GATE)
assert spec and spec.loader
mc = importlib.util.module_from_spec(spec)
sys.modules["mutation_coverage"] = mc
spec.loader.exec_module(mc)


# --------------------------------------------------------------------------- #
# Tiny harness
# --------------------------------------------------------------------------- #

CASES: list[tuple[str, object]] = []
FAILURES: list[str] = []


def case(name: str):
    def wrap(fn):
        CASES.append((name, fn))
        return fn

    return wrap


def check(name: str, condition: bool, detail: str = "") -> None:
    if not condition:
        raise AssertionError(f"{name}: {detail}")


# --------------------------------------------------------------------------- #
# Layer 1 — what gets mutated
# --------------------------------------------------------------------------- #


@case("a `==` inside a string or a comment is not code")
def _() -> None:
    line = 'let s = "a == b"; // c == d\n'
    mask, *_ = mc.code_mask(line)
    positions = [i for i, ok in enumerate(mask) if ok]
    text = "".join(line[i] for i in positions)
    check("string content masked", "a == b" not in text, text)
    check("comment content masked", "c == d" not in text, text)
    check("code kept", "let s =" in text, text)


@case("a string continued onto the next line is masked there too, and `'\\''` is one char")
def _() -> None:
    source = (
        'pub fn f(p: &str) -> String {\n'  # 0
        '    let q = p.replace(\'\\\'\', "\'\'");\n'  # 1
        '    format!("SELECT * FROM t WHERE a == b (and \\\n'  # 2
        '         header = true) {q}")\n'  # 3
        "}\n"  # 4
    )
    lines = source.splitlines(keepends=True)
    masks = mc.masks_for(lines)
    code = ["".join(ch for ch, ok in zip(line, mask) if ok) for line, mask in zip(lines, masks)]
    check("an escaped quote char opens no string", "format!(" in code[2], code[2])
    check("the string's first line is masked", "==" not in code[2], code[2])
    check("its continuation is masked", "true" not in code[3] and ")" == code[3].strip(), code[3])
    check("code after it is code again", code[4].strip() == "}", code[4])
    got = mc.generate("src/x.rs", source, {2, 3})
    check(
        "nothing in the string is mutated",
        not [m for m in got if m.operator in ("CMP_FLIP", "BOOL_LIT_FLIP")],
        [(m.start, m.operator) for m in got],
    )


@case("a `#[cfg(test)]` fn and a mid-file `#[cfg(test)]` mod are both skipped")
def _() -> None:
    source = (
        "pub fn before() -> u8 { 1 }\n"  # 0
        "#[cfg(test)]\n"  # 1
        "pub fn test_only(x: u8) -> u8 {\n"  # 2
        "    if x > 0 { 1 } else { 0 }\n"  # 3
        "}\n"  # 4
        "pub fn between() -> u8 { 2 }\n"  # 5
        "#[cfg(test)]\n"  # 6
        "mod tests {\n"  # 7
        "    fn helper() { if true { } }\n"  # 8
        "}\n"  # 9
        "pub fn after() -> u8 { 3 }\n"  # 10
    )
    lines = source.splitlines(keepends=True)
    marked = mc.test_region(lines, mc.masks_for(lines))
    check("cfg(test) fn body skipped", {1, 2, 3, 4} <= marked, sorted(marked))
    check("cfg(test) mod skipped", {6, 7, 8, 9} <= marked, sorted(marked))
    check("production before kept", 0 not in marked, sorted(marked))
    check("production between kept", 5 not in marked, sorted(marked))
    check("production after kept", 10 not in marked, sorted(marked))


@case("a multi-line `if` condition is replaced whole, brace included")
def _() -> None:
    source = (
        "fn f(p: &str) -> u8 {\n"
        "    if std::fs::metadata(p)\n"
        "        .map(|m| m.is_dir())\n"
        "        .unwrap_or(false)\n"
        "    {\n"
        "        return 1;\n"
        "    }\n"
        "    0\n"
        "}\n"
    )
    got = mc.generate("src/x.rs", source, set(range(9)))
    guards = [m for m in got if m.operator == "GUARD_FALSE"]
    check("one GUARD_FALSE", len(guards) == 1, [m.operator for m in got])
    g = guards[0]
    check("span covers the brace line", (g.start, g.end) == (1, 4), (g.start, g.end))
    check("replacement is a literal condition", g.one_line_after() == "if false {", g.after)


@case("a nested method call is blanked without mangling its receiver")
def _() -> None:
    source = "fn f(h: &mut Vec<u8>, rel: &str) {\n    h.extend(rel.as_bytes());\n}\n"
    got = [m for m in mc.generate("src/x.rs", source, {1}) if m.operator == "CALL_DEFAULT"]
    check("one CALL_DEFAULT", len(got) == 1, [m.one_line_after() for m in got])
    check(
        "receiver replaced with the call",
        got[0].one_line_after() == "h.extend(Default::default());",
        got[0].after,
    )


@case("`entry(..).or_insert(..)` becomes an unconditional overwrite")
def _() -> None:
    source = "fn f() {\n    m.entry(k.clone()).or_insert(kind);\n}\n"
    got = [m for m in mc.generate("src/x.rs", source, {1}) if m.operator == "ENTRY_OVERWRITE"]
    check("one ENTRY_OVERWRITE", len(got) == 1, [m.operator for m in got])
    check(
        "first-write-wins becomes last-write-wins",
        got[0].one_line_after() == "m.insert(k.clone(), kind);",
        got[0].after,
    )


@case("`?` is rewritten so a failure stops propagating")
def _() -> None:
    source = "fn f(p: &str) -> Option<String> {\n    let h = hash_dir(p)?;\n    Some(h)\n}\n"
    got = [m for m in mc.generate("src/x.rs", source, {1}) if m.operator == "TRY_DEFAULT"]
    check("one TRY_DEFAULT", len(got) == 1, [m.operator for m in got])
    check(
        "propagation replaced by a default",
        got[0].one_line_after() == "let h = hash_dir(p).unwrap_or_default();",
        got[0].after,
    )


@case("a `#[serde(..)]` line loses one argument per mutant, or the whole line for its only one")
def _() -> None:
    # The shape a pull request shipped with the gate reporting no mutable code:
    # a serde attribute on a field, which several tests held.
    source = (
        "#[derive(Serialize)]\n"  # 0
        '#[serde(rename_all = "snake_case")]\n'  # 1
        "pub struct Record {\n"  # 2
        '    #[serde(default, skip_serializing_if = "Option::is_none")]\n'  # 3
        "    pub note: Option<String>,\n"  # 4
        '    #[serde(rename = "a,b")]\n'  # 5
        "    pub id: u32,\n"  # 6
        '    #[cfg_attr(feature = "x", serde(default))]\n'  # 7
        "    pub flag: bool,\n"  # 8
        "    #[serde(\n"  # 9
        "        default,\n"  # 10
        '        skip_serializing_if = "Vec::is_empty"\n'  # 11
        "    )]\n"  # 12
        "    pub other: Vec<u8>,\n"  # 13
        "}\n"  # 14
    )
    got = [m for m in mc.generate("src/x.rs", source, set(range(15))) if m.operator == "SERDE_ARG_DROP"]
    by_line: dict[int, list[str]] = {}
    for m in got:
        by_line.setdefault(m.start, []).append(m.after)
    check("every serde attribute is mutated, a wrapped one from its first line", sorted(by_line) == [1, 3, 5, 9], sorted(by_line))
    check(
        "a wrapped attribute is rewritten on one line, one argument dropped",
        by_line[9] == ['    #[serde(skip_serializing_if = "Vec::is_empty")]\n', "    #[serde(default)]\n"],
        by_line[9],
    )
    wrapped = next(m for m in got if m.start == 9)
    check("and spans the whole attribute", (wrapped.start, wrapped.end) == (9, 12), (wrapped.start, wrapped.end))
    commented = (
        "pub struct C {\n"  # 0
        "    #[serde(\n"  # 1
        "        default, // older files omit it\n"  # 2
        '        rename = "a // b" // a string keeps its slashes\n'  # 3
        "    )]\n"  # 4
        "    pub kind: Kind, // the enum variant\n"  # 5
        "}\n"  # 6
    )
    afters = {
        m.after: m.function
        for m in mc.generate("src/x.rs", commented, {2}) if m.operator == "SERDE_ARG_DROP"
    }
    check(
        "a comment in a wrapped attribute is dropped, a string's slashes kept",
        afters == {'    #[serde(rename = "a // b")]\n': "C.kind", "    #[serde(default)]\n": "C.kind"},
        afters,
    )
    spaced = 'pub struct S {\n    #[serde(default, rename = "first  name")]\n    pub n: u8,\n}\n'
    kept = [m.after for m in mc.generate("src/x.rs", spaced, {1}) if m.operator == "SERDE_ARG_DROP"]
    check("a kept string keeps its spacing", '    #[serde(rename = "first  name")]\n' in kept, kept)
    only_inner = [m.start for m in mc.generate("src/x.rs", source, {11}) if m.operator == "SERDE_ARG_DROP"]
    check("a change to an argument's own line reaches it", only_inner == [9, 9], only_inner)
    check("a sole argument deletes the line", by_line[1] == [""], by_line[1])
    check(
        "each of two arguments is dropped in turn",
        by_line[3]
        == ['    #[serde(skip_serializing_if = "Option::is_none")]\n', "    #[serde(default)]\n"],
        by_line[3],
    )
    check("a comma inside a string is not a separator", by_line[5] == [""], by_line[5])
    check(
        "the report names the type and the field, not the function above it",
        {m.start: m.function for m in got} == {1: "Record", 3: "Record.note", 5: "Record.id", 9: "Record.other"},
        {m.start: m.function for m in got},
    )
    # The same attribute on two fields is the usual pattern, and the key holds
    # no line number: without the field in the name the second was dropped.
    twice = (
        "pub struct Record {\n"
        '    #[serde(skip_serializing_if = "Option::is_none")]\n'
        "    pub a: Option<u8>,\n"
        '    #[serde(skip_serializing_if = "Option::is_none")]\n'
        "    pub b: Option<u8>,\n"
        "}\n"
    )
    both = [m.start for m in mc.generate("src/x.rs", twice, set(range(6))) if m.operator == "SERDE_ARG_DROP"]
    check("one mutant for each field's identical attribute", both == [1, 3], both)
    # And where the field's own name repeats: two struct-like variants of one
    # enum, and a tuple's positional fields.
    shapes = (
        "pub enum E {\n"  # 0
        "    A {\n"  # 1
        "        #[serde(default)]\n"  # 2
        "        x: u8,\n"  # 3
        "    },\n"  # 4
        "    #[serde(default)]\n"  # 5
        "    B {\n"  # 6
        "        #[serde(default)]\n"  # 7
        "        x: u8,\n"  # 8
        "    },\n"  # 9
        "}\n"  # 10
        "pub struct T(\n"  # 11
        "    #[serde(default)]\n"  # 12
        "    pub HashMap<u8, u8>,\n"  # 13
        "    #[serde(default)]\n"  # 14
        "    pub u8,\n"  # 15
        ");\n"  # 16
        "pub enum D {\n"  # 17
        "    #[serde(skip)]\n"  # 18
        "    A = 1,\n"  # 19
        "    #[serde(skip)]\n"  # 20
        "    B = 2,\n"  # 21
        "}\n"  # 22
        "mod inner {\n"  # 23
        "    pub struct W<T>\n"  # 24
        "    where\n"  # 25
        "        T: Clone,\n"  # 26
        "    {\n"  # 27
        "        #[serde(default)]\n"  # 28
        "        x: T,\n"  # 29
        "    }\n"  # 30
        "    pub struct V<T> where T: Bound {\n"  # 31
        "        #[serde(default)]\n"  # 32
        "        x: T,\n"  # 33
        "    }\n"  # 34
        "}\n"  # 35
        "pub struct G<\n"  # 36
        "    T,\n"  # 37
        "> {\n"  # 38
        "    #[serde(default)]\n"  # 39
        "    a: T,\n"  # 40
        "    #[serde(default)]\n"  # 41
        "    b: T,\n"  # 42
        "}\n"  # 43
    )
    named = {
        m.start: m.function
        for m in mc.generate("src/x.rs", shapes, set(range(44)))
        if m.operator == "SERDE_ARG_DROP"
    }
    check(
        "a variant's field, a tuple's position, a where-clause and a split-generics type are named",
        named
        == {
            2: "E::A.x",
            5: "E.B",
            7: "E::B.x",
            12: "T.0",
            14: "T.1",
            18: "D.A",
            20: "D.B",
            28: "W.x",
            32: "V.x",
            39: "G.a",
            41: "G.b",
        },
        named,
    )
    check("it offers no probe", all(m.probe is None for m in got), [m.probe for m in got])
    check("and says why", "SERDE_ARG_DROP" in mc.NO_PROBE_REASON, mc.NO_PROBE_REASON)


@case("a struct literal's field value becomes `Default::default()`, and its probe wraps the value")
def _() -> None:
    source = (
        "pub enum E {\n"  # 0
        "    V {\n"  # 1
        "        a: u8,\n"  # 2
        "    },\n"  # 3
        "}\n"  # 4
        "pub struct Pair {\n"  # 5
        "    total: u8,\n"  # 6
        "}\n"  # 7
        "pub fn make(n: u8, p: Pair) -> Pair {\n"  # 8
        "    let Pair {\n"  # 9
        "        total: t,\n"  # 10
        "    } = p;\n"  # 11
        "    match p {\n"  # 12
        "        Pair {\n"  # 13
        "            total: 3,\n"  # 14
        "        } => {}\n"  # 15
        "        _ => {}\n"  # 16
        "    }\n"  # 17
        "    Pair {\n"  # 18
        '        note: Some(format!("{n}")),\n'  # 19
        "        total: n + 1\n"  # 20
        "    }; Pair {\n"  # 21
        "        n,\n"  # 22
        "        nested: Inner {\n"  # 23
        "            other: None,\n"  # 24
        "        },\n"  # 25
        "        chained: base\n"  # 26
        "            .with(n),\n"  # 27
        "    }\n"  # 28
        "}\n"  # 29
    )
    got = {m.start: m for m in mc.generate("src/x.rs", source, set(range(30))) if m.operator == "FIELD_DEFAULT"}
    split_enum = "pub enum G<\n    T,\n> {\n    V {\n        a: T,\n    },\n}\n"
    declared = [m.start for m in mc.generate("src/x.rs", split_enum, {4}) if m.operator == "FIELD_DEFAULT"]
    check("a variant of an enum whose `{` names nothing is a declaration", not declared, declared)
    below_enum = (
        "pub enum Mode { A, B }\n"  # 0
        "pub fn build(\n"  # 1
        "    a: u8,\n"  # 2
        ") {\n"  # 3
        "    let p = Pair {\n"  # 4
        "        total: a + 1,\n"  # 5
        "    };\n"  # 6
        "}\n"  # 7
    )
    built = [m.start for m in mc.generate("src/x.rs", below_enum, {5}) if m.operator == "FIELD_DEFAULT"]
    check("a literal in a fn below an enum is still a literal", built == [5], built)
    check(
        "only the literal's own, non-trivial, one-line values",
        sorted(got) == [19, 20],
        sorted(got),
    )
    note = got[19]
    check(
        "the value is replaced and the comma kept",
        note.after == "        note: Default::default(),\n",
        note.after,
    )
    check(
        "the probe wraps the value, so it fires only when the literal is built",
        note.probe == f'        note: {{ panic!("{mc.PROBE_MESSAGE}"); Some(format!("{{n}}")) }},\n',
        note.probe,
    )
    for trivial in (
        "BTreeSet::new()",
        "IndexMap::new()",
        "HashMap::<String, u8>::default()",
        "std::collections::VecDeque::new()",
        "0usize",
        'String::from("")',
        "IoInfo::default()",
        "Self::default()",
        "PathBuf::new()",
        "RefCell::new(Seen::default())",
        "AtomicU32::new(0)",
        "Arc::new(Mutex::new(Vec::new()))",
    ):
        one = f"fn f() -> Pair {{\n    Pair {{\n        seen: {trivial},\n    }}\n}}\n"
        offered = [m for m in mc.generate("src/x.rs", one, {2}) if m.operator == "FIELD_DEFAULT"]
        check(f"`{trivial}` already equals its default", not offered, offered)
    # A struct pattern inside another pattern: what follows its `}` is the
    # outer `)`, and what decides it comes after that.
    nested = (
        "fn f(r: R, x: Option<P>) {\n"  # 0
        "    match r {\n"  # 1
        "        Err(E::V {\n"  # 2
        "            a: b,\n"  # 3
        "        }) => {}\n"  # 4
        "        Ok(P {\n"  # 5
        "            a: c,\n"  # 6
        "        }) if c > 1 => {}\n"  # 7
        "        _ => {}\n"  # 8
        "    }\n"  # 9
        "    if let Some(P {\n"  # 10
        "        a: d,\n"  # 11
        "    }) = x {}\n"  # 12
        "    g(Some(P {\n"  # 13
        "        a: e + 1,\n"  # 14
        "    }));\n"  # 15
        "    if ok(&P {\n"  # 16
        "        a: e + 2,\n"  # 17
        "    }) || y {}\n"  # 18
        "}\n"  # 19
    )
    offered = [m.start for m in mc.generate("src/x.rs", nested, set(range(20))) if m.operator == "FIELD_DEFAULT"]
    check("a nested struct pattern is a pattern; a nested literal is a literal", offered == [14, 17], offered)
    one = "fn f() -> Pair {\n    Pair {\n        seen: Registry::new(),\n    }\n}\n"
    offered = [m for m in mc.generate("src/x.rs", one, {2}) if m.operator == "FIELD_DEFAULT"]
    check("a user type's `new()` is not assumed to be its default", len(offered) == 1, offered)
    one = "fn f() -> Pair {\n    Pair {\n        seen: RefCell::new(Registry::new()),\n    }\n}\n"
    offered = [m for m in mc.generate("src/x.rs", one, {2}) if m.operator == "FIELD_DEFAULT"]
    check("nor when a wrapper holds it", len(offered) == 1, offered)
    check(
        "a last field with no comma keeps none",
        got[20].after == "        total: Default::default()\n",
        got[20].after,
    )
    # A field whose type has no `Default` is refused by the compiler, which says
    # nothing about the tests.
    refused = mc.SuiteRun(1, 0, 0, [], compile_error=True, timed_out=False, seconds=1.0)
    verdict, _ = mc.classify(refused, "FIELD_DEFAULT")
    check("a refusal is set aside, not killed", verdict == "SET ASIDE", verdict)


@case("nothing inside a `#[cfg(test)]` block is offered as a candidate")
def _() -> None:
    source = (
        "pub fn real(x: u8) -> u8 {\n    if x > 0 { 1 } else { 0 }\n}\n"
        "#[cfg(test)]\nmod tests {\n"
        "    #[test]\n    fn t() {\n        if real(1) == 1 { }\n    }\n}\n"
    )
    got = mc.generate("src/x.rs", source, set(range(20)))
    check("some candidates in production code", got, "none at all")
    check(
        "no candidate inside the test module",
        all(m.start < 3 for m in got),
        [(m.start, m.operator) for m in got],
    )


ALL_OPERATORS_SOURCE = (
    "pub fn every(a: usize, b: usize, m: &mut Map) -> Option<usize> {\n"  # 0
    "    if a == b {\n"  # 1
    "        return None;\n"  # 2
    "    }\n"  # 3
    "    let flag = true;\n"  # 4
    "    let relax = a < b;\n"  # 5
    "    let both = flag || relax;\n"  # 6
    "    let hashed = compute(inner(a))?;\n"  # 7
    "    m.entry(a).or_insert(b);\n"  # 8
    "    Some(hashed)\n"  # 9
    "}\n"  # 10
    "pub fn arms(v: Option<u8>, loud: bool) -> u8 {\n"  # 11
    "    match v {\n"  # 12
    "        Some(_) if loud => 2,\n"  # 13
    "        Some(n) => n,\n"  # 14
    "        None => 0,\n"  # 15
    "    }\n"  # 16
    "}\n"  # 17
    "#[serde(default)]\n"  # 18
    "pub fn literal(a: u8) -> Pair {\n"  # 19
    "    Pair {\n"  # 20
    "        total: a + 1,\n"  # 21
    "    }\n"  # 22
    "}\n"  # 23
)

# The operator names `generate` is expected to emit for ALL_OPERATORS_SOURCE.
# Written out rather than derived from OPERATORS so that deleting an operator
# reddens this instead of quietly shrinking both sides of the comparison.
EXPECTED_OPERATORS = {
    "ARM_DELETE",
    "ARM_WIDEN",
    "BOOL_LIT_FLIP",
    "CALL_DEFAULT",
    "CMP_FLIP",
    "ENTRY_OVERWRITE",
    "FIELD_DEFAULT",
    "FN_BODY_DEFAULT",
    "GUARD_FALSE",
    "GUARD_TRUE",
    "LOGIC_FLIP",
    "ORD_RELAX",
    "SERDE_ARG_DROP",
    "TRY_DEFAULT",
}


@case("every operator the docstring names is generated, and none is named that is not")
def _() -> None:
    # The gate's own defect, one level in: four of its operators had no case here
    # at all, so `op_token_swap` could be deleted outright with this file green.
    got = mc.generate("src/x.rs", ALL_OPERATORS_SOURCE, set(range(24)))
    emitted = {m.operator for m in got}
    check("no operator missing", EXPECTED_OPERATORS <= emitted, sorted(EXPECTED_OPERATORS - emitted))
    check("no operator unexpected", emitted <= EXPECTED_OPERATORS, sorted(emitted - EXPECTED_OPERATORS))


@case("every mutant carries a reachability probe that panics")
def _() -> None:
    # The claim in the module docstring, pinned.  A mutant with no probe is
    # reported unmeasured, and an unmeasured survivor used to print under a
    # header asserting the tests execute its line.
    got = mc.generate("src/x.rs", ALL_OPERATORS_SOURCE, set(range(24)))
    check("some mutants to check", len(got) >= len(EXPECTED_OPERATORS), len(got))
    for m in got:
        if m.operator in mc.NO_PROBE_REASON:
            # The one exception, which has to say why rather than fall through
            # to "this operator built no probe".
            check(f"{m.operator} offers no probe", m.probe is None, m.probe)
            continue
        check(f"{m.operator} has a probe", m.probe is not None, m.one_line_before())
        check(
            f"{m.operator}'s probe panics",
            mc.PROBE_MESSAGE in (m.probe or ""),
            (m.operator, m.probe),
        )


ARM_SOURCE = (
    "pub fn shapes(e: Expr, n: Option<u8>) -> u8 {\n"  # 0
    "    let x = match e {\n"  # 1
    "        Expr::Value(v) => matches!(\n"  # 2
    "            v,\n"  # 3
    "            Value::A(_)\n"  # 4
    "                | Value::B(_)\n"  # 5
    "        ) as u8,\n"  # 6
    "        Expr::Block(b) if b.ok() => {\n"  # 7
    "            b.len()\n"  # 8
    "        }\n"  # 9
    "        Expr::Nested(inner) => match inner {\n"  # 10
    "            Some(_) => 1,\n"  # 11
    "            None => 2,\n"  # 12
    "        },\n"  # 13
    "        Expr::One\n"  # 14
    "        | Expr::Two => 3,\n"  # 15
    "        Expr::Cond(c) => if c {\n"  # 16
    "            1\n"  # 17
    "        } else {\n"  # 18
    "            2\n"  # 19
    "        }\n"  # 20
    "        Expr::Pair { a, .. }\n"  # 21
    "        | Expr::Other { a, .. } => a,\n"  # 22
    "        #[cfg(unix)]\n"  # 23
    "        Expr::Unix => 5,\n"  # 24
    "        Expr::X => 6, Expr::Y => 7,\n"  # 25
    "        Expr::Sum(a, b) => a\n"  # 26
    "            + b,\n"  # 27
    "        _ => 0,\n"  # 28
    "    };\n"  # 29
    "    let y = if x > 0 { 1 } else { 2 };\n"  # 30
    "    x + y\n"  # 31
    "}\n"  # 32
    "macro_rules! twice {\n"  # 33
    "    ($e:expr) => {\n"  # 34
    "        $e + $e\n"  # 35
    "    };\n"  # 36
    "}\n"  # 37
    "pub fn waits(rx: Rx, tick: Tick) -> u8 {\n"  # 38
    "    select! {\n"  # 39
    "        v = rx => v,\n"  # 40
    "        _ = tick => 0,\n"  # 41
    "    }\n"  # 42
    "}\n"  # 43
)


@case("an arm is found by its head, and spans its whole body")
def _() -> None:
    lines = ARM_SOURCE.splitlines(keepends=True)
    masks = mc.masks_for(lines)
    # (line the scan starts from) -> (start, end, has a guard, last), or None
    expected = {
        2: (2, 6, False, False),  # a body that is a multi-line macro call
        7: (7, 9, True, False),  # a guarded arm with a block body and no comma
        10: (10, 13, False, False),  # an arm whose body is a match of its own
        11: (11, 11, False, False),  # an arm of that inner match
        12: (12, 12, False, True),  # ... and its last arm
        14: (14, 15, False, False),  # an or-pattern over two lines, from its first
        15: (14, 15, False, False),  # ... and from its second
        16: (16, 20, False, False),  # an `if … else` body with no comma after it
        21: (21, 22, False, False),  # an or-pattern of struct patterns, from its first
        # 22: from its second line the arm cannot be told from one opening with a
        # leading `|`, and is left.  23 and 24: an arm under an attribute is left.
        # 25: two arms on one line cannot be cut out by whole lines, and are left.
        # 34, 40 and 41: a macro's rules and arms are not a match's.
        26: (26, 27, False, False),  # a body over two lines with no bracket around it
        28: (28, 28, False, True),  # the outer match's last arm
    }
    for i in range(len(lines)):
        arm = mc.arm_at(lines, masks, i)
        got = None if arm is None else (arm.start, arm.end, arm.guard is not None, arm.last)
        want = expected.get(i)
        check(f"line {i}", got == want, f"got {got}, want {want}: {lines[i]!r}")


@case("ARM_DELETE and ARM_WIDEN rewrite the arm they name, and keep the guard")
def _() -> None:
    lines = ARM_SOURCE.splitlines(keepends=True)
    listed = mc.generate("src/x.rs", ARM_SOURCE, {7, 14, 15})
    got = {(m.operator, m.start): m for m in listed}
    delete = got.get(("ARM_DELETE", 7))
    check("the guarded arm is deleted", delete is not None, sorted(got))
    check("the whole arm, block and all", delete.before == "".join(lines[7:10]), delete.before)
    check("and nothing is put back", delete.after == "", delete.after)
    check(
        "its probe is the arm's own head, taken first",
        delete.probe
        == f'        Expr::Block(b) if b.ok() => panic!("{mc.PROBE_MESSAGE}"),\n' + delete.before,
        delete.probe,
    )
    widen = got.get(("ARM_WIDEN", 7))
    check("the guarded arm is widened", widen is not None, sorted(got))
    check("its pattern goes and its guard stays", widen.after == "        _ if b.ok() => {\n", widen.after)
    check(
        "its probe fires when the match reaches the arm",
        widen.probe == f'        _ => panic!("{mc.PROBE_MESSAGE}"),\n' + lines[7],
        widen.probe,
    )
    widen = got.get(("ARM_WIDEN", 14))
    check("a two-line or-pattern is widened", widen is not None, sorted(got))
    check("to one `_`", widen.after == "        _ => 3,\n", widen.after)
    check("from both of its lines", widen.before == "".join(lines[14:16]), widen.before)
    check(
        "and two changed lines in one head make one mutant each, not two",
        sorted((m.operator, m.start) for m in listed if m.start == 14)
        == [("ARM_DELETE", 14), ("ARM_WIDEN", 14)],
        [(m.operator, m.start) for m in listed],
    )


@case("the last arm of a match, a body line, and a macro's arms are not arms to mutate")
def _() -> None:
    # The last arm: in a match that compiles, every value reaching it already
    # matches it, so widening it changes nothing and deleting it cannot compile.
    got = mc.generate("src/x.rs", ARM_SOURCE, {12, 28})
    check("no arm mutant on a last arm", not [m for m in got if m.operator.startswith("ARM_")], got)
    got = mc.generate("src/x.rs", ARM_SOURCE, {3, 4, 5, 8, 17, 18, 19, 27, 30, 31})
    check("no arm mutant on a body line", not [m for m in got if m.operator.startswith("ARM_")], got)
    got = mc.generate("src/x.rs", ARM_SOURCE, {34})
    check("no arm mutant in a macro_rules!", not [m for m in got if m.operator.startswith("ARM_")], got)
    # `select!` separates its arms with commas as a match does, so nothing but the
    # check that the enclosing brace is a match's tells the two apart.
    got = mc.generate("src/x.rs", ARM_SOURCE, {40, 41})
    check("no arm mutant in a select!", not [m for m in got if m.operator.startswith("ARM_")], got)


@case("a diff that changes no arm lists what it listed without the arm operators")
def _() -> None:
    # The candidates a change outside any match head produces are the six older
    # operators' and nothing else, in the same order.
    changed = {0, 3, 4, 5, 8, 17, 19, 27, 30, 31}
    full = [m.key for m in mc.generate("src/x.rs", ARM_SOURCE, changed)]
    saved = mc.OPERATORS
    mc.OPERATORS = [op for op in saved if op not in (mc.op_arm_delete, mc.op_arm_widen)]
    try:
        older = [m.key for m in mc.generate("src/x.rs", ARM_SOURCE, changed)]
    finally:
        mc.OPERATORS = saved
    check("some candidates to compare", older, older)
    check("the same list", full == older, (full, older))


# Arms whose pattern begins with a literal.  The code mask hides a literal as it
# hides a comment, and an arm finder that read its start through the mask began
# these arms after the literal, so their widening kept it: `"b" _ if loud`.
LITERAL_ARM_SOURCE = (
    "pub fn level(k: &str, c: char, loud: bool) -> u8 {\n"  # 0
    "    let a = match k {\n"  # 1
    '        "a" => 1,\n'  # 2
    '        "b" if loud => 2,\n'  # 3
    '        r"c" if loud => 3,\n'  # 4
    '        r#"d"# => 4,\n'  # 5
    "        // a comment above an arm\n"  # 6
    '        "e" | "f" => 5,\n'  # 7
    '        /* inline */ "g" => 6,\n'  # 8
    '        "h"\n'  # 9
    '        | "i" if loud => 7,\n'  # 10
    '        b"j" => 8,\n'  # 11
    "        _ => 0,\n"  # 12
    "    };\n"  # 13
    "    let b = match c {\n"  # 14
    "        'x' if loud => 1,\n"  # 15
    "        /* a comment\n"  # 16
    "           over two lines */ 'y' => 9,\n"  # 17
    "        'a'..='z' => 2,\n"  # 18
    "        _ => 0,\n"  # 19
    "    };\n"  # 20
    "    a + b\n"  # 21
    "}\n"  # 22
)


@case("an arm whose pattern begins with a literal starts at the literal, and widens to `_`")
def _() -> None:
    lines = LITERAL_ARM_SOURCE.splitlines(keepends=True)
    masks = mc.masks_for(lines)
    # (line the scan starts from) -> (start, pattern, has a guard, last), or None
    expected = {
        2: (2, '"a"', False, False),
        3: (3, '"b"', True, False),  # a guarded string literal
        4: (4, 'r"c"', True, False),  # a guarded raw string
        5: (5, 'r#"d"#', False, False),
        7: (7, '"e" | "f"', False, False),  # below a comment, which is not the arm
        8: (8, '"g"', False, False),  # after a comment on its own line
        # 9: a line holding only a literal holds no code to start a scan from; the
        # arm is found from the next line of its head.
        10: (9, '"h" | "i"', True, False),  # an or-pattern whose first line is a literal
        11: (11, 'b"j"', False, False),
        12: (12, "_", False, True),
        15: (15, "'x'", True, False),  # a guarded char literal
        17: (17, "'y'", False, False),  # after a comment over two lines
        18: (18, "'a'..='z'", False, False),  # a char range
        19: (19, "_", False, True),
    }
    for i in range(len(lines)):
        arm = mc.arm_at(lines, masks, i)
        got = None if arm is None else (arm.start, arm.pattern, arm.guard is not None, arm.last)
        want = expected.get(i)
        check(f"line {i}", got == want, f"got {got}, want {want}: {lines[i]!r}")
    listed = mc.generate("src/x.rs", LITERAL_ARM_SOURCE, set(range(len(lines))))
    widened = {m.start: m for m in listed if m.operator == "ARM_WIDEN"}
    after = {
        2: "        _ => 1,\n",
        3: "        _ if loud => 2,\n",
        4: "        _ if loud => 3,\n",
        5: "        _ => 4,\n",
        7: "        _ => 5,\n",
        8: "        /* inline */ _ => 6,\n",
        9: "        _ if loud => 7,\n",
        11: "        _ => 8,\n",
        15: "        _ if loud => 1,\n",
        17: "           over two lines */ _ => 9,\n",
        18: "        _ => 2,\n",
    }
    check("every arm but the last two is widened", sorted(widened) == sorted(after), sorted(widened))
    for start, want in after.items():
        m = widened.get(start)
        if m is None:
            continue
        check(f"line {start} widens to `_`, its guard kept", m.after == want, m.after)
        check(
            f"line {start}'s probe is a `_` arm in front of it",
            m.probe == want.split("_")[0] + f'_ => panic!("{mc.PROBE_MESSAGE}"),\n' + m.before,
            m.probe,
        )


@case("each token swap rewrites the token it is named for")
def _() -> None:
    swaps = [
        ("CMP_FLIP", "    let v = a == b;\n", "let v = a != b;"),
        ("CMP_FLIP", "    let v = a != b;\n", "let v = a == b;"),
        ("ORD_RELAX", "    let v = a < b;\n", "let v = a <= b;"),
        ("ORD_RELAX", "    let v = a > b;\n", "let v = a >= b;"),
        ("ORD_RELAX", "    let v = a <= b;\n", "let v = a < b;"),
        ("ORD_RELAX", "    let v = a >= b;\n", "let v = a > b;"),
        ("LOGIC_FLIP", "    let v = a && b;\n", "let v = a || b;"),
        ("LOGIC_FLIP", "    let v = a || b;\n", "let v = a && b;"),
        ("BOOL_LIT_FLIP", "    let v = true;\n", "let v = false;"),
        ("BOOL_LIT_FLIP", "    let v = false;\n", "let v = true;"),
    ]
    for operator, line, expected in swaps:
        source = "fn f(a: usize, b: usize) {\n" + line + "}\n"
        got = [m for m in mc.generate("src/x.rs", source, {1}) if m.operator == operator]
        check(f"{operator} generated for {line.strip()}", len(got) == 1, len(got))
        check(f"{operator} rewrote {line.strip()}", got[0].one_line_after() == expected, got[0].after)


@case("a match arm's body is wrapped, so the probe fires only if the arm is taken")
def _() -> None:
    # A match arm is not statement position, so a prepended `panic!` cannot compile
    # there — and a match arm is where a BOOL_LIT_FLIP on an option table lands.
    lines = ["            _ => true,\n"]
    got = mc.probe_for(lines, mc.masks_for(lines), 0)
    check(
        "the arm's body is wrapped",
        got.strip() == f'_ => {{ panic!("{mc.PROBE_MESSAGE}"); true }},',
        got,
    )
    lines = ["    Value::Number(n, _) => n.parse::<f64>().map(|x| x != 0.0).unwrap_or(true),\n"]
    got = mc.probe_for(lines, mc.masks_for(lines), 0)
    check("a guarded, nested arm too", "=> { panic!(" in got and got.rstrip().endswith("},"), got)
    # A body that opens a block here and closes it later is not on this line to wrap.
    lines = ["        Some(x) => {\n"]
    check(
        "an arm whose block runs past the line is refused",
        mc._match_arm_probe(lines, mc.masks_for(lines), 0) is None,
        mc._match_arm_probe(lines, mc.masks_for(lines), 0),
    )
    # The last arm of a match may omit its comma.  Without the comma the body's
    # right edge is not on the line to find, and taking the last code character
    # as the edge lops a character off the expression instead — `tru` from
    # `true`.  Refused rather than mangled.
    lines = ["        _ => true\n"]
    check(
        "a comma-less arm is refused rather than truncated",
        mc._match_arm_probe(lines, mc.masks_for(lines), 0) is None,
        mc._match_arm_probe(lines, mc.masks_for(lines), 0),
    )


@case("a predicate in a method chain is probed inside its closure")
def _() -> None:
    # The shape that let a real defect through as "unmeasured": a single-line
    # predicate mid-chain, which the tests drive on every load.
    lines = ['                .filter(|(kind, _, _)| *kind == "produces:")\n']
    got = mc.probe_for(lines, mc.masks_for(lines), 0)
    check(
        "the closure body is wrapped",
        got.strip()
        == f'.filter(|(kind, _, _)| {{ panic!("{mc.PROBE_MESSAGE}"); *kind == "produces:" }})',
        got,
    )
    # And the case it must NOT take: the mutated token can be outside the closure
    # when the chain continues, so "was the closure called" answers a different
    # question from the one asked.
    lines = ["                .map(|x| x != 0.0).unwrap_or(true)\n"]
    check(
        "a chain that continues past the closure is refused",
        mc._closure_body_probe(lines, mc.masks_for(lines), 0) is None,
        mc._closure_body_probe(lines, mc.masks_for(lines), 0),
    )
    check(
        "and it falls back to the statement probe",
        mc.probe_for(lines, mc.masks_for(lines), 0).lstrip().startswith("panic!"),
        mc.probe_for(lines, mc.masks_for(lines), 0),
    )


@case("a mutation's identity follows its text, not its line number")
def _() -> None:
    a = mc.mutation_key("src/x.rs", "f", "GUARD_FALSE", "    if a {\n", "    if false {\n")
    b = mc.mutation_key("src/x.rs", "f", "GUARD_FALSE", "  if a {\n", "  if false {\n")
    c = mc.mutation_key("src/x.rs", "f", "GUARD_FALSE", "    if b {\n", "    if false {\n")
    check("indentation does not change the key", a == b, (a, b))
    check("the mutated code does change the key", a != c, (a, c))


@case("an anchor matching twice is refused rather than applied to the first hit")
def _() -> None:
    with tempfile.TemporaryDirectory() as tmp:
        p = Path(tmp) / "x.rs"
        p.write_text("let a = 1;\nlet a = 1;\n")
        check("ambiguous anchor rejected", mc.locate(p, "let a = 1;\n") is None)
        p.write_text("let a = 1;\nlet b = 2;\n")
        check("unique anchor located", mc.locate(p, "let b = 2;\n") == (1, 1))


@case("an anchor that does not match is a harness error, not a silent skip")
def _() -> None:
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        (root / "src").mkdir()
        (root / "src" / "x.rs").write_text("line one\nline two\n")
        tree = mc.Tree(root)
        wrong = mc.Mutant(
            path="src/x.rs",
            start=0,
            end=0,
            operator="T",
            before="NOT THE TEXT\n",
            after="whatever\n",
            probe=None,
            function="f",
        )
        raised = False
        try:
            tree.apply(wrong, wrong.after)
        except mc.Harness:
            raised = True
        check("mismatch raises", raised, "apply() accepted a bad anchor")
        check("file untouched", (root / "src" / "x.rs").read_text() == "line one\nline two\n")
        tree.cleanup()


@case("a mutation that changes nothing is a harness error")
def _() -> None:
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        (root / "src").mkdir()
        (root / "src" / "x.rs").write_text("line one\n")
        tree = mc.Tree(root)
        inert = mc.Mutant(
            path="src/x.rs",
            start=0,
            end=0,
            operator="T",
            before="line one\n",
            after="line one\n",
            probe=None,
            function="f",
        )
        raised = False
        try:
            tree.apply(inert, inert.after)
        except mc.Harness:
            raised = True
        check("inert mutation raises", raised, "apply() accepted a no-op mutation")
        tree.cleanup()


@case("restore puts the original bytes back exactly")
def _() -> None:
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        (root / "src").mkdir()
        original = "alpha\nbeta\ngamma\n"
        (root / "src" / "x.rs").write_text(original)
        tree = mc.Tree(root)
        m = mc.Mutant(
            path="src/x.rs",
            start=1,
            end=1,
            operator="T",
            before="beta\n",
            after="BETA\n",
            probe=None,
            function="f",
        )
        tree.apply(m, m.after)
        check("mutation landed", (root / "src" / "x.rs").read_text() != original)
        tree.restore()
        check("restored byte for byte", (root / "src" / "x.rs").read_text() == original)
        tree.cleanup()


@case("a failing run is KILLED and the report names the test that reddened")
def _() -> None:
    run = mc.SuiteRun(
        exit_code=101,
        passed=530,
        failed=1,
        failing_tests=["runner::tests::test_directory_content_change"],
        compile_error=False,
        timed_out=False,
        seconds=12.0,
    )
    verdict, detail = mc.classify(run)
    check("verdict", verdict == "KILLED", verdict)
    check("names the test", "test_directory_content_change" in detail, detail)


@case("a red run keeps each failing test's panic message, by name")
def _() -> None:
    out = (
        "running 2 tests\n"
        "test a::first ... FAILED\n"
        "test b::second ... FAILED\n"
        "\n"
        "failures:\n"
        "\n"
        "---- a::first stdout ----\n"
        "\n"
        "thread 'a::first' panicked at tests/a.rs:3:5:\n"
        "assertion `left == right` failed\n"
        "\n"
        "---- b::second stdout ----\n"
        "thread 'b::second' panicked at tests/b.rs:9:1:\n"
        "no receiver\n"
        "\n"
        "\n"
        "failures:\n"
        "    a::first\n"
        "    b::second\n"
        "\n"
        "test result: FAILED. 0 passed; 2 failed; 0 ignored\n"
    )
    got = mc.failure_output(out)
    check("both tests", sorted(got) == ["a::first", "b::second"], got)
    check(
        "the first stops at the next header",
        got.get("a::first")
        == "thread 'a::first' panicked at tests/a.rs:3:5:\nassertion `left == right` failed",
        got.get("a::first"),
    )
    check(
        "the last stops at the list of names",
        got.get("b::second") == "thread 'b::second' panicked at tests/b.rs:9:1:\nno receiver",
        got.get("b::second"),
    )
    check("a green run has none", mc.failure_output("test result: ok. 3 passed; 0 failed\n") == {})


@case("a green run is SURVIVED and the detail is a count, not a percentage")
def _() -> None:
    run = mc.SuiteRun(
        exit_code=0,
        passed=561,
        failed=0,
        failing_tests=[],
        compile_error=False,
        timed_out=False,
        seconds=12.0,
    )
    verdict, detail = mc.classify(run)
    check("verdict", verdict == "SURVIVED", verdict)
    check("count reported", "561 passed" in detail, detail)


@case("a mutant that hangs the suite is KILLED, not a survivor")
def _() -> None:
    # A mutation that sends the suite into a loop is caught behaviour, not a
    # survivor.  Read as SURVIVED it becomes a report entry nobody can act on.
    run = mc.SuiteRun(124, 0, 0, [], compile_error=False, timed_out=True, seconds=900.0)
    verdict, detail = mc.classify(run)
    check("verdict", verdict == "KILLED", verdict)
    check("reason", "timed out" in detail, detail)


@case("a probe run that reddens without the panic firing measured nothing")
def _() -> None:
    # A probe run can go red for a reason that has nothing to do with the probe.
    # Reading the exit code alone then puts a survivor in the blocking tier on no
    # evidence, which is the shape this whole gate exists to report.
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        (root / "src").mkdir()
        (root / "src" / "x.rs").write_text("let a = 1;\n")
        tree = mc.Tree(root)
        mutant = mc.Mutant(
            path="src/x.rs",
            start=0,
            end=0,
            operator="T",
            before="let a = 1;\n",
            after="let a = 2;\n",
            probe=f'panic!("{mc.PROBE_MESSAGE}");\nlet a = 1;\n',
            function="f",
        )

        def stub(exit_code: int, probe_fired: bool, **rest):
            def fake(_root, _command, _timeout):
                return mc.SuiteRun(
                    exit_code=exit_code,
                    passed=1,
                    failed=0,
                    failing_tests=[],
                    compile_error=rest.get("compile_error", False),
                    timed_out=rest.get("timed_out", False),
                    seconds=0.1,
                    probe_fired=probe_fired,
                )

            return fake

        real = mc.run_suite
        try:
            mc.run_suite = stub(101, True)
            answer, note = mc.probe_reachability(tree, mutant, [], 1, False)
            check("the panic firing means the line was reached", answer == "yes", (answer, note))

            mc.run_suite = stub(101, False)
            answer, note = mc.probe_reachability(tree, mutant, [], 1, False)
            check("red without the panic is not 'reached'", answer == "not probed", (answer, note))
            check("and the report is told why", "without the panic" in note, note)

            mc.run_suite = stub(0, False)
            answer, note = mc.probe_reachability(tree, mutant, [], 1, False)
            check("green means no test executes it", answer == "no", (answer, note))

            mc.run_suite = stub(124, False, timed_out=True)
            answer, note = mc.probe_reachability(tree, mutant, [], 1, False)
            check("a probe that timed out measured nothing", answer == "not probed", (answer, note))

            mc.run_suite = stub(101, False, compile_error=True)
            answer, note = mc.probe_reachability(tree, mutant, [], 1, False)
            check("a probe that would not compile measured nothing", answer == "not probed", (answer, note))
        finally:
            mc.run_suite = real
        check("the file is back", (root / "src" / "x.rs").read_text() == "let a = 1;\n")
        tree.cleanup()


@case("a mutant the compiler rejects is KILLED and says so")
def _() -> None:
    run = mc.SuiteRun(0, 0, 0, [], compile_error=True, timed_out=False, seconds=1.0)
    verdict, detail = mc.classify(run)
    check("verdict", verdict == "KILLED", verdict)
    check("reason", "compiler" in detail, detail)


@case("the baseline counts ignored tests apart from passed ones")
def _() -> None:
    # A test that needs a missing tool is #[ignore]d so its skip is visible.  If
    # the parser dropped the ignored count, the report would print the same
    # green for a suite that ran everything and one that skipped half of it.
    out = (
        "test result: ok. 5 passed; 0 failed; 8 ignored; 0 measured; 0 filtered out\n"
        "test result: ok. 3 passed; 1 failed; 2 ignored; 0 measured; 0 filtered out\n"
        "test result: ok. 4 passed; 0 failed\n"
    )
    run = mc.run_suite(
        Path.cwd(), [sys.executable, "-c", f"import sys; sys.stdout.write({out!r})"], 30
    )
    check("passed summed", run.passed == 12, run.passed)
    check("failed summed", run.failed == 1, run.failed)
    check("ignored summed, a line without it read as none", run.ignored == 10, run.ignored)
    check("and printed beside them", mc.baseline_line(run) == "12 passed, 1 failed, 10 ignored")


@case("each suite run has HOME at a scratch folder it removes, the toolchain kept")
def _() -> None:
    # A mutant that drops arc's data-folder variable sends each arc the tests
    # spawn to the home directory.  Run under the developer's own HOME, that
    # leaves keyed databases in their ~/.arcform naming test folders long gone.
    # The caller's HOME here is itself a stand-in, so a regression writes into a
    # temporary folder and never into the real home.
    script = (
        "import json, os, pathlib, subprocess, sys, time\n"
        "home = pathlib.Path(os.environ['HOME'])\n"
        "ext = home / '.duckdb' / 'extensions' / 'v9' / 'httpfs.duckdb_extension'\n"
        "pathlib.Path(sys.argv[2]).write_text(json.dumps({\n"
        "    'HOME': str(home),\n"
        "    'CARGO_HOME': os.environ['CARGO_HOME'],\n"
        "    'RUSTUP_HOME': os.environ['RUSTUP_HOME'],\n"
        "    'extension': ext.is_file() and ext.read_text(),\n"
        "    'linked': (ext.parent / 'json.duckdb_extension').is_file()\n"
        "        and (ext.parent / 'json.duckdb_extension').read_text(),\n"
        "    'secrets': (home / '.duckdb' / 'stored_secrets').exists(),\n"
        "}))\n"
        "(home / '.arcform').mkdir()\n"
        "(home / '.arcform' / 'left.duckdb').write_text('x')\n"
        "if sys.argv[1] == 'hang':\n"
        "    # A grandchild in the same group, as a test binary or an arc it\n"
        "    # started would be, that writes into HOME after the timeout.  Its\n"
        "    # output goes elsewhere, so nothing waits on it to close a pipe.\n"
        "    subprocess.Popen([sys.executable, '-c',\n"
        "        'import os, pathlib, time; time.sleep(2); '\n"
        "        'p = pathlib.Path(os.environ[\"HOME\"]) / \".arcform\"; '\n"
        "        'p.mkdir(parents=True, exist_ok=True); (p / \"late.duckdb\").write_text(\"x\")'],\n"
        "        stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)\n"
        "    # Partial libtest output on stdout alone, stderr left empty.\n"
        "    print('test result: ok. 3 passed; 0 failed; 1 ignored', flush=True)\n"
        "    time.sleep(30)\n"
        "sys.exit(int(sys.argv[1]) if sys.argv[1] != 'hang' else 0)\n"
    )
    saved = {k: os.environ.get(k) for k in ("HOME", "CARGO_HOME", "RUSTUP_HOME")}
    with tempfile.TemporaryDirectory() as tmp:
        caller = Path(tmp) / "caller-home"
        # The version folder is a relative link into a cache beside it, as an
        # installation may be laid out; it must still resolve in the scratch home.
        cache = caller / ".duckdb" / "extension-cache" / "v9"
        cache.mkdir(parents=True)
        (caller / ".duckdb" / "extensions").mkdir()
        (caller / ".duckdb" / "extensions" / "v9").symlink_to(Path("..") / "extension-cache" / "v9")
        installed = cache / "httpfs.duckdb_extension"
        installed.write_text("staged")
        # And one extension file is itself a relative link to a cache outside
        # the extensions folder.
        (caller / ".duckdb" / "blobs").mkdir()
        (caller / ".duckdb" / "blobs" / "json").write_text("linked file")
        (cache / "json.duckdb_extension").symlink_to(
            Path("..") / ".." / "blobs" / "json"
        )
        (caller / ".duckdb" / "stored_secrets").mkdir()
        os.environ["HOME"] = str(caller)
        os.environ.pop("CARGO_HOME", None)
        os.environ.pop("RUSTUP_HOME", None)
        try:
            for outcome, timeout in (("0", 30), ("1", 30), ("hang", 1)):
                report = Path(tmp) / f"report-{outcome}.json"
                run = mc.run_suite(
                    Path(tmp), [sys.executable, "-c", script, outcome, str(report)], timeout
                )
                time.sleep(3 if outcome == "hang" else 0)
                check(f"{outcome}: the run reported", report.is_file(), run.exit_code)
                seen = json.loads(report.read_text())
                home = Path(seen["HOME"])
                check(f"{outcome}: HOME is not the caller's", home != caller, home)
                check(f"{outcome}: the scratch folder is gone", not home.exists(), home)
                check(
                    f"{outcome}: the caller's home is untouched",
                    not (caller / ".arcform").exists(),
                    sorted(p.name for p in caller.iterdir()),
                )
                check(
                    f"{outcome}: CARGO_HOME and RUSTUP_HOME are the real toolchain's",
                    (seen["CARGO_HOME"], seen["RUSTUP_HOME"])
                    == (str(caller / ".cargo"), str(caller / ".rustup")),
                    seen,
                )
                check(
                    f"{outcome}: the installed DuckDB extensions are there",
                    seen["extension"] == "staged",
                    seen["extension"],
                )
                check(
                    f"{outcome}: a linked extension file reads through",
                    seen["linked"] == "linked file",
                    seen["linked"],
                )
                check(f"{outcome}: stored secrets are not", not seen["secrets"], seen)
                check(
                    f"{outcome}: the verdict inputs are unchanged",
                    (run.exit_code, run.timed_out)
                    == {"0": (0, False), "1": (1, False), "hang": (124, True)}[outcome],
                    (run.exit_code, run.timed_out),
                )
            check(
                "a timed-out run keeps the output it printed",
                (run.passed, run.ignored) == (3, 1),
                (run.passed, run.ignored),
            )
            check("the staged extension survives", installed.read_text() == "staged")
            # A file where the extensions folder should be stages nothing and
            # says so, rather than starting a suite with no extensions.
            other = Path(tmp) / "other-home"
            (other / ".duckdb").mkdir(parents=True)
            (other / ".duckdb" / "extensions").write_text("not a folder")
            os.environ["HOME"] = str(other)
            try:
                mc.run_suite(Path(tmp), [sys.executable, "-c", "pass"], 30)
            except mc.Harness as exc:
                check("an extensions file is named", "not a folder" in str(exc), exc)
            else:
                check("an extensions file is a setup error", False)
            finally:
                os.environ["HOME"] = str(caller)
            # No usable temporary folder, and no home to stand in for: both are
            # setup errors (exit 3), never the survivor code a traceback gives.
            shared, mc.tempfile.tempdir = mc.tempfile.tempdir, str(Path(tmp) / "absent")
            try:
                mc.run_suite(Path(tmp), [sys.executable, "-c", "pass"], 30)
            except mc.Harness as exc:
                check("a missing temporary folder says so", "scratch home" in str(exc), exc)
            else:
                check("a missing temporary folder is a setup error", False)
            finally:
                mc.tempfile.tempdir = shared
            # Path.home's own descriptor, put back as it was found.
            owner = next(c for c in Path.__mro__ if "home" in vars(c))
            home_of = vars(owner)["home"]

            def no_home() -> Path:
                raise RuntimeError("Could not determine home directory.")

            mc.Path.home = staticmethod(no_home)
            try:
                mc.run_suite(Path(tmp), [sys.executable, "-c", "pass"], 30)
            except mc.Harness as exc:
                check("an unknown home says so", "home directory" in str(exc), exc)
            else:
                check("an unknown home is a setup error", False)
            finally:
                if owner is Path:
                    Path.home = home_of
                else:
                    del Path.home
            try:
                mc.run_suite(Path(tmp), [str(Path(tmp) / "no-such-cargo")], 30)
            except mc.Harness as exc:
                check("a command that cannot start names itself", "no-such-cargo" in str(exc), exc)
            else:
                check("a command that cannot start is a setup error", False)
            # A read-only extensions folder is copied with its modes, and the
            # scratch home must still be removed; an unreadable one is a setup
            # error, not a crash.
            installed.parent.chmod(0o555)
            try:
                report = Path(tmp) / "report-readonly.json"
                run = mc.run_suite(
                    Path(tmp), [sys.executable, "-c", script, "0", str(report)], 30
                )
                home = Path(json.loads(report.read_text())["HOME"])
                check("a read-only extensions folder is still removed", not home.exists(), home)
                check("and the caller's keeps its mode", installed.parent.stat().st_mode & 0o777 == 0o555)
                # A file that cannot be read, injected so the case holds as root.
                def unreadable(src: str, dst: str) -> None:
                    raise PermissionError(13, "Permission denied", src)

                linked = mc._link_or_copy
                mc._link_or_copy = unreadable
                # Scratch homes go to a folder of this case's own, so another
                # gate running beside it cannot look like a leak.
                private = Path(tmp) / "scratch"
                private.mkdir()
                shared, mc.tempfile.tempdir = mc.tempfile.tempdir, str(private)
                try:
                    mc.run_suite(Path(tmp), [sys.executable, "-c", "pass"], 30)
                except mc.Harness as exc:
                    check("an unreadable one names its folder", "could not stage" in str(exc), exc)
                else:
                    check("an unreadable extensions folder is a setup error", False)
                finally:
                    mc._link_or_copy = linked
                    mc.tempfile.tempdir = shared
                left = list(private.iterdir())
                check("and leaves no scratch home behind", not left, left)
            finally:
                installed.parent.chmod(0o755)
            os.environ["CARGO_HOME"] = "/elsewhere/cargo"
            env = mc.scratch_environment(Path("/scratch"))
            check(
                "a CARGO_HOME the caller set is kept",
                env["CARGO_HOME"] == "/elsewhere/cargo",
                env.get("CARGO_HOME"),
            )
            check("and HOME still moves", env["HOME"] == "/scratch", env["HOME"])
        finally:
            for key, value in saved.items():
                if value is None:
                    os.environ.pop(key, None)
                else:
                    os.environ[key] = value


@case("a timed-out run returns when a descendant in its own group holds its output open")
def _() -> None:
    # A shell test starts arc in a process group of its own; a mutant that stops
    # it exiting leaves it holding the suite's pipes after the group is killed.
    script = (
        "import pathlib, subprocess, sys, time\n"
        "child = subprocess.Popen([sys.executable, '-c', 'import time; time.sleep(60)'],\n"
        "                         start_new_session=True)\n"
        "pathlib.Path(sys.argv[1]).write_text(str(child.pid))\n"
        "# Partial libtest output on stderr alone, stdout left empty.\n"
        "print('test result: ok. 2 passed; 0 failed', file=sys.stderr, flush=True)\n"
        "time.sleep(60)\n"
    )
    saved = mc.AFTER_KILL_SECONDS
    mc.AFTER_KILL_SECONDS = 1
    real_home = os.environ.get("HOME")
    with tempfile.TemporaryDirectory() as tmp:
        # An empty stand-in home, so staging the real extensions takes no time.
        os.environ["HOME"] = tmp
        pid_file = Path(tmp) / "pid"
        started = time.monotonic()
        try:
            run = mc.run_suite(Path(tmp), [sys.executable, "-c", script, str(pid_file)], 1)
        finally:
            mc.AFTER_KILL_SECONDS = saved
            if real_home is None:
                os.environ.pop("HOME", None)
            else:
                os.environ["HOME"] = real_home
            if pid_file.is_file():
                try:
                    os.kill(int(pid_file.read_text()), signal.SIGKILL)
                except ProcessLookupError:
                    pass
        elapsed = time.monotonic() - started
        check("the descendant started", pid_file.is_file())
    check("it returned well before the descendant's 60s", elapsed < 15, f"{elapsed:.1f}s")
    check("as a timeout", (run.exit_code, run.timed_out) == (124, True), run.exit_code)
    check("keeping the output that arrived", run.passed == 2, run.passed)


@case("a gate sent SIGTERM mid-run stops its suite and removes the scratch home")
def _() -> None:
    # The suite runs in a session of its own, so the signal does not reach it;
    # the gate has to unwind through its own cleanup and kill the suite's group.
    with tempfile.TemporaryDirectory() as tmp:
        report = Path(tmp) / "home"
        suite = (
            "import json, os, pathlib, sys, time\n"
            "pathlib.Path(sys.argv[1]).write_text(\n"
            "    json.dumps({'home': os.environ['HOME'], 'pid': os.getpid()}))\n"
            "time.sleep(60)\n"
        )
        driver = (
            "import importlib.util, sys\n"
            "from pathlib import Path\n"
            "spec = importlib.util.spec_from_file_location('mc', sys.argv[1])\n"
            "mc = importlib.util.module_from_spec(spec)\n"
            "sys.modules['mc'] = mc\n"
            "spec.loader.exec_module(mc)\n"
            "mc.exit_on_termination()\n"
            "mc.run_suite(Path(sys.argv[2]), [sys.executable, '-c', sys.argv[3], sys.argv[4]], 60)\n"
        )
        # An empty stand-in home, so staging the real extensions takes no time.
        caller = Path(tmp) / "caller-home"
        caller.mkdir()
        gate = subprocess.Popen(
            [sys.executable, "-B", "-c", driver, str(GATE), tmp, suite, str(report)],
            env=dict(os.environ, HOME=str(caller)),
        )
        pid = None
        try:
            deadline = time.monotonic() + 20
            while not report.is_file() and time.monotonic() < deadline:
                time.sleep(0.1)
            time.sleep(0.2)
            check("the suite started", report.is_file())
            seen = json.loads(report.read_text())
            home, pid = seen["home"], seen["pid"]
            gate.send_signal(signal.SIGTERM)
            try:
                code = gate.wait(timeout=20)
            except subprocess.TimeoutExpired:
                code = None
            time.sleep(0.5)
            try:
                os.kill(pid, 0)
                alive = True
            except ProcessLookupError:
                alive = False
        finally:
            if gate.poll() is None:
                gate.kill()
            if pid is not None:
                try:
                    os.kill(pid, signal.SIGKILL)
                except ProcessLookupError:
                    pass
        check("the gate exits as terminated", code == 128 + signal.SIGTERM, code)
        check("the suite is stopped", not alive, pid)
        check("the scratch home is removed", not Path(home).exists(), home)


@case("a kill is attributed to a test, the compiler or a timeout")
def _() -> None:
    red = mc.SuiteRun(101, 1, 1, ["t"], compile_error=False, timed_out=False, seconds=1.0)
    refused = mc.SuiteRun(101, 0, 0, [], compile_error=True, timed_out=False, seconds=1.0)
    hung = mc.SuiteRun(124, 0, 0, [], compile_error=False, timed_out=True, seconds=9.0)
    check("a red test", mc.kill_cause(red) == "test", mc.kill_cause(red))
    check("a compiler refusal", mc.kill_cause(refused) == "compiler", mc.kill_cause(refused))
    check("a timeout", mc.kill_cause(hung) == "timeout", mc.kill_cause(hung))


@case("the report counts kills by a test apart from kills by the compiler")
def _() -> None:
    import contextlib
    import io

    def mutant(name: str, killed_by: str) -> object:
        m = mc.Mutant(
            path="src/x.rs", start=0, end=0, operator="GUARD_FALSE",
            before=f"{name}\n", after="x\n", probe=None, function=name,
        )
        m.verdict, m.killed_by = "KILLED", killed_by
        return m

    done = [mutant("a", "test"), mutant("b", "compiler"), mutant("c", "compiler"), mutant("d", "timeout")]
    baseline = mc.SuiteRun(0, 7, 0, [], compile_error=False, timed_out=False, seconds=1.0, ignored=3)
    buf = io.StringIO()
    with contextlib.redirect_stdout(buf):
        code = mc.report(done, [], {}, baseline, ["cargo", "test"], 60.0, False)
    out = buf.getvalue()
    check("still a pass", code == 0, out)
    check("the total", "  killed          4\n" in out, out)
    check("by a test", "    by a test         1\n" in out, out)
    check("by the compiler", "    by the compiler   2 " in out, out)
    check("by a timeout", "    by a timeout      1\n" in out, out)
    check("the baseline's ignored count", "7 passed, 0 failed, 3 ignored" in out, out)
    check("whether uv was found", "\nuv                " in out, out)
    check("which DuckDB library", "\nduckdb library    " in out, out)


@case("the report says which DuckDB library the build links")
def _() -> None:
    saved = os.environ.get("DUCKDB_LIB_DIR")
    try:
        with tempfile.TemporaryDirectory() as tmp:
            os.environ["DUCKDB_LIB_DIR"] = tmp
            state = dict(mc.environment(["cargo", "test"]))["duckdb library"]
            check("an empty directory is named as holding none", "holds no DuckDB library" in state, state)
            (Path(tmp) / "libduckdb.so").write_bytes(b"")
            state = dict(mc.environment(["cargo", "test"]))["duckdb library"]
            check("a library there is named", state.endswith("libduckdb.so"), state)
            state = dict(mc.environment(["cargo", "test", "--features", "mcp,bundled-duckdb"]))["duckdb library"]
            check("a bundled build links none", "compiled in" in state, state)
        del os.environ["DUCKDB_LIB_DIR"]
        state = dict(mc.environment(["cargo", "test"]))["duckdb library"]
        check("unset is said", "unset" in state, state)
    finally:
        if saved is None:
            os.environ.pop("DUCKDB_LIB_DIR", None)
        else:
            os.environ["DUCKDB_LIB_DIR"] = saved


@case("a malformed ruling is refused rather than read as an empty registry")
def _() -> None:
    with tempfile.TemporaryDirectory() as tmp:
        p = Path(tmp) / "eq.txt"
        p.write_text("# a comment\nabc123\tsrc/x.rs\tf\tGUARD_FALSE\n")
        raised = False
        try:
            mc.load_equivalents(p)
        except mc.Harness:
            raised = True
        check("short record raises", raised, "a four-field ruling was accepted")
        p.write_text("abc123\tsrc/x.rs\tf\tGUARD_FALSE\t2026-08-19\tunreachable in production\n")
        rulings = mc.load_equivalents(p)
        check("well-formed record parses", "abc123" in rulings, rulings)
        check("reason carried", "unreachable" in rulings["abc123"], rulings)


CFG_SOURCE = (
    "pub fn plain() -> u8 {\n    if true { 1 } else { 0 }\n}\n"  # 0 1 2
    '#[cfg(feature = "mcp")]\n'  # 3
    "pub fn gated() -> u8 {\n    if true { 2 } else { 0 }\n}\n"  # 4 5 6
    '#[cfg(all(test, feature = "mcp"))]\n'  # 7
    "mod gated_tests {\n    fn t() { if true { } }\n}\n"  # 8 9 10
    '#[cfg(not(feature = "opendal"))]\n'  # 11
    "pub fn without() -> u8 {\n    if true { 3 } else { 0 }\n}\n"  # 12 13 14
)


@case("a test module behind `#[cfg(all(test, ...))]` is still test code")
def _() -> None:
    # Found by running the gate over src/operator.rs: an exact-string match on
    # `#[cfg(test)]` offered every line of a whole test module as a candidate,
    # because that module is spelled `#[cfg(all(test, feature = "mcp"))]`.
    lines = CFG_SOURCE.splitlines(keepends=True)
    marked = mc.test_region(lines, mc.masks_for(lines))
    check("the all(test, ..) module is skipped", {7, 8, 9, 10} <= marked, sorted(marked))
    check("the plain function is not", 1 not in marked, sorted(marked))
    check("the feature-gated function is not", 5 not in marked, sorted(marked))
    got = mc.generate("src/x.rs", CFG_SOURCE, set(range(len(lines))))
    check(
        "and nothing inside it is a candidate",
        all(not (7 <= m.start <= 10) for m in got),
        [(m.start, m.operator) for m in got],
    )


@case("a file declared by `#[cfg(test)] mod name;` is test code, and so is what it declares")
def _() -> None:
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        for path, text in {
            "src/lib.rs": "mod a;\n#[cfg(test)]\nmod fixtures;\nmod plain;\n",
            "src/a.rs": "mod part;\n\n#[cfg(test)]\n// why it is apart\n#[allow(dead_code)]\nmod tests;\n"
            '#[cfg(all(test, feature = "mcp"))]\nmod gated_tests;\n'
            '#[cfg(any(test, feature = "mcp"))]\nmod shared;\n'
            "#[cfg(not(test))]\nmod real;\n",
            "src/a/tests.rs": "mod one;\n",
            "src/plain/mod.rs": "#[cfg(test)]\nmod tests;\n",
        }.items():
            (root / path).parent.mkdir(parents=True, exist_ok=True)
            (root / path).write_text(text)
        for path in (
            "src/fixtures.rs",
            "src/a/tests.rs",
            "src/a/tests/one.rs",
            "src/a/gated_tests.rs",
            "src/plain/tests.rs",
            "src/plain/tests/mod.rs",
        ):
            check(f"{path} is test code", mc.is_test_file(root, path))
        for path in (
            "src/lib.rs",
            "src/a.rs",
            "src/a/part.rs",
            "src/a/shared.rs",
            "src/a/real.rs",
            "src/plain/mod.rs",
            "src/undeclared.rs",
        ):
            check(f"{path} is not", not mc.is_test_file(root, path))


@case("code moved unchanged to another file is left out, and an edit inside it is not")
def _() -> None:
    import subprocess as sp

    def item(name: str) -> str:
        return (
            f"fn {name}(n: u8) -> u8 {{\n    let {name}_a = n + 1;\n    let {name}_b = {name}_a + 2;\n"
            f"    let {name}_d = {name}_b + 4;\n\n"
            f"    let {name}_c = {name}_d + 3;\n    if {name}_c == 9 {{\n        return 0;\n    }}\n    {name}_c\n}}\n"
        )

    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        (root / "src").mkdir()

        def g(*args: str) -> None:
            identity = ["-c", "user.name=selftest", "-c", "user.email=selftest@example.invalid"]
            sp.run(["git", *identity, *args], cwd=root, capture_output=True, check=True)

        names = ("plain", "edited", "copied", "wrapped", "shuffled")
        (root / "src/a.rs").write_text(
            "\n".join(item(n) for n in names) + "\nfn stays() {}\n" * 40
        )
        (root / "src/tiny.rs").write_text("fn tiny() -> bool {\n    true\n}\nfn rest() {}\n")
        (root / "src/lib.rs").write_text("mod a;\n#[cfg(test)]\nmod helpers;\n")
        (root / "src/helpers.rs").write_text(item("helper"))
        (root / "src/inline.rs").write_text(
            "fn real() {}\n\n#[cfg(test)]\n" + item("gated")
        )
        # The removed `-- ` line reads as a `--- ` file header in the diff.
        # The rest is there so git reads a deleted file, not a renamed one.
        (root / "src/gone.rs").write_text(
            'const Q: &str = "\n-- a query\n";\n'
            + item("below")
            + "".join(f"fn dropped_{n}() {{}}\n" for n in range(60))
        )
        g("init", "-q", "-b", "trunk")
        g("add", "-A")
        g("commit", "-qm", "base")

        files = {
            "below": item("below"),
            "promoted": item("helper"),
            "ungated": item("gated"),
            "plain": item("plain").replace("fn plain", "pub(super) fn plain"),
            "edited": item("edited").replace("== 9", "== 8"),
            "copied": item("copied"),
            "again": item("copied"),
            "wrapped": "mod w {\n" + "".join(
                f"    {line}\n" if line else "\n" for line in item("wrapped").splitlines()
            ) + "}\n",
            "little": "fn tiny() -> bool {\n    true\n}\n",
        }
        for name, text in files.items():
            (root / f"src/{name}.rs").write_text(text)
        (root / "src/a.rs").write_text("\nfn stays() {}\n" * 40 + item("shuffled"))
        (root / "src/tiny.rs").write_text("fn rest() {}\n")
        (root / "src/lib.rs").write_text("mod a;\nmod promoted;\n")
        (root / "src/inline.rs").write_text("fn real() {}\n")
        (root / "src/helpers.rs").unlink()
        (root / "src/gone.rs").unlink()
        g("add", "-A")

        moved = mc.moved_lines(root, "trunk")
        whole = set(range(11))
        check("a function moved with its visibility changed", moved.get("src/plain.rs") == whole, moved)
        edited = moved.get("src/edited.rs", set())
        check("the edited line is still mutated", 6 not in edited, edited)
        check("the lines before the edit are not", {0, 1, 2, 3, 4, 5} <= edited, edited)
        copies = [moved.get(f"src/{n}.rs", set()) for n in ("copied", "again")]
        check("one removed function accounts for one copy", sorted(map(len, copies)) == [0, 11], copies)
        check("a block indented under something new", "src/wrapped.rs" not in moved, moved)
        check("a run too short to call a move", "src/little.rs" not in moved, moved)
        check("a function under a line that reads as a file header", moved.get("src/below.rs") == whole, moved)
        reached = mc.changed_lines(root, "trunk", None)
        check("a test file renamed into production is read", reached.get("src/promoted.rs") == whole, reached)
        check("a helper from a test file is new code", "src/promoted.rs" not in moved, moved)
        check("a helper from a `#[cfg(test)]` item is new code", "src/ungated.rs" not in moved, moved)
        check("code moved within its own file", "src/a.rs" not in moved, moved)


@case("a hashed raw string masks its own contents and nothing after it")
def _() -> None:
    # `r#"..."#` was not recognised at all: the mask looked at the character
    # before a quote and only knew `r"`, so the hashed form was parsed as an
    # ordinary string ending at the first quote INSIDE it.  Everything after that
    # -- braces and all -- was marked as code.
    line = 'let s = r#"{"zebra": "quokka"} == 1"#; let n = 1 == 2;\n'
    mask, *_ = mc.code_mask(line)
    text = "".join(line[i] for i, ok in enumerate(mask) if ok)
    # The words are the assertion: parsed as an ordinary string, the literal's
    # quotes pair up wrongly and its content lands OUTSIDE the pairs, so these
    # come back marked as code.
    check("content between the inner quotes is masked", "zebra" not in text, text)
    check("and so is the rest of it", "quokka" not in text, text)
    check("a == inside the literal is not a candidate", text.count("==") == 1, text)
    check("and code after the literal is still code", "let n" in text, text)


@case("a raw string spanning lines does not leak its braces into the cfg scan")
def _() -> None:
    # The real one, from src/operator.rs: a multi-line `r#"..."#` JSON fixture
    # inside `#[cfg(test)] mod tests`.  Its opening line carries an unmatched `{`,
    # which the brace matcher counted, closed the module a thousand lines early,
    # and offered every test after it as a candidate.
    source = (
        "pub fn before() -> u8 { if true { 1 } else { 0 } }\n"  # 0
        "#[cfg(test)]\n"  # 1
        "mod tests {\n"  # 2
        "    fn fixture() -> &'static str {\n"  # 3
        '        r#"{"a": {\n'  # 4
        '            "b": 1}}"#\n'  # 5
        "    }\n"  # 6
        "    fn t() { if true { } }\n"  # 7
        "}\n"  # 8
        "pub fn after() -> u8 { if true { 3 } else { 0 } }\n"  # 9
    )
    lines = source.splitlines(keepends=True)
    marked = mc.test_region(lines, mc.masks_for(lines))
    check("the module runs to its real closing brace", {2, 7, 8} <= marked, sorted(marked))
    check("production before it is not test code", 0 not in marked, sorted(marked))
    check("production after it is not test code", 9 not in marked, sorted(marked))
    got = mc.generate("src/x.rs", source, set(range(len(lines))))
    check(
        "so nothing inside the module is a candidate",
        all(not (1 <= m.start <= 8) for m in got),
        [(m.start, m.operator) for m in got],
    )
    check(
        "while the production functions either side still are",
        {m.start for m in got} == {0, 9},
        [(m.start, m.operator) for m in got],
    )


@case("a changed line behind a feature turns that feature on for the test run")
def _() -> None:
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        (root / "src").mkdir()
        (root / "src" / "x.rs").write_text(CFG_SOURCE)
        (root / "Cargo.toml").write_text(
            '[package]\nname = "x"\nversion = "0.0.0"\n\n[features]\nmcp = []\nopendal = []\n'
        )
        check("features are read from the manifest", mc.declared_features(root) == {"mcp", "opendal"})

        args, unknown = mc.features_for(root, {"src/x.rs": {5}})
        check("gated line asks for its feature", args == ["--features", "mcp"], args)
        check("nothing unknown", unknown == [], unknown)

        args, _ = mc.features_for(root, {"src/x.rs": {1}})
        check("ungated line asks for nothing", args == [], args)

        # `not(feature = ..)` inverts the sense: turning the feature ON removes
        # the code, so it must not be requested.
        args, _ = mc.features_for(root, {"src/x.rs": {13}})
        check("a negated cfg asks for nothing", args == [], args)

        args, _ = mc.features_for(root, {"src/mcp/mod.rs": {1}})
        check("src/mcp/ still asks for mcp by path", args == ["--features", "mcp"], args)

        (root / "Cargo.toml").write_text('[package]\nname = "x"\nversion = "0.0.0"\n')
        args, unknown = mc.features_for(root, {"src/x.rs": {5}})
        check("an undeclared feature is not passed to cargo", args == [], args)
        check("but it is named", unknown == ["mcp"], unknown)


@case("candidates run newest change first, round-robin by function within an age")
def _() -> None:
    def m(path: str, fn: str, line: int) -> object:
        return mc.Mutant(path, line, line, "GUARD_FALSE", "x\n", "y\n", None, fn)

    old_a1, old_a2, old_b = m("src/a.rs", "a", 1), m("src/a.rs", "a", 2), m("src/a.rs", "b", 9)
    fix = m("src/a.rs", "a", 3)  # low in a function the branch already changed
    wip = m("src/c.rs", "c", 5)
    unknown = m("src/d.rs", "d", 1)  # blame could not date it
    ages = {"src/a.rs": {1: 2, 2: 2, 3: 1, 9: 2}, "src/c.rs": {5: 0}}
    got = mc.prioritise([old_a1, old_a2, old_b, fix, wip, unknown], ages)
    check(
        "uncommitted, then the newest commit, then older, then undated",
        got == [wip, fix, old_a1, old_b, old_a2, unknown],
        [(x.path, x.start) for x in got],
    )
    flat = mc.prioritise([old_a1, old_a2, old_b])
    check("without ages it is plain round-robin", flat == [old_a1, old_b, old_a2], flat)


@case("incremental compilation defaults on and respects caller overrides")
def _() -> None:
    saved = os.environ.get("CARGO_INCREMENTAL")
    try:
        os.environ.pop("CARGO_INCREMENTAL", None)
        env = mc.scratch_environment(Path("/scratch"))
        check("CARGO_INCREMENTAL defaults to 1", env.get("CARGO_INCREMENTAL") == "1", env.get("CARGO_INCREMENTAL"))
        report_state = dict(mc.environment(["cargo", "test"]))["incremental"]
        check("environment reports incremental default", "CARGO_INCREMENTAL=1" in report_state, report_state)
        os.environ["CARGO_INCREMENTAL"] = "0"
        env = mc.scratch_environment(Path("/scratch"))
        check("an explicit caller value is kept", env.get("CARGO_INCREMENTAL") == "0", env.get("CARGO_INCREMENTAL"))
        report_state = dict(mc.environment(["cargo", "test"]))["incremental"]
        check("environment reports caller value", report_state == "CARGO_INCREMENTAL=0", report_state)
    finally:
        if saved is None:
            os.environ.pop("CARGO_INCREMENTAL", None)
        else:
            os.environ["CARGO_INCREMENTAL"] = saved


@case("module prefixes, integration matching and target banners narrow each file accurately")
def _() -> None:
    check(
        "nested module yields narrowest-first prefixes",
        mc.module_prefixes_for("src/lake/store.rs") == ["lake::store::", "lake::"],
        mc.module_prefixes_for("src/lake/store.rs"),
    )
    check(
        "mod.rs collapses to its directory",
        mc.module_prefixes_for("src/lake/mod.rs") == ["lake::"],
        mc.module_prefixes_for("src/lake/mod.rs"),
    )
    check(
        "crate roots produce no narrow prefix",
        mc.module_prefixes_for("src/lib.rs") == [] and mc.module_prefixes_for("src/main.rs") == [],
    )
    pkg = mc.PackageLayout(
        name="demo",
        rel_root="",
        has_lib=True,
        has_enabled_bin=True,
        has_test_examples=False,
        integration_tests=[
            ("alpha_cli", "tests/alpha_cli.rs"),
            ("alpha_extra", "tests/alpha_extra.rs"),
            ("beta_changed", "tests/beta_changed.rs"),
            ("unrelated_z", "tests/unrelated_z.rs"),
        ],
        lib_tests={
            "lake::store::tests::a",
            "lake::check::tests::b",
            "alpha::tests::only_one",
        },
    )
    check(
        "prefixes keep only strictly widening matches",
        mc.matching_module_prefixes("src/lake/store.rs", pkg) == ["lake::store::", "lake::"],
        mc.matching_module_prefixes("src/lake/store.rs", pkg),
    )
    check(
        "a leaf with no own tests falls back to its parent module",
        mc.matching_module_prefixes("src/lake/missing.rs", pkg) == ["lake::"],
        mc.matching_module_prefixes("src/lake/missing.rs", pkg),
    )
    check(
        "changed matching tests come first, then other changed, then name-matched, never unrelated",
        mc.matching_integration_tests("src/alpha.rs", pkg, {"beta_changed", "alpha_cli"})
        == ["alpha_cli", "beta_changed", "alpha_extra"],
        mc.matching_integration_tests("src/alpha.rs", pkg, {"beta_changed", "alpha_cli"}),
    )
    cargo_out = (
        "\x1b[1m\x1b[92m     Running\x1b[0m unittests src/lib.rs (target/debug/deps/demo-123)\n"
        "running 10 tests\n"
        "test result: ok. 10 passed; 0 failed; 0 ignored\n"
        "\x1b[1m\x1b[92m     Running\x1b[0m unittests src/main.rs (target/debug/deps/demo-456)\n"
        "running 2 tests\n"
        "test result: ok. 2 passed; 0 failed; 0 ignored\n"
        "\x1b[1m\x1b[92m     Running\x1b[0m tests/unrelated_z.rs (target/debug/deps/unrelated_z-789)\n"
        "running 1 test\n"
        "test z_fails ... FAILED\n"
        "test result: FAILED. 0 passed; 1 failed; 0 ignored\n"
        "\x1b[1m\x1b[92m   Doc-tests\x1b[0m demo\n\n"
        "running 3 tests\n"
        "test result: ok. 3 passed; 0 failed; 0 ignored\n"
    )
    failed_target, doctests, bin_tests = mc.parse_target_summary(cargo_out)
    check("failing target parsed", failed_target == ("test", "tests/unrelated_z.rs"), failed_target)
    check("doctest count parsed", doctests == 3, doctests)
    check("bin test count parsed", bin_tests == 2, bin_tests)


@case("grouped test targets run the matching files first and every other test after")
def _() -> None:
    with tempfile.TemporaryDirectory() as d:
        tests = Path(d) / "tests"
        (tests / "common").mkdir(parents=True)
        (tests / "common" / "mod.rs").write_text("")
        (tests / "alpha_cli.rs").write_text("")
        (tests / "suite.rs").write_text("//! mod prose;\nmod common;\nmod alpha_cli;\nmod absent;\n")
        found = mc.test_files_declared_in(Path(d), "tests/suite.rs")
        check("a root's test files are read, not its helpers", found == {"alpha_cli": "tests/alpha_cli.rs"}, found)
        (tests / "elsewhere").mkdir()
        (tests / "elsewhere" / "real.rs").write_text("")
        (tests / "suite.rs").write_text(
            '#[cfg(unix)]\n#[path = "elsewhere/real.rs"]\n#[allow(dead_code)]\nmod named;\nmod alpha_cli;\n'
        )
        found = mc.test_files_declared_in(Path(d), "tests/suite.rs")
        want = {"named": "tests/elsewhere/real.rs", "alpha_cli": "tests/alpha_cli.rs"}
        check("the file a #[path] names is the one read", found == want, found)
        found = mc.test_files_declared_in(Path(d), "tests/alpha_cli.rs")
        check("a file that declares none is a target of one file", found == {}, found)

    pkg = mc.PackageLayout(
        name="demo",
        rel_root="",
        has_lib=False,
        has_enabled_bin=False,
        has_test_examples=False,
        integration_tests=[
            ("extra", "tests/extra.rs"),
            ("own_env", "tests/own_env.rs"),
            ("suite", "tests/suite.rs"),
        ],
        test_modules={"extra": ["gamma_run"], "suite": ["alpha_cli", "beta_changed", "unrelated_z"]},
    )
    layout = mc.WorkspaceLayout([pkg], {"beta_changed"}, has_doctests=False, has_bin_tests=False)
    mutant = mc.Mutant(
        path="src/alpha.rs", start=1, end=1, operator="GUARD_FALSE", before="if a {\n",
        after="if false {\n", probe=f'if panic!("{mc.PROBE_MESSAGE}") {{\n', function="f",
    )
    base = ["cargo", "test", "-p", "demo"]
    both = [*base, "--test", "extra", "--test", "suite", "--"]
    seen: list[list[str]] = []
    failing: list[str] = []  # the one command to fail, and the test it names

    def stub(_root, cmd, _timeout):
        seen.append(cmd)
        if failing and cmd == failing[0]:
            return mc.SuiteRun(101, 0, 1, [failing[1]], False, False, 0.1, failing_target=("test", "tests/suite.rs"))
        return mc.SuiteRun(0, 1, 0, [], False, False, 0.1)

    real = mc.run_suite
    mc.run_suite = stub
    try:
        killers: dict[tuple[str, str], object] = {}
        run, stage = mc.run_staged(Path("."), layout, [], ["cargo", "test"], mutant, killers, 60)
        rest = [*both, "--skip", "beta_changed::", "--skip", "alpha_cli::"]
        check(
            "a survivor ran the changed and matching files, then all the rest, then the lone target",
            stage == "full"
            and seen == [[*both, "beta_changed::", "alpha_cli::"], rest, [*base, "--test", "own_env"]],
            seen,
        )
        seen.clear()
        failing[:] = [rest, "unrelated_z::holds_it"]
        run, stage = mc.run_staged(Path("."), layout, [], ["cargo", "test"], mutant, killers, 60)
        check("a test in no matching file still kills", run.exit_code == 101 and stage == "test:suite", stage)
        check(
            "and is remembered by its target and full name",
            killers[("src/alpha.rs", "f")] == ("test", "suite", "unrelated_z::holds_it"),
            killers,
        )
        seen.clear()
        failing.clear()
        mc.run_staged(Path("."), layout, [], ["cargo", "test"], mutant, killers, 60)
        check(
            "the next mutant tries that test alone, then its file ahead of the matching ones",
            seen[:2]
            == [
                [*base, "--test", "suite", "--", "unrelated_z::holds_it", "--exact"],
                [*both, "unrelated_z::", "beta_changed::", "alpha_cli::"],
            ],
            seen,
        )
    finally:
        mc.run_suite = real


@case("staged execution stops on first kill, remembers killers, and checks everything before SURVIVED")
def _() -> None:
    pkg = mc.PackageLayout(
        name="demo",
        rel_root="",
        has_lib=True,
        has_enabled_bin=True,
        has_test_examples=False,
        integration_tests=[
            ("alpha_cli", "tests/alpha_cli.rs"),
            ("alpha_extra", "tests/alpha_extra.rs"),
            ("unrelated_z", "tests/unrelated_z.rs"),
        ],
        lib_tests={"alpha::tests::k1", "beta::tests::other"},
    )
    layout = mc.WorkspaceLayout(
        packages=[pkg],
        changed_tests={"alpha_cli"},
        has_doctests=True,
        has_bin_tests=False,
    )

    def mutant(fn: str, line: int) -> object:
        return mc.Mutant(
            path="src/alpha.rs",
            start=line,
            end=line,
            operator="GUARD_FALSE",
            before="if a {\n",
            after="if false {\n",
            probe=f'if panic!("{mc.PROBE_MESSAGE}") {{\n',
            function=fn,
        )

    def ok_run(passed: int = 1) -> object:
        return mc.SuiteRun(0, passed, 0, [], False, False, 0.1)

    def fail_run(test_name: str, target: tuple[str, str] | None = None, probe_fired: bool = False) -> object:
        return mc.SuiteRun(101, 0, 1, [test_name], False, False, 0.1, probe_fired=probe_fired, failing_target=target)

    real = mc.run_suite
    try:
        # 1) Killed in Stage 1 (`lib:alpha::`): refreshes bins first, runs alpha::, stops early.
        seen: list[list[str]] = []

        def stub_stage1(_root, cmd, _timeout):
            seen.append(cmd)
            if "--lib" in cmd and "alpha::" in cmd:
                return fail_run("alpha::tests::k1", ("lib", "src/lib.rs"))
            return ok_run()

        mc.run_suite = stub_stage1
        killers: dict[tuple[str, str], object] = {}
        run, stage = mc.run_staged(Path("."), layout, [], ["cargo", "test"], mutant("f", 1), killers, 60)
        check("stage 1 kill exits non-zero", run.exit_code == 101 and stage == "lib:alpha::", (run.exit_code, stage))
        check(
            "only build --bins and --lib alpha:: ran",
            seen
            == [
                ["cargo", "build", "-p", "demo", "--bins"],
                ["cargo", "test", "-p", "demo", "--lib", "--", "alpha::"],
            ],
            seen,
        )
        check("killer remembered for (path, fn)", killers[("src/alpha.rs", "f")] == ("lib", "", "alpha::tests::k1"), killers)

        # 2) Next mutant in same fn tries remembered --lib killer with --exact first.
        seen.clear()

        def stub_stage0_lib(_root, cmd, _timeout):
            seen.append(cmd)
            if "--exact" in cmd and "alpha::tests::k1" in cmd:
                return fail_run("alpha::tests::k1", ("lib", "src/lib.rs"))
            return ok_run()

        mc.run_suite = stub_stage0_lib
        run, stage = mc.run_staged(Path("."), layout, [], ["cargo", "test"], mutant("f", 2), killers, 60)
        check("remembered lib killer hit immediately", run.exit_code == 101 and stage == "lib:alpha::tests::k1", stage)
        check(
            "ran build --bins then exact unit test only",
            seen
            == [
                ["cargo", "build", "-p", "demo", "--bins"],
                ["cargo", "test", "-p", "demo", "--lib", "--", "alpha::tests::k1", "--exact"],
            ],
            seen,
        )

        # 3) Mutant killed by targeted integration test remembers it, and next mutant skips --lib!
        seen.clear()
        killers.clear()

        def stub_stage2(_root, cmd, _timeout):
            seen.append(cmd)
            if "--test" in cmd and "alpha_cli" in cmd:
                return fail_run("cli_checks_it", ("test", "tests/alpha_cli.rs"))
            return ok_run()

        mc.run_suite = stub_stage2
        run, _ = mc.run_staged(Path("."), layout, [], ["cargo", "test"], mutant("g", 10), killers, 60)
        check("killed by targeted integration test", run.exit_code == 101)
        check("integration killer remembered", killers[("src/alpha.rs", "g")] == ("test", "alpha_cli", "cli_checks_it"), killers)
        seen.clear()
        run, stage = mc.run_staged(Path("."), layout, [], ["cargo", "test"], mutant("g", 11), killers, 60)
        check("next mutant runs remembered integration test first without --lib or build --bins", seen == [["cargo", "test", "-p", "demo", "--test", "alpha_cli", "--", "cli_checks_it", "--exact"]], seen)

        # 3b) If the remembered exact integration test passes, Stage 1 `--lib` runs BEFORE
        # the whole remembered integration target (promoted to the front of Stage 2).
        seen.clear()
        killers_miss: dict[tuple[str, str], object] = {
            ("src/alpha.rs", ""): ("test", "unrelated_z", "z_holds_it")
        }

        def stub_exact_miss(_root, cmd, _timeout):
            seen.append(cmd)
            if "--test" in cmd and "unrelated_z" in cmd and "--exact" not in cmd:
                return fail_run("z_other", ("test", "tests/unrelated_z.rs"))
            return ok_run()

        mc.run_suite = stub_exact_miss
        run, stage = mc.run_staged(Path("."), layout, [], ["cargo", "test"], mutant("other_fn", 12), killers_miss, 60)
        check("promoted whole integration target still kills in Stage 2", run.exit_code == 101 and stage == "test:unrelated_z", (run.exit_code, stage))
        check(
            "exact test ran first, then module --lib, then promoted whole target at front of Stage 2",
            seen
            == [
                ["cargo", "test", "-p", "demo", "--test", "unrelated_z", "--", "z_holds_it", "--exact"],
                ["cargo", "test", "-p", "demo", "--lib", "--", "alpha::"],
                ["cargo", "test", "-p", "demo", "--test", "unrelated_z", "--test", "alpha_cli", "--test", "alpha_extra"],
            ],
            seen,
        )

        # 4) Mutant killed ONLY by unrelated_z is still caught (no silent subset hole).
        seen.clear()
        killers.clear()

        def stub_unrelated(_root, cmd, _timeout):
            seen.append(cmd)
            if "--test" in cmd and "unrelated_z" in cmd:
                return fail_run("z_holds_it", ("test", "tests/unrelated_z.rs"))
            return ok_run()

        mc.run_suite = stub_unrelated
        run, stage = mc.run_staged(Path("."), layout, [], ["cargo", "test"], mutant("h", 20), killers, 60)
        check("unrelated integration test still kills", run.exit_code == 101 and stage == "test:unrelated_z", (run.exit_code, stage))
        check(
            "unrelated test was reached after alpha::, targeted tests, and --skip alpha::",
            [c[4:] for c in seen]
            == [
                ["--bins"],
                ["--lib", "--", "alpha::"],
                ["--test", "alpha_cli", "--test", "alpha_extra"],
                ["--lib", "--", "--skip", "alpha::"],
                ["--test", "unrelated_z"],
            ],
            seen,
        )

        # 5) True survivor runs every stage including --doc, summing non-overlapping passes.
        seen.clear()
        killers.clear()
        mc.run_suite = lambda _root, cmd, _timeout: (seen.append(cmd), ok_run(0 if "build" in cmd else 2))[1]
        run, stage = mc.run_staged(Path("."), layout, [], ["cargo", "test"], mutant("s", 30), killers, 60)
        check("survivor exits 0 after full pass", run.exit_code == 0 and stage == "full", (run.exit_code, stage))
        check("all 5 test stages + build ran", len(seen) == 6 and seen[-1] == ["cargo", "test", "-p", "demo", "--doc"], seen)
        check("passed summed across the 5 test stages", run.passed == 10, run.passed)

        # 6) Probe stops on early panic without running unrelated targets.
        seen.clear()
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "src").mkdir()
            (root / "src" / "alpha.rs").write_text("if a {\n}\n")
            tree = mc.Tree(root)
            mc.run_suite = lambda _root, cmd, _timeout: (
                seen.append(cmd),
                fail_run("alpha::tests::k1", ("lib", "src/lib.rs"), probe_fired=True)
                if "--lib" in cmd and "alpha::" in cmd
                else ok_run(),
            )[1]
            answer, note = mc.probe_reachability(
                tree, mutant("s", 0), ["cargo", "test"], 60, False, layout=layout, feature_args=[], killers={}
            )
            tree.cleanup()
        check("probe answered yes early", answer == "yes" and note == "", (answer, note))
        check("probe did not run integration tests once panic fired", len(seen) == 2, seen)
    finally:
        mc.run_suite = real


# --------------------------------------------------------------------------- #
# Layer 2 — the verdict path, against a real crate
# --------------------------------------------------------------------------- #

CRATE_MANIFEST = """[package]
name = "gatefixture"
version = "0.0.0"
edition = "2021"

[workspace]
"""

# Three functions of identical shape.  The only difference is what the tests do
# with them, which is exactly the distinction the three tiers exist to draw.
CRATE_LIB = """pub fn pinned(v: &[u8]) -> usize {
    if v.is_empty() {
        return 99;
    }
    v.len()
}

pub fn executed_but_unchecked(v: &[u8]) -> usize {
    if v.is_empty() {
        return 99;
    }
    v.len()
}

pub fn never_called(v: &[u8]) -> usize {
    if v.is_empty() {
        return 99;
    }
    v.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pinned_is_asserted_on() {
        assert_eq!(pinned(b""), 99);
        assert_eq!(pinned(b"abc"), 3);
    }

    #[test]
    fn executed_but_unchecked_is_called_and_never_asserted_on() {
        let _ = executed_but_unchecked(b"");
        let _ = executed_but_unchecked(b"abc");
    }
}
"""


def build_fixture_crate(root: Path, lib: str = CRATE_LIB) -> None:
    (root / "src").mkdir(parents=True, exist_ok=True)
    (root / "Cargo.toml").write_text(CRATE_MANIFEST)
    (root / "src" / "lib.rs").write_text("")
    env = {
        **os.environ,
        "GIT_AUTHOR_NAME": "selftest",
        "GIT_AUTHOR_EMAIL": "selftest@example.invalid",
        "GIT_COMMITTER_NAME": "selftest",
        "GIT_COMMITTER_EMAIL": "selftest@example.invalid",
    }
    for args in (
        ["init", "-q"],
        ["add", "-A"],
        ["commit", "-qm", "empty"],
    ):
        subprocess.run(["git", *args], cwd=root, check=True, env=env, capture_output=True)
    # Uncommitted, so `git diff HEAD` presents every line as newly added — the
    # same shape a branch presents against its merge base.
    (root / "src" / "lib.rs").write_text(lib)


def commit(root: Path, message: str) -> None:
    env = {
        **os.environ,
        "GIT_AUTHOR_NAME": "selftest",
        "GIT_AUTHOR_EMAIL": "selftest@example.invalid",
        "GIT_COMMITTER_NAME": "selftest",
        "GIT_COMMITTER_EMAIL": "selftest@example.invalid",
    }
    for args in (["add", "-A"], ["commit", "-qm", message]):
        subprocess.run(["git", *args], cwd=root, check=True, env=env, capture_output=True)


def run_gate(
    root: Path, *extra: str, base: str = "HEAD", env: dict[str, str] | None = None
) -> tuple[int, str]:
    proc = subprocess.run(
        [sys.executable, str(GATE), "--base", base, *extra],
        cwd=root,
        capture_output=True,
        text=True,
        env={**os.environ, "PYTHONDONTWRITEBYTECODE": "1", **(env or {})},
    )
    return proc.returncode, proc.stdout + proc.stderr


TIER_HEADINGS = {
    "UNPINNED": "UNPINNED",
    "UNREACHED": "UNREACHED",
    "UNPROBED": "UNPROBED",
    "RULED EQUIVALENT": "EQUIVALENT",
    "SET ASIDE": "SET ASIDE",
    "NOT CHECKED": "NOT CHECKED",
}


def tier_of(output: str, function: str) -> str:
    """Which report section a function's survivor landed in."""
    current = "KILLED"
    found = "KILLED"
    for line in output.splitlines():
        for prefix, name in TIER_HEADINGS.items():
            if line.startswith(prefix + " "):
                current = name
        if f"fn {function} " in line or line.rstrip().endswith(f"fn {function}"):
            found = current
    return found


def tier_of_operator(output: str, function: str, operator: str) -> str:
    """Which section ONE operator's survivor landed in.

    `tier_of` answers for the whole function, and a function with two survivors in
    two different tiers gives it whichever the report printed last.  Every case
    that pins the probe needs the answer for one operator, because the point is
    that two operators on the same function can disagree.
    """
    needle = f"fn {function}  [{operator}]"
    current = "KILLED"
    found = "KILLED"
    for line in output.splitlines():
        for prefix, name in TIER_HEADINGS.items():
            if line.startswith(prefix + " "):
                current = name
        if needle in line:
            found = current
    return found


def tier_at(output: str, where: str, operator: str) -> str:
    """Which section the mutant at `path:line` from one operator landed in.

    A function with two arms can carry two ARM_DELETE mutants that land in
    different sections, so neither the function nor the operator names one.
    """
    current = "KILLED"
    found = "KILLED"
    for line in output.splitlines():
        for prefix, name in TIER_HEADINGS.items():
            if line.startswith(prefix + " "):
                current = name
        if line.strip().startswith(f"{where}  fn ") and f"[{operator}]" in line:
            found = current
    return found


@case("the fixture table is well formed and can distinguish both answers")
def _() -> None:
    import json

    spec = json.loads((HERE / "mutation-coverage-fixtures.json").read_text())
    fixtures = spec["fixtures"]
    check("fixtures present", len(fixtures) >= 7, len(fixtures))
    ids = [f["id"] for f in fixtures]
    check("ids unique", len(set(ids)) == len(ids), ids)
    verdicts = set()
    for f in fixtures:
        for field in ("id", "path", "function", "operator", "before", "after", "expect", "what"):
            check(f"{f.get('id')} has {field}", field in f, sorted(f))
        check(f"{f['id']} really changes something", f["before"] != f["after"], f["id"])
        check(f"{f['id']} names a ref in refs", set(f["expect"]) <= set(spec["refs"]), f["expect"])
        verdicts |= set(f["expect"].values())
    # A table where every recorded answer is the same cannot tell a harness that
    # always says SURVIVED from one that works.
    check("both answers are represented", {"SURVIVED", "KILLED"} <= verdicts, sorted(verdicts))


@case("the base is the branch point, not the tip of the branch being merged into")
def _() -> None:
    import subprocess as sp

    env = {
        **os.environ,
        "GIT_AUTHOR_NAME": "selftest",
        "GIT_AUTHOR_EMAIL": "selftest@example.invalid",
        "GIT_COMMITTER_NAME": "selftest",
        "GIT_COMMITTER_EMAIL": "selftest@example.invalid",
    }
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        (root / "src").mkdir()
        (root / "src" / "a.rs").write_text("fn a() -> u8 { 1 }\n")

        def g(*args: str) -> str:
            return sp.run(
                ["git", *args], cwd=root, env=env, capture_output=True, text=True, check=True
            ).stdout

        g("init", "-q", "-b", "trunk")
        g("add", "-A")
        g("commit", "-qm", "base")
        branch_point = g("rev-parse", "HEAD").strip()
        # trunk moves on, in a file this branch never touches
        (root / "src" / "b.rs").write_text("fn b() -> u8 {\n    if true { 2 } else { 3 }\n}\n")
        g("add", "-A")
        g("commit", "-qm", "someone else's work")
        g("checkout", "-q", "-b", "feature", branch_point)
        (root / "src" / "a.rs").write_text("fn a() -> u8 {\n    if false { 1 } else { 4 }\n}\n")
        g("add", "-A")
        g("commit", "-qm", "my work")

        resolved = mc.merge_base(root, "trunk")
        check("resolves to the branch point", resolved == branch_point, (resolved, branch_point))
        touched = mc.changed_lines(root, "trunk", None)
        check("my file is in scope", "src/a.rs" in touched, sorted(touched))
        check(
            "the other branch's file is NOT attributed to me",
            "src/b.rs" not in touched,
            sorted(touched),
        )


@case("END TO END: a survivor the tests execute fails the job and is named UNPINNED")
def _() -> None:
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        build_fixture_crate(root)
        code, out = run_gate(root, "--quiet")
        check("exit 1", code == 1, f"exit {code}\n{out[-3000:]}")
        check(
            "unchecked function reported UNPINNED",
            tier_of(out, "executed_but_unchecked") == "UNPINNED",
            out[-3000:],
        )
        check(
            "the asserted-on function is not reported",
            tier_of(out, "pinned") == "KILLED",
            out[-3000:],
        )
        check("the failure line says what it means", "no test would notice" in out, out[-800:])


# A token swap on a line in statement position, in three functions that differ
# only in what the tests do with them.  This is the crate that pins
# `op_token_swap` end to end AND pins `_statement_probe` keeping its `panic!`:
# every mutation here that is not a whole-body swap is tiered by that probe, and
# nothing else in this file evaluates one.
CRATE_TOKEN_SWAP = """pub fn compared_and_checked(a: usize, b: usize) -> usize {
    let same = a == b;
    same as usize
}

pub fn compared_but_unchecked(a: usize, b: usize) -> usize {
    let same = a == b;
    same as usize
}

pub fn compared_never_called(a: usize, b: usize) -> usize {
    let same = a == b;
    same as usize
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compared_and_checked_is_asserted_on() {
        assert_eq!(compared_and_checked(1, 1), 1);
        assert_eq!(compared_and_checked(1, 2), 0);
    }

    #[test]
    fn compared_but_unchecked_is_called_and_never_asserted_on() {
        let _ = compared_but_unchecked(1, 1);
        let _ = compared_but_unchecked(1, 2);
    }
}
"""

# A struct literal field: not statement position, no `=>` to wrap, and no call
# closing at the end of the line — so none of `probe_for`'s three shapes reaches
# it and the survivor's reachability genuinely cannot be measured.  A method
# chain used to be the example here and is no longer one: `_closure_body_probe`
# reaches it, which is the point of that function.  `total` is asserted on, which
# kills the whole-body swap; `same` is not, so the token swap survives.  So does
# FIELD_DEFAULT on `same`, which carries its own probe wrapping the value: that
# one is measured, and lands UNPINNED beside the unmeasured token swap.
CRATE_UNPROBEABLE = """pub struct Pair {
    pub same: bool,
    pub total: usize,
}

pub fn describe(a: usize, b: usize) -> Pair {
    Pair {
        same: a == b,
        total: 99 + a + b,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_total_is_asserted_on_but_the_comparison_is_not() {
        assert_eq!(describe(1, 2).total, 102);
    }
}
"""


# Two functions with one match between them, differing only in what the tests
# check.  In each, the first arm's deletion and widening compile; the second
# arm's do not — deleting it leaves `Some(_)` uncovered when `loud` is false, and
# widening it drops the `n` its body returns — and the last arm is left alone.
CRATE_MATCH_ARMS = """pub fn arm_pinned(v: Option<u8>, loud: bool) -> u8 {
    match v {
        Some(_) if loud => 200,
        Some(n) => n,
        None => 0,
    }
}

pub fn arm_unpinned(v: Option<u8>, loud: bool) -> u8 {
    match v {
        Some(_) if loud => 200,
        Some(n) => n,
        None => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arm_pinned_is_asserted_on() {
        assert_eq!(arm_pinned(Some(7), true), 200);
        assert_eq!(arm_pinned(Some(7), false), 7);
        assert_eq!(arm_pinned(None, true), 0);
    }

    #[test]
    fn arm_unpinned_is_called_and_never_asserted_on() {
        let _ = arm_unpinned(Some(7), true);
        let _ = arm_unpinned(Some(7), false);
        let _ = arm_unpinned(None, true);
    }
}
"""


@case("END TO END: a deleted or widened arm survives unpinned, dies pinned, and a refusal is set aside")
def _() -> None:
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        build_fixture_crate(root, CRATE_MATCH_ARMS)
        code, listing = run_gate(root, "--quiet", "--list-only")
        check("list-only exits 0", code == 0, listing[-2000:])
        for where in ("src/lib.rs:3", "src/lib.rs:11"):
            for operator in ("ARM_DELETE", "ARM_WIDEN"):
                check(
                    f"{operator} listed at {where}",
                    any(
                        ln.strip().startswith(where + " fn ") and f"[{operator}]" in ln
                        for ln in listing.splitlines()
                    ),
                    listing,
                )
        check("the widening keeps the guard", "+ _ if loud => 200," in listing, listing)
        check(
            "the last arm is not listed",
            not any(
                ln.strip().startswith(("src/lib.rs:5 ", "src/lib.rs:13 ")) and "[ARM_" in ln
                for ln in listing.splitlines()
            ),
            listing,
        )
        code, out = run_gate(root, "--quiet")
        check("exit 1", code == 1, f"exit {code}\n{out[-3000:]}")
        for operator in ("ARM_DELETE", "ARM_WIDEN"):
            check(
                f"{operator} on the asserted-on arm is killed",
                tier_at(out, "src/lib.rs:3", operator) == "KILLED",
                out[-4000:],
            )
            check(
                f"{operator} on the arm the tests take and do not check is UNPINNED",
                tier_at(out, "src/lib.rs:11", operator) == "UNPINNED",
                out[-4000:],
            )
            for where in ("src/lib.rs:4", "src/lib.rs:12"):
                check(
                    f"{operator} at {where}, which the compiler refuses, is set aside",
                    tier_at(out, where, operator) == "SET ASIDE",
                    out[-4000:],
                )
        check("and the report counts the four", "set aside       4 " in out, out[:1500])


# A guarded arm led by a string literal and one led by a char literal, each
# asserted on for every value the tests pass, and each widened to `_ if loud`
# with the suite still green: no test passes a loud value outside the pattern.
# Every other arm mutation here is killed, and none is refused.
CRATE_LITERAL_ARMS = """pub fn str_arm(k: &str, loud: bool) -> u8 {
    match k {
        "a" => 1,
        "b" if loud => 2,
        _ => 0,
    }
}

pub fn char_arm(c: char, loud: bool) -> u8 {
    match c {
        'a' => 1,
        'b' if loud => 3,
        _ => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_arm_is_asserted_on_and_no_quiet_value_reaches_a_guard() {
        assert_eq!(str_arm("a", true), 1);
        assert_eq!(str_arm("b", true), 2);
        assert_eq!(str_arm("b", false), 0);
        assert_eq!(str_arm("z", false), 0);
        assert_eq!(char_arm('a', true), 1);
        assert_eq!(char_arm('b', true), 3);
        assert_eq!(char_arm('b', false), 0);
        assert_eq!(char_arm('z', false), 0);
    }
}
"""


@case("END TO END: a guarded arm led by a string or char literal is widened and reported UNPINNED")
def _() -> None:
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        build_fixture_crate(root, CRATE_LITERAL_ARMS)
        code, listing = run_gate(root, "--quiet", "--list-only")
        check("list-only exits 0", code == 0, listing[-2000:])
        for where, rewrite in (("src/lib.rs:4", "_ if loud => 2,"), ("src/lib.rs:12", "_ if loud => 3,")):
            rows = listing.splitlines()
            at = [
                k
                for k, ln in enumerate(rows)
                if ln.strip().startswith(where + " fn ") and "[ARM_WIDEN]" in ln
            ]
            check(f"ARM_WIDEN listed at {where}", len(at) == 1, listing)
            check(
                f"the widening at {where} drops the literal and keeps the guard",
                at and rows[at[0] + 2].strip() == "+ " + rewrite,
                listing,
            )
        code, out = run_gate(root, "--quiet")
        check("exit 1", code == 1, f"exit {code}\n{out[-3000:]}")
        for where in ("src/lib.rs:4", "src/lib.rs:12"):
            check(
                f"the widening at {where} is UNPINNED",
                tier_at(out, where, "ARM_WIDEN") == "UNPINNED",
                out[-4000:],
            )
        check("nothing is set aside", "set aside       0 " in out, out[:1500])
        check("and the other eight are killed", "killed          8\n" in out, out[:1500])


@case("END TO END: a token swap is generated, run, and tiered by its own probe")
def _() -> None:
    # `op_token_swap` could be deleted outright with this file green, because no
    # case generated one.  Four of the gate's ten operators had no coverage at
    # all, and the one that mattered most was the probe those operators now take.
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        build_fixture_crate(root, CRATE_TOKEN_SWAP)
        code, listing = run_gate(root, "--quiet", "--list-only")
        check("list-only exits 0", code == 0, listing[-2000:])
        check(
            "one CMP_FLIP candidate per function",
            listing.count("[CMP_FLIP]") == 3,
            listing,
        )
        code, out = run_gate(root, "--quiet")
        check("exit 1", code == 1, f"exit {code}\n{out[-3000:]}")
        check(
            "the swap in the asserted-on function is killed",
            tier_of_operator(out, "compared_and_checked", "CMP_FLIP") == "KILLED",
            out[-3000:],
        )
        check(
            "the swap the tests execute and do not check is UNPINNED",
            tier_of_operator(out, "compared_but_unchecked", "CMP_FLIP") == "UNPINNED",
            out[-3000:],
        )
        check(
            "the swap in the uncalled function is UNREACHED",
            tier_of_operator(out, "compared_never_called", "CMP_FLIP") == "UNREACHED",
            out[-3000:],
        )


@case("END TO END: the report prints the probe's answer beside every survivor")
def _() -> None:
    # Without this a reader cannot tell a measured survivor from an unmeasured
    # one, and two operators landing on one line under opposite verdicts both
    # read as authoritative.
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        build_fixture_crate(root, CRATE_TOKEN_SWAP)
        code, out = run_gate(root, "--quiet")
        check("a survivor the tests reach says so", "reached by a test: yes" in out, out[-3000:])
        check("a survivor they do not reach says so", "reached by a test: no" in out, out[-3000:])
        survivors = [ln for ln in out.splitlines() if ln.strip().startswith("key:")]
        answers = [ln for ln in out.splitlines() if "reached by a test:" in ln]
        check(
            "one answer printed per survivor",
            len(answers) == len(survivors) == 4,
            (len(answers), len(survivors)),
        )


@case("END TO END: an unmeasured survivor is UNPROBED, never UNPINNED, and blocks")
def _() -> None:
    # Two refusals in one case, and they pull in opposite directions.  Round 1 put
    # unmeasured survivors in the blocking tier under a header asserting the tests
    # execute the line; that header is false and it stays fixed.  Round 2 made the
    # honest tier advisory, and a real defect shipped through it with the job
    # green — `.filter(|(kind, _, _)| *kind == "produces:")` in an asset graph's
    # collision gate, which the tests drive on every load.  "No probe compiles
    # here" is a fact about the line's syntax, not about the tests.
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        build_fixture_crate(root, CRATE_UNPROBEABLE)
        code, out = run_gate(root, "--quiet")
        check(
            "reported UNPROBED",
            tier_of_operator(out, "describe", "CMP_FLIP") == "UNPROBED",
            out[-3000:],
        )
        check(
            "and NOT under a header claiming the tests execute it",
            tier_of_operator(out, "describe", "CMP_FLIP") != "UNPINNED",
            out[-3000:],
        )
        check("the reason is printed", "not in statement position" in out, out[-2000:])
        check(
            "the field's own default is measured, and UNPINNED",
            tier_of_operator(out, "describe", "FIELD_DEFAULT") == "UNPINNED",
            out[-3000:],
        )
        check("an unmeasured survivor fails the job", code == 1, f"exit {code}\n{out[-3000:]}")
        check(
            "and the failure line counts it",
            "reachability was not measured" in out,
            out[-1000:],
        )
        # The way past it is the registry, the same door a measured equivalent uses.
        keys: dict[str, str] = {}
        operator = ""
        for ln in out.splitlines():
            if "fn describe  [" in ln:
                operator = ln.split("[")[1].split("]")[0]
            elif "key:" in ln:
                keys[operator] = ln.split("key:")[1].strip()
        check(
            "a key is printed to paste for each survivor",
            sorted(keys) == ["CMP_FLIP", "FIELD_DEFAULT"],
            keys,
        )
        (root / "scripts").mkdir(exist_ok=True)
        registry = root / "scripts" / "mutation-coverage-equivalents.txt"

        def rule(*operators: str) -> None:
            registry.write_text(
                "".join(
                    f"{keys[op]}\tsrc/lib.rs\tdescribe\t{op}\t2026-08-20\tfixture ruling\n"
                    for op in operators
                )
            )

        # The UNPINNED survivor ruled away, the UNPROBED one has to fail the
        # job on its own: with both in the run, exit 1 above proves nothing
        # about the unmeasured tier.
        rule("FIELD_DEFAULT")
        code, out = run_gate(root, "--quiet")
        check(
            "alone, an unmeasured survivor still fails the job",
            code == 1 and tier_of_operator(out, "describe", "CMP_FLIP") == "UNPROBED",
            f"exit {code}\n{out[-3000:]}",
        )
        rule("FIELD_DEFAULT", "CMP_FLIP")
        code, out = run_gate(root, "--quiet")
        check("a dated ruling clears it", code == 0, f"exit {code}\n{out[-3000:]}")
        check("and the ruling stays visible", "RULED EQUIVALENT" in out, out[-2000:])


@case("a diff that only DELETES lines says so instead of reading as a clean sweep")
def _() -> None:
    # `changed_lines` cannot represent a removed line, so a branch whose whole
    # change is deleting a guard produces no candidates.  Before this the run
    # printed "nothing to mutate" and exited 0, which is the same output as a
    # diff with nothing wrong in it.
    env = {
        **os.environ,
        "GIT_AUTHOR_NAME": "selftest",
        "GIT_AUTHOR_EMAIL": "selftest@example.invalid",
        "GIT_COMMITTER_NAME": "selftest",
        "GIT_COMMITTER_EMAIL": "selftest@example.invalid",
    }
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        (root / "src").mkdir()
        (root / "src" / "x.rs").write_text(
            "fn f(a: u8) -> u8 {\n    if a > 0 {\n        return 1;\n    }\n    0\n}\n"
        )
        for argv in (["init", "-q"], ["add", "-A"], ["commit", "-qm", "base"]):
            subprocess.run(["git", *argv], cwd=root, check=True, env=env, capture_output=True)
        # Take the guard away and change nothing else.
        (root / "src" / "x.rs").write_text("fn f(a: u8) -> u8 {\n    0\n}\n")

        check("the removal is what git sees", mc.deleted_line_count(root, "HEAD", None) == 3)
        check("and nothing was added to mutate", mc.changed_lines(root, "HEAD", None) == {})
        code, out = run_gate(root, "--quiet")
        check("still exits 0", code == 0, f"exit {code}\n{out[-1500:]}")
        check("but the report names the hole", "DELETED 3 line(s)" in out, out[-1500:])
        check("and says what covers it instead", "Code review" in out, out[-1500:])


@case("END TO END: a survivor no test executes is separated out, not listed beside it")
def _() -> None:
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        build_fixture_crate(root)
        code, out = run_gate(root, "--quiet")
        check(
            "uncalled function reported UNREACHED",
            tier_of(out, "never_called") == "UNREACHED",
            out[-3000:],
        )
        check(
            "and NOT in the tier that fails the job",
            tier_of(out, "never_called") != "UNPINNED",
            out[-3000:],
        )


@case("END TO END: UNREACHED alone exits 0, and --strict makes it exit 1")
def _() -> None:
    lib = CRATE_LIB.replace(
        "    fn executed_but_unchecked_is_called_and_never_asserted_on() {\n"
        "        let _ = executed_but_unchecked(b\"\");\n"
        "        let _ = executed_but_unchecked(b\"abc\");\n"
        "    }\n",
        "    fn executed_but_unchecked_is_called_and_never_asserted_on() {\n"
        "        assert_eq!(executed_but_unchecked(b\"\"), 99);\n"
        "        assert_eq!(executed_but_unchecked(b\"abc\"), 3);\n"
        "    }\n",
    )
    check("the fixture edit landed", "assert_eq!(executed_but_unchecked" in lib)
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        build_fixture_crate(root, lib)
        code, out = run_gate(root, "--quiet")
        check("unreached alone does not fail", code == 0, f"exit {code}\n{out[-3000:]}")
        check("but it is still reported", "UNREACHED" in out, out[-2000:])
        code, out = run_gate(root, "--quiet", "--strict")
        check("--strict fails on it", code == 1, f"exit {code}\n{out[-2000:]}")


@case("END TO END: a ruling moves a survivor out of the tier that fails the job")
def _() -> None:
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        build_fixture_crate(root)
        code, out = run_gate(root, "--quiet")
        check("fails before the ruling", code == 1, f"exit {code}")
        keys = [
            line.split("key:")[1].strip()
            for line in out.splitlines()
            if "key:" in line
        ]
        check("keys are printed for the reader to paste", keys, out[-2000:])
        # Rule every survivor the run reported, then re-run.
        (root / "scripts").mkdir(exist_ok=True)
        (root / "scripts" / "mutation-coverage-equivalents.txt").write_text(
            "".join(
                f"{k}\tsrc/lib.rs\tf\tGUARD\t2026-08-19\tfixture ruling\n" for k in keys
            )
        )
        code, out = run_gate(root, "--quiet")
        check("passes once ruled", code == 0, f"exit {code}\n{out[-3000:]}")
        check("and the ruling is still shown", "RULED EQUIVALENT" in out, out[-2000:])
        check("with its reason", "fixture ruling" in out, out[-2000:])


@case("END TO END: a baseline that ran no tests at all is a setup error, not a pass")
def _() -> None:
    # A runner with nothing to run prints the same green as one that ran
    # everything, and every mutation then "survives" for a reason that has
    # nothing to do with the code.  The exit code alone cannot tell the two
    # apart; the count can.
    lib = CRATE_LIB.split("#[cfg(test)]")[0]
    check("the fixture really has no tests", "#[test]" not in lib, lib[-200:])
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        build_fixture_crate(root, lib)
        code, out = run_gate(root, "--quiet")
        check("exit 3", code == 3, f"exit {code}\n{out[-2000:]}")
        check("says why", "executed zero tests" in out, out[-1500:])


@case("END TO END: the budget names what it did not reach instead of dropping it")
def _() -> None:
    # A cap that silently stops is worse than no cap: the report reads as a clean
    # sweep of the diff when most of the diff was never touched.
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        build_fixture_crate(root)
        code, out = run_gate(root, "--quiet", "--max-mutants", "1")
        check("NOT CHECKED section present", "NOT CHECKED" in out, out[-2500:])
        check("it says why", "budget" in out, out[-2500:])
        check("only one mutation ran", "mutations run     1 " in out, out[:900])
        uncapped = run_gate(root, "--quiet")[1]
        check(
            "and uncapped there is nothing left over",
            "NOT CHECKED" not in uncapped,
            uncapped[-2500:],
        )


@case("END TO END: a fix low in an already-changed function is the first candidate run")
def _() -> None:
    # The budget reaches a handful of candidates in CI.  A review-round fix in a
    # function the branch had already changed sat behind that function's earlier
    # candidates under plain round-robin, and went unrun on a green result.
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        build_fixture_crate(root)
        base = subprocess.run(
            ["git", "rev-parse", "HEAD"], cwd=root, capture_output=True, text=True, check=True
        ).stdout.strip()
        commit(root, "branch: three functions")
        lib = (root / "src" / "lib.rs").read_text()
        fixed = lib.replace(
            "pub fn pinned(v: &[u8]) -> usize {\n    if v.is_empty() {\n        return 99;\n    }\n",
            "pub fn pinned(v: &[u8]) -> usize {\n    if v.is_empty() {\n        return 99;\n    }\n"
            "    if v.len() > 1000 {\n        return 0;\n    }\n",
        )
        check("the fixture took the fix", fixed != lib)
        (root / "src" / "lib.rs").write_text(fixed)
        commit(root, "review round: a fix low in pinned")
        code, out = run_gate(root, "--list-only", base=base)
        check("lists", code == 0, f"exit {code}\n{out[-2000:]}")
        order = [l.split()[0] for l in out.splitlines() if l.startswith("  src/lib.rs:")]
        check("the fix's line comes first", order[:1] == ["src/lib.rs:5"], order)
        # An uncommitted edit is newer than any commit, and goes before it.
        (root / "src" / "lib.rs").write_text(
            fixed.replace(
                "pub fn never_called(v: &[u8]) -> usize {\n    if v.is_empty() {",
                "pub fn never_called(v: &[u8]) -> usize {\n    if v.len() == 0 {",
            )
        )
        code, out = run_gate(root, "--list-only", base=base)
        order = [l.split()[0] for l in out.splitlines() if l.startswith("  src/lib.rs:")]
        uncommitted = f"src/lib.rs:{fixed.splitlines().index('pub fn never_called(v: &[u8]) -> usize {') + 2}"
        check("the uncommitted line comes first", order[:1] == [uncommitted], order)
        after = [x for x in order if x != uncommitted]
        check("and the fix next", after[:1] == ["src/lib.rs:5"], order)


@case("END TO END: a green that left candidates unrun says it is partial")
def _() -> None:
    lib = """pub fn pinned(v: &[u8]) -> usize {
    if v.is_empty() {
        return 99;
    }
    v.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pinned_is_asserted_on() {
        assert_eq!(pinned(b""), 99);
        assert_eq!(pinned(b"abc"), 3);
    }
}
"""
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        build_fixture_crate(root, lib)
        code, out = run_gate(root, "--quiet", "--max-mutants", "1", env={"GITHUB_ACTIONS": "true"})
        check("still exits 0", code == 0, f"exit {code}\n{out[-2500:]}")
        check("the verdict says partial", "PASS (PARTIAL)" in out, out[-1500:])
        check("with the count", "were not run before the budget ran out" in out, out[-1500:])
        check("and warns in CI", "::warning title=mutation coverage is partial::" in out, out[-1500:])
        code, out = run_gate(root, "--quiet", env={"GITHUB_ACTIONS": "true"})
        check("uncapped it passes", code == 0, f"exit {code}\n{out[-2500:]}")
        check("without the partial label", "PASS (PARTIAL)" not in out and "::warning" not in out, out[-1500:])


@case("END TO END: staged execution kills via unit, rebuilt binary, batched integration, bin and doc tests")
def _() -> None:
    # A multi-module crate with a binary (carrying its own unit test), a
    # runnable doctest, and two unchanged, unrelated integration tests that run
    # together in a Stage 4 batch.  Proves staged execution:
    #   - kills unit-tested code inside its module's `--lib` stage,
    #   - rebuilds the binary before `--lib` so a unit test spawning the binary
    #     sees the mutation (never a stale baseline or prior-mutant executable),
    #   - identifies the exact killing integration target inside a multi-test
    #     batch (requiring Cargo's stderr banners to stay interleaved with stdout),
    #   - still runs bin unit tests and doctests before declaring SURVIVED,
    #   - still detects and probes an UNPINNED survivor.
    manifest = """[package]
name = "stagedfixture"
version = "0.0.0"
edition = "2021"

[workspace]
"""
    lib_rs = "pub mod alpha;\npub mod beta;\n"
    beta_rs = """pub fn other(x: usize) -> usize { x + 1 }

#[cfg(test)]
mod tests {
    #[test]
    fn beta_passes() {
        assert_eq!(super::other(1), 2);
    }
}
"""
    main_rs = """fn main() {
    println!("{},{}", stagedfixture::alpha::bin_pinned(0), stagedfixture::alpha::bin_pinned(5));
}

#[cfg(test)]
mod bin_tests {
    #[test]
    fn bin_unit_holds_bin_unit_pinned() {
        assert_eq!(stagedfixture::alpha::bin_unit_pinned(0), 55);
        assert_eq!(stagedfixture::alpha::bin_unit_pinned(3), 3);
    }
}
"""
    unrelated_y = """#[test]
fn y_passes_always() {
    assert_eq!(stagedfixture::beta::other(2), 3);
}
"""
    unrelated_z = """#[test]
fn z_holds_integration_pinned() {
    assert_eq!(stagedfixture::alpha::integration_pinned(0), 77);
    assert_eq!(stagedfixture::alpha::integration_pinned(3), 3);
}
"""
    alpha_base = """pub fn unit_pinned(n: usize) -> usize { n }
pub fn bin_pinned(n: usize) -> usize { n }
pub fn bin_unit_pinned(n: usize) -> usize { n }
pub fn integration_pinned(n: usize) -> usize { n }
pub fn doc_pinned(n: usize) -> usize { n }
pub fn unpinned_alpha(n: usize) -> usize { n }
"""
    alpha_changed = """pub fn unit_pinned(n: usize) -> usize {
    if n == 0 {
        return 11;
    }
    n
}

pub fn bin_pinned(n: usize) -> usize {
    if n == 0 {
        return 42;
    }
    n
}

pub fn bin_unit_pinned(n: usize) -> usize {
    if n == 0 {
        return 55;
    }
    n
}

pub fn integration_pinned(n: usize) -> usize {
    if n == 0 {
        return 77;
    }
    n
}

/// ```
/// assert_eq!(stagedfixture::alpha::doc_pinned(0), 88);
/// assert_eq!(stagedfixture::alpha::doc_pinned(2), 2);
/// ```
pub fn doc_pinned(n: usize) -> usize {
    if n == 0 {
        return 88;
    }
    n
}

pub fn unpinned_alpha(n: usize) -> usize {
    if n == 0 {
        return 99;
    }
    n
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unit_pinned_checked() {
        assert_eq!(unit_pinned(0), 11);
        assert_eq!(unit_pinned(4), 4);
    }

    #[test]
    fn bin_pinned_checked_by_spawning_binary() {
        let exe = std::env::current_exe().unwrap();
        let bin = exe.parent().unwrap().parent().unwrap().join(
            format!("stagedfixture{}", std::env::consts::EXE_SUFFIX)
        );
        let out = std::process::Command::new(bin).output().unwrap();
        assert!(out.status.success());
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "42,5");
    }

    #[test]
    fn unpinned_alpha_called_without_assert() {
        let _ = unpinned_alpha(0);
        let _ = unpinned_alpha(2);
    }
}
"""
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        (root / "src").mkdir()
        (root / "tests").mkdir()
        (root / "Cargo.toml").write_text(manifest)
        (root / "src" / "lib.rs").write_text(lib_rs)
        (root / "src" / "beta.rs").write_text(beta_rs)
        (root / "src" / "main.rs").write_text(main_rs)
        (root / "src" / "alpha.rs").write_text(alpha_base)
        (root / "tests" / "unrelated_y.rs").write_text(unrelated_y)
        (root / "tests" / "unrelated_z.rs").write_text(unrelated_z)
        env = {
            **os.environ,
            "GIT_AUTHOR_NAME": "selftest",
            "GIT_AUTHOR_EMAIL": "selftest@example.invalid",
            "GIT_COMMITTER_NAME": "selftest",
            "GIT_COMMITTER_EMAIL": "selftest@example.invalid",
        }
        for args in (["init", "-q"], ["add", "-A"], ["commit", "-qm", "base"]):
            subprocess.run(["git", *args], cwd=root, check=True, env=env, capture_output=True)
        (root / "src" / "alpha.rs").write_text(alpha_changed)

        code, out = run_gate(root, env={"CARGO_TERM_COLOR": "always"})
        check("exit 1 for the unpinned function", code == 1, f"exit {code}\n{out[-3000:]}")
        check("unit_pinned is KILLED", tier_of(out, "unit_pinned") == "KILLED", out[-3000:])
        check("bin_pinned is KILLED via fresh binary", tier_of(out, "bin_pinned") == "KILLED", out[-3000:])
        check("bin_unit_pinned is KILLED via --bins", tier_of(out, "bin_unit_pinned") == "KILLED", out[-3000:])
        check(
            "integration_pinned is KILLED by unrelated_z",
            tier_of(out, "integration_pinned") == "KILLED",
            out[-3000:],
        )
        check("doc_pinned is KILLED via --doc", tier_of(out, "doc_pinned") == "KILLED", out[-3000:])
        check(
            "unpinned_alpha is still UNPINNED",
            tier_of(out, "unpinned_alpha") == "UNPINNED",
            out[-3000:],
        )
        check("verbose log shows module-scoped lib stage", "lib:alpha::" in out, out[:2500])
        check("verbose log shows exact batched integration target", "test:unrelated_z" in out, out[:2500])
        check("verbose log shows bin unit-test stage", ", bins)" in out, out[:2500])
        check("verbose log shows doctest stage", ", doc)" in out, out[:2500])


@case("END TO END: a red baseline is a setup error, not a report")
def _() -> None:
    lib = CRATE_LIB + (
        "\n#[cfg(test)]\nmod broken {\n    #[test]\n"
        "    fn this_test_fails_on_purpose() {\n        assert_eq!(1, 2);\n    }\n"
        "    #[test]\n"
        "    fn second_test_also_fails() {\n        assert_eq!(3, 4);\n    }\n}\n"
    )
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        build_fixture_crate(root, lib)
        code, out = run_gate(root, "--quiet")
        check("exit 3", code == 3, f"exit {code}\n{out[-2000:]}")
        check("says why", "not green before any mutation" in out, out[-1500:])
        check("names first test", "failing: broken::this_test_fails_on_purpose" in out, out[-1500:])
        check("names second test", "failing: broken::second_test_also_fails" in out, out[-1500:])
        check("repeats first panic", "left: 1" in out and "right: 2" in out, out[-1500:])
        check("repeats second panic", "left: 3" in out and "right: 4" in out, out[-1500:])


@case("END TO END: a baseline stopped at its limit says so, and does not blame a test")
def _() -> None:
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        build_fixture_crate(root, CRATE_LIB)
        code, out = run_gate(root, "--quiet", "--baseline-timeout", "0.01")
        check("exit 3", code == 3, f"exit {code}\n{out[-2000:]}")
        check("names the limit", "stopped at its 0.01-second limit" in out, out[-1500:])
        check("does not call the suite red", "not green" not in out, out[-1500:])


@case("a mutant is given longer than the unmutated suite took")
def _() -> None:
    def baseline(seconds: float) -> object:
        return mc.SuiteRun(0, 7, 0, [], compile_error=False, timed_out=False, seconds=seconds)

    check("a quick suite keeps the floor", mc.mutant_timeout(900, baseline(60.0)) == 900)
    check("a slow one raises it", mc.mutant_timeout(900, baseline(1000.0)) == 1500.0)


@case("a fixture run gives its baseline and its mutants the gate's own limits")
def _() -> None:
    limits: list[float] = []
    stopped = False

    def suite(_root: Path, _command: list[str], timeout: float) -> object:
        limits.append(timeout)
        code = 124 if stopped else 0
        return mc.SuiteRun(code, 7, 0, [], compile_error=False, timed_out=stopped, seconds=1000.0)

    real = mc.run_suite
    mc.run_suite = suite
    try:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            build_fixture_crate(root, CRATE_LIB)
            lines = CRATE_LIB.splitlines(keepends=True)
            before = next(text for text in lines if lines.count(text) == 1 and text.strip())
            spec = root / "fixtures.json"
            fixture = {
                "id": "F1",
                "path": "src/lib.rs",
                "operator": "TEST",
                "function": "f",
                "before": before,
                "after": "// changed\n",
                "expect": {"here": "SURVIVED"},
            }
            spec.write_text(json.dumps({"fixtures": [fixture]}))
            out = io.StringIO()
            with contextlib.redirect_stdout(out):
                code = mc.run_fixtures(root, spec, "here", 900, 1300, False)
            check("the fixture ran and matched", code == 0, out.getvalue())
            check("each run had its own limit", limits == [1300, 1500.0], limits)

            limits.clear()
            stopped = True
            out = io.StringIO()
            with contextlib.redirect_stdout(out):
                code = mc.run_fixtures(root, spec, "here", 900, 1200, False)
            check("a stopped baseline exits 3", code == 3, code)
            check("and ran no mutant", limits == [1200], limits)
            check("names the limit", "stopped at its 1200-second limit" in out.getvalue(), out.getvalue())
            check("does not call the suite red", "not green" not in out.getvalue(), out.getvalue())
    finally:
        mc.run_suite = real


@case("nextest output parsing reads 0.9.152 headers, ignores embedded libtest counts, and attributes TIMEOUT kills")
def _() -> None:
    # Real cargo-nextest 0.9.152 layout: embedded libtest `failures:`,
    # `test result: FAILED.` and indented dashed dividers inside stdout must not
    # shadow, truncate or double-count nextest's own Summary and status lines.
    out = (
        "        FAIL [   0.012s] (1/3) arcform::cli alpha::first\n"
        "  stdout ───\n\n"
        "    running 1 test\n"
        "    ------------\n"
        "    test alpha::first ... FAILED\n\n"
        "    failures:\n"
        "        alpha::first\n\n"
        "    test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured\n\n"
        "  stderr ───\n\n"
        "    thread 'alpha::first' panicked at tests/cli.rs:10:5:\n"
        f"    {mc.PROBE_MESSAGE}\n\n"
        " FAIL + LEAK [   0.008s] (2/3) arcform beta::second\n"
        "  stderr ───\n\n"
        "    thread 'beta::second' panicked at src/lib.rs:9:1:\n"
        "    assertion `left == right` failed\n\n"
        " ABORT SIG 6 [   0.005s] (3/3) arcform gamma::third\n"
        "  stderr ───\n\n"
        "    aborted\n\n"
        "────────────\n"
        "     Summary [   0.045s] 10 tests run: 7 passed, 3 failed, 3 skipped\n"
        "        FAIL [   0.012s] (1/3) arcform::cli alpha::first\n"
        " FAIL + LEAK [   0.008s] (2/3) arcform beta::second\n"
        " ABORT SIG 6 [   0.005s] (3/3) arcform gamma::third\n"
        "error: test run failed\n"
    )
    run = mc.run_suite(
        Path.cwd(),
        [sys.executable, "-c", f"import sys; sys.stdout.write({out!r}); sys.exit(100)"],
        30,
    )
    check("exit code", run.exit_code == 100, run.exit_code)
    check("passed", run.passed == 7, run.passed)
    check("failed not double-counted", run.failed == 3, run.failed)
    check("skipped mapped to ignored", run.ignored == 3, run.ignored)
    check("all failing names collected", run.failing_tests == ["alpha::first", "beta::second", "gamma::third"], run.failing_tests)
    check("failing target", run.failing_target == ("test-name", "cli"), run.failing_target)
    check("probe detected", run.probe_fired, run.probe_fired)
    check("indented divider in stdout did not truncate stderr", mc.PROBE_MESSAGE in run.failure_output.get("alpha::first", ""), run.failure_output)
    check("FAIL + LEAK panic captured", "assertion `left == right` failed" in run.failure_output.get("beta::second", ""), run.failure_output)
    check("ABORT SIG output captured", "aborted" in run.failure_output.get("gamma::third", ""), run.failure_output)
    check("ordinary fail is killed by test", not run.timed_out and not run.test_timed_out and mc.kill_cause(run) == "test", (run.timed_out, run.test_timed_out, mc.kill_cause(run)))

    # A nextest slow-timeout kill (TIMEOUT with no ordinary FAIL) must report as
    # timeout for mutants without masquerading as an outer --baseline-timeout hit.
    timeout_out = (
        "     TIMEOUT [ 600.001s] (1/1) arcform hung::infinite_loop\n"
        "  stderr ───\n\n"
        "    hung waiting on socket\n\n"
        "────────────\n"
        "     Summary [ 600.002s] 1 test run: 0 passed, 1 timed out, 0 skipped\n"
        "     TIMEOUT [ 600.001s] (1/1) arcform hung::infinite_loop\n"
        "error: test run failed\n"
    )
    trun = mc.run_suite(
        Path.cwd(),
        [sys.executable, "-c", f"import sys; sys.stdout.write({timeout_out!r}); sys.exit(100)"],
        30,
    )
    check("timeout-only nextest run leaves outer timed_out false", not trun.timed_out, trun)
    check("timeout-only nextest run sets test_timed_out", trun.test_timed_out, trun)
    check("timeout-only kill_cause is timeout", mc.kill_cause(trun) == "timeout", mc.kill_cause(trun))
    check("timeout-only classify says timed out", mc.classify(trun) == ("KILLED", "the suite timed out"), mc.classify(trun))
    check("timeout-only baseline keeps failing test name and output",
          trun.failing_tests == ["hung::infinite_loop"] and "hung waiting on socket" in trun.failure_output.get("hung::infinite_loop", ""),
          (trun.failing_tests, trun.failure_output))

    # Feed a per-test TIMEOUT through main()'s baseline path: must report the named
    # hung test rather than blaming --baseline-timeout.
    real_run_baseline = mc.run_baseline
    try:
        mc.run_baseline = lambda *_a, **_kw: (trun, ["cargo", "nextest", "run", "--workspace"])
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            build_fixture_crate(root)
            buf = io.StringIO()
            old_cwd = Path.cwd()
            try:
                os.chdir(root)
                with contextlib.redirect_stdout(buf):
                    code = mc.main(["--base", "HEAD", "--quiet"])
            finally:
                os.chdir(old_cwd)
            reported = buf.getvalue()
            check("per-test timeout baseline exits 3", code == 3, (code, reported))
            check("per-test timeout baseline names the hung test", "failing: hung::infinite_loop" in reported, reported)
            check("per-test timeout baseline prints its output", "hung waiting on socket" in reported, reported)
            check("per-test timeout baseline does not blame --baseline-timeout", "stopped at its" not in reported, reported)
    finally:
        mc.run_baseline = real_run_baseline

    # Padded counters and x/y fail-fast summaries (as nextest prints in real
    # multi-hundred-test runs) must parse cleanly for both FAIL and TIMEOUT.
    padded_fail = (
        "        FAIL [   0.916s] ( 29/181) arcform::cli padded::case\n"
        "  stderr ───\n\n"
        "    padded panic\n\n"
        "────────────\n"
        "     Summary [  12.345s] 29/181 tests run: 28 passed, 1 failed, 3 skipped\n"
        "        FAIL [   0.916s] ( 29/181) arcform::cli padded::case\n"
        "error: test run failed\n"
    )
    prun = mc.run_suite(
        Path.cwd(),
        [sys.executable, "-c", f"import sys; sys.stdout.write({padded_fail!r}); sys.exit(100)"],
        30,
    )
    check("padded fail-fast passed count", prun.passed == 28, prun.passed)
    check("padded fail-fast failed count", prun.failed == 1, prun.failed)
    check("padded fail-fast skipped count", prun.ignored == 3, prun.ignored)
    check("padded fail-fast name", prun.failing_tests == ["padded::case"], prun.failing_tests)
    check("padded fail-fast target", prun.failing_target == ("test-name", "cli"), prun.failing_target)
    check("padded fail-fast stderr", "padded panic" in prun.failure_output.get("padded::case", ""), prun.failure_output)

    padded_timeout = (
        "     TIMEOUT [ 600.001s] (  1/181) arcform hung::padded_loop\n"
        "────────────\n"
        "     Summary [ 600.002s] 1/181 tests run: 0 passed, 1 timed out, 0 skipped\n"
        "     TIMEOUT [ 600.001s] (  1/181) arcform hung::padded_loop\n"
        "error: test run failed\n"
    )
    ptrun = mc.run_suite(
        Path.cwd(),
        [sys.executable, "-c", f"import sys; sys.stdout.write({padded_timeout!r}); sys.exit(100)"],
        30,
    )
    check("padded timeout sets test_timed_out", ptrun.test_timed_out and not ptrun.timed_out, ptrun)
    check("padded timeout kill_cause is timeout", mc.kill_cause(ptrun) == "timeout", mc.kill_cause(ptrun))
    check("padded timeout name preserved", ptrun.failing_tests == ["hung::padded_loop"], ptrun.failing_tests)
    check(
        "partitioned baseline labels skipped apart from ignored",
        "skipped (ignored or in another shard)" in mc.baseline_line(prun, partitioned=True),
        mc.baseline_line(prun, partitioned=True),
    )

    # A mixed run with an ordinary FAIL plus a TIMEOUT still counts as killed by a test.
    mixed_out = (
        "        FAIL [   0.010s] (1/2) arcform alpha::broken\n"
        "     TIMEOUT [ 600.001s] (2/2) arcform hung::infinite_loop\n"
        "────────────\n"
        "     Summary [ 600.002s] 2 tests run: 0 passed, 1 failed, 1 timed out, 0 skipped\n"
        "error: test run failed\n"
    )
    mrun = mc.run_suite(
        Path.cwd(),
        [sys.executable, "-c", f"import sys; sys.stdout.write({mixed_out!r}); sys.exit(100)"],
        30,
    )
    check("mixed fail+timeout stays killed by test", not mrun.timed_out and not mrun.test_timed_out and mc.kill_cause(mrun) == "test", (mrun.timed_out, mrun.test_timed_out, mc.kill_cause(mrun)))


@case("sharding splits candidates round-robin with no gaps or duplicates")
def _() -> None:
    check("parse valid shard", mc.parse_shard("2/3") == (2, 3))
    for bad in ("0/3", "4/3", "1/0", "abc", "1/2/3"):
        raised = False
        try:
            mc.parse_shard(bad)
        except ValueError:
            raised = True
        check(f"rejects {bad!r}", raised)
    items = [
        mc.Mutant("src/a.rs", i, i, "T", "a", "b", None, f"f{i}")
        for i in range(7)
    ]
    shards = [mc.select_shard(items, k, 3) for k in (1, 2, 3)]
    check("sizes balanced", [len(s) for s in shards] == [3, 2, 2], [len(s) for s in shards])
    flat = [m.start for s in shards for m in s]
    check("covers every candidate once", sorted(flat) == list(range(7)), flat)


@case("staged execution under nextest uses --fail-fast, remembers nextest targets, and keeps doctests on cargo test")
def _() -> None:
    pkg = mc.PackageLayout(
        name="demo",
        rel_root="",
        has_lib=True,
        has_enabled_bin=True,
        has_test_examples=False,
        integration_tests=[("alpha_cli", "tests/alpha_cli.rs")],
        lib_tests={"alpha::tests::k1"},
    )
    layout = mc.WorkspaceLayout(
        packages=[pkg],
        changed_tests={"alpha_cli"},
        has_doctests=True,
        has_bin_tests=False,
    )
    m = mc.Mutant("src/alpha.rs", 1, 1, "GUARD_FALSE", "if a {\n", "if false {\n", None, "f")
    real = mc.run_suite
    seen: list[list[str]] = []
    try:
        # 1) Nextest integration failure remembers target by test-name.
        def stub_kill(_root, cmd, _timeout):
            seen.append(cmd)
            if "nextest" in cmd and "--test" in cmd and "alpha_cli" in cmd:
                return mc.SuiteRun(100, 0, 1, ["cli_checks_it"], False, False, 0.1, failing_target=("test-name", "alpha_cli"))
            return mc.SuiteRun(0, 1, 0, [], False, False, 0.1)

        mc.run_suite = stub_kill
        killers: dict[tuple[str, str], object] = {}
        run, stage = mc.run_staged(Path("."), layout, [], ["cargo", "nextest", "run"], m, killers, 60, use_nextest=True)
        check("killed by nextest integration target", run.exit_code == 100 and stage == "test:alpha_cli", (run.exit_code, stage))
        check("remembered nextest target", killers[("src/alpha.rs", "f")] == ("test", "alpha_cli", "cli_checks_it"), killers)
        check("nextest commands carry --fail-fast and --no-tests pass",
              all("--fail-fast" in c and "--no-tests" in c for c in seen if "nextest" in c), seen)

        # 2) Survivor still runs doctests via cargo test --doc.
        seen.clear()
        killers.clear()
        mc.run_suite = lambda _root, cmd, _timeout: (seen.append(cmd), mc.SuiteRun(0, 1, 0, [], False, False, 0.1))[1]
        run, stage = mc.run_staged(Path("."), layout, [], ["cargo", "nextest", "run"], m, killers, 60, use_nextest=True)
        check("survivor exits 0", run.exit_code == 0 and stage == "full", (run.exit_code, stage))
        check("doctests ran via cargo test --doc", seen[-1] == ["cargo", "test", "-p", "demo", "--doc"], seen)
    finally:
        mc.run_suite = real


@case("run_baseline with nextest partitions baseline and merges doctests")
def _() -> None:
    real = mc.run_suite
    seen: list[list[str]] = []
    try:
        def stub(_root, cmd, _timeout):
            seen.append(cmd)
            if "--doc" in cmd:
                return mc.SuiteRun(0, 2, 0, [], False, False, 1.0, doctests=2)
            return mc.SuiteRun(0, 10, 0, [], False, False, 5.0, ignored=3)

        mc.run_suite = stub
        run, display = mc.run_baseline(Path("."), ["--features", "mcp"], 60, use_nextest=True, partition=(2, 3))
        check("merged passed", run.passed == 12, run.passed)
        check("merged ignored", run.ignored == 3, run.ignored)
        check("doctests preserved", run.doctests == 2, run.doctests)
        check("partition passed to nextest", "--partition" in seen[0] and "count:2/3" in seen[0], seen)
        check("doctests ran second", seen[1] == ["cargo", "test", "--workspace", "--features", "mcp", "--doc"], seen)
        check("display names partition", "count:2/3" in display, display)
    finally:
        mc.run_suite = real


@case("END TO END: sharding splits mutants cleanly and empty shards exit 0")
def _() -> None:
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        build_fixture_crate(root)
        code1, out1 = run_gate(root, "--list-only", "--shard", "1/2")
        code2, out2 = run_gate(root, "--list-only", "--shard", "2/2")
        code_all, out_all = run_gate(root, "--list-only")
        check("all list-only runs exit 0", code1 == 0 and code2 == 0 and code_all == 0, (code1, code2, code_all))
        keys1 = {line.split()[-1] for line in out1.splitlines() if line.startswith("  src/")}
        keys2 = {line.split()[-1] for line in out2.splitlines() if line.startswith("  src/")}
        keys_all = {line.split()[-1] for line in out_all.splitlines() if line.startswith("  src/")}
        check("shards are disjoint", not (keys1 & keys2), (keys1, keys2))
        check("shards cover all candidates", (keys1 | keys2) == keys_all and len(keys_all) >= 2, (keys1, keys2, keys_all))
        code_empty, out_empty = run_gate(root, "--shard", "99/99")
        check("empty shard exits 0 without running baseline", code_empty == 0 and "nothing to run" in out_empty, out_empty)
        code_bad, _ = run_gate(root, "--shard", "0/3")
        check("invalid shard exits 2", code_bad == 2, code_bad)


@case("END TO END: --runner cargo-test works explicitly alongside default runner")
def _() -> None:
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        build_fixture_crate(root)
        code, out = run_gate(root, "--quiet", "--runner", "cargo-test")
        check("cargo-test catches unpinned survivor", code == 1 and "UNPINNED" in out, out[-1500:])


# --------------------------------------------------------------------------- #

def main() -> int:
    if shutil.which("cargo") is None:
        print("SETUP: cargo is not on PATH; the end-to-end cases cannot run.")
        return 3
    if not GATE.exists():
        print(f"SETUP: {GATE} is missing.")
        return 3
    print(f"mutation-coverage self-test: {len(CASES)} cases")
    for name, fn in CASES:
        try:
            fn()
        except Exception as exc:  # noqa: BLE001 - a case failing is the point
            FAILURES.append(f"{name}: {exc}")
            print(f"  FAIL  {name}")
            print(f"        {exc}")
        else:
            print(f"  ok    {name}")
    print()
    if FAILURES:
        print(f"FAIL: {len(FAILURES)} of {len(CASES)} cases failed.")
        return 1
    print(f"PASS: all {len(CASES)} cases passed.")
    return 0


if __name__ == "__main__":
    sys.exit(main())
