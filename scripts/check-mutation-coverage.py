#!/usr/bin/env python3
"""Report code a pull request changed that no test would notice being broken.

The question this answers is not "how many lines did the tests execute" — a line
coverage number goes green on a test that calls a function and asserts nothing
about it.  It is: *if I break this line on purpose, does anything go red?*  A
line where the answer is no is a line the suite is not holding.

WHAT IT DOES.  Takes the lines this branch added or changed under `src/`, rewrites
each one in a way that changes what the program does, and runs the test suite
against each rewrite.  A rewrite the suite still passes is reported by the file,
the function, and the exact before/after text.

WHY THE MUTATIONS ARE THE SHAPE THEY ARE — this is the load-bearing design
choice and it was made from measurement, not from a catalogue.  The obvious
operator, and the one a general-purpose Rust mutation tool leads with, is
*replace a function's whole body with a trivial value*.  Against this repo's own
history that operator is close to useless: the holes this gate exists to catch
were all sub-function, inside functions that several tests already drove.
`hash_directory_contents` is the worked example.  Replacing its whole body with a
constant reddens two of its own unit tests, so a whole-body tool reports the
function covered — while the mutation that actually shipped (hash the directory's
filenames and not their contents) left the entire suite green and reintroduced a
silent-skip defect.  So the operators here work at the granularity the defects
did: a guard's condition, one call inside an expression, a `?` that stops
propagating, a map insert that stops keeping the first write.

The operators, and the failure each is modelled on:

  GUARD_FALSE / GUARD_TRUE   an `if` condition pinned to a literal — deletes a
                             guard, or makes it fire always.  Two shipped builds
                             had a directory-skip guard that could be deleted
                             with the whole suite green, and a third had a
                             recursive descent that could be switched off the
                             same way.
  CALL_DEFAULT               one call inside a larger expression replaced by
                             `Default::default()`.  This is the one that catches
                             "the value is computed and then not really used".
  TRY_DEFAULT                `expr?` becomes `expr.unwrap_or_default()`, so a
                             failure stops propagating and folds into a stable
                             value instead.  A missing artifact that hashes to a
                             constant compares equal to itself on the next run.
  ENTRY_OVERWRITE            `m.entry(k).or_insert(v)` becomes `m.insert(k, v)`,
                             so a later, worse-informed write wins over an
                             earlier, better-informed one.
  CMP_FLIP / ORD_RELAX /     token swaps: `==`/`!=`, `<`/`<=`, `&&`/`||`, and
  LOGIC_FLIP /               a flipped bool literal.  Built by op_token_swap,
  BOOL_LIT_FLIP              which is the whole set: there is no dropped-`!`
                             operator.
  FN_BODY_DEFAULT            the whole-body replacement, kept because a function
                             the suite never calls at all should still be named.
  ARM_DELETE                 one arm of a `match` deleted, so the values it took
                             fall to the arms below it.  A shipped build added an
                             arm for a new variant, and the suite passed with the
                             arm gone.
  ARM_WIDEN                  one arm's pattern widened to `_`, its guard kept.  A
                             shipped build's guard, written against `Some(_)`,
                             passed the suite widened, because no test's `None`
                             made the guard true.  A pattern that opens with a
                             string, char or raw-string literal is widened from
                             the literal on: `"b" if loud` becomes `_ if loud`.
                             Both work on an arm whose head — pattern, guard and
                             `=>` — the diff changed, and neither touches the last
                             arm of a match; the comment above `op_arm_delete`
                             says why.
  FIELD_DEFAULT              a struct literal's `name: value` becomes
                             `name: Default::default()`.  A shipped build added a
                             field to a literal, tests held it, and the gate found
                             no mutable code on the change.
  SERDE_ARG_DROP             one argument of a `#[serde(..)]` attribute removed,
                             or the attribute when it has one.  The same build
                             added `skip_serializing_if` to a field; removing it
                             reddened several tests, and no operator offered to.
                             The only operator run on an attribute line.

FOUR TIERS IN THE REPORT, and the split is the point.  A real codebase produces
surviving mutations that are *equivalent* — the code cannot be reached in
production, or the only thing that changes is a warning's wording.  Listing those
next to a genuine hole is how a report becomes wallpaper.  So a survivor is probed
a second time with a `panic!` at the same span, and the report prints, beside each
one, what that probe answered:

  UNPINNED    the panic fired, so the tests DO execute this line — and none of
              them noticed the behaviour change.  This is the tier to act on
              first, and the one whose evidence is complete.
  UNREACHED   the probe compiled, ran, and did not fire: no test executes this
              line at all.  Either a test is missing outright, or the code is
              genuinely unreachable and the survivor is equivalent.  Either way
              it is a different question from the tier above.
  UNPROBED    the probe could not answer.  It did not compile at that span, or
              the run timed out, or the suite reddened without the panic message
              appearing — so nothing measured whether a test executes this line.
              Reported under its own header, because printing it beside UNPINNED
              asserts a measurement nobody took — and it FAILS THE JOB, because
              "the probe could not be inserted here" says nothing about whether
              the code is reachable.  It is a fact about this file's syntax, not
              about the tests.  A single-line predicate inside a `.filter(..)`
              chain is idiomatic Rust and was landing here while the tests drove
              it on every load; treating that as advisory let a real defect
              through with the job green.  The way out is `probe_for` reaching
              the shape, a test that reddens, or a dated ruling.
  EQUIVALENT  ruled a non-defect by a human, in
              scripts/mutation-coverage-equivalents.txt, with a reason and a
              date.  Keyed on the mutation's content, not its line number, so
              editing the file above it does not silently unrule it.

Each entry in OPERATORS attaches a probe to every mutant it emits,
so UNPROBED means a probe was built and could not be run — never that none was
offered.  SERDE_ARG_DROP is the one exception, and its survivor's line says so:
an attribute takes only paths, so there is nowhere in it a `panic!` can go.  The probe splits the "unreachable in production" half of the
equivalent-mutant problem automatically and cannot split the "observable only in
a warning" half; that one needs a ruling, which is what the registry is for.

BLOCKING, DELIBERATELY.  Exit 1 on an UNPINNED survivor fails the job.  This is a
change in kind from a report-only check and it is the whole reason the check is
worth having: the failure it exists to stop is a mechanism arriving with no test
that catches its removal, and a finding nobody has to act on is a finding that
gets read past.  The escape hatch is not a flag but a ruling — one line in the
equivalents registry, naming the reason and the date, which stays in the tree and
can be argued with.  UNPINNED and UNPROBED both fail the job; UNREACHED does
not, and --strict adds it.  The asymmetry is deliberate and it is about evidence,
not severity: UNREACHED is a measurement — the probe compiled, ran, and the line
never executed — so the survivor has a reason to exist that was established.
UNPROBED has no measurement behind it at all.  A survivor with no evidence either
way is not safer than one with evidence against it, and the registry is where a
survivor goes when a person has decided it cannot change behaviour.

SET ASIDE is not a tier of survivors.  A mutation from ARM_DELETE, ARM_WIDEN or
FIELD_DEFAULT that the compiler refuses has tested nothing: deleting an arm can
leave a match that is not exhaustive, widening a pattern can drop a binding the
arm uses, and a field's type may have no `Default`.
It is counted on a line of its own and listed, and it neither counts as killed
nor fails the job.  The other operators still count a compiler refusal as a kill,
but the report counts kills by a test, by the compiler and by a timeout apart, so
a reader can tell a green earned by the tests from one earned by the type checker.
Those three reasons are the refusals meant here.  An arm is found from its first
token, a leading string, char or raw-string literal included, so a literal-led
arm's widening is not refused over text the gate itself built.

WHAT THE GREEN WAS EARNED UNDER.  The suite covers different code on different
machines.  The report prints whether `uv` is on PATH and which DuckDB library the
build links, and the baseline's ignored count beside passed and failed.  A test
that needs a tool some machines lack, such as `uv`, is #[ignore]d, and the gate
never passes --include-ignored, so such a test is counted as ignored on every
machine, with or without the tool, and never as a pass.

EACH RUN GETS ITS OWN HOME.  The baseline, every mutant and every probe run with
HOME at a new scratch folder holding links to the real home's DuckDB
extensions, removed when the run ends however it ends, and CARGO_HOME and
RUSTUP_HOME kept on the real toolchain.  A mutant that drops arc's
data-folder variable would otherwise leave keyed databases in the developer's own
~/.arcform.

STAGED AND INCREMENTAL PER MUTANT.  Running `cargo test --workspace` once per
mutant recompiles and relinks every integration test binary and runs the whole
suite even when a single unit test in the mutated module kills the mutant.  Each
mutant instead runs with `CARGO_INCREMENTAL=1` (unless the caller overrides it)
and in stages from cheapest to widest:
  1. the test that killed an earlier mutant in the same function or file,
  2. the mutated module's own `--lib` unit tests,
  3. integration tests changed on this branch or matching the mutated file (a
     whole target, or the matching modules of a target that groups many files),
  4. the remaining `--lib` unit tests (`--skip`ping what stage 2 already ran),
  5. the remaining integration tests in batches, plus doc tests and any other
     workspace packages.
A compile error, test failure or timeout stops immediately; a mutant is declared
SURVIVED only after every stage has passed, so coverage is identical to the full
workspace suite.  When a package ships a binary, `cargo build --bins` refreshes
it before `--lib` runs so unit tests that spawn the binary never read a stale
executable.  Reachability probes use the same stages and stop as soon as the
panic fires.

Exit codes: 0 clean · 1 at least one UNPINNED or UNPROBED survivor, or under
--strict an UNREACHED one · 2 usage · 3 the harness could not run (no baseline,
dirty tree, cargo missing).
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import posixpath
import re
import shutil
import signal
import stat
import subprocess
import sys
import tarfile
import tempfile
import time
from dataclasses import dataclass, field
from pathlib import Path, PurePosixPath

# --------------------------------------------------------------------------- #
# Constants
# --------------------------------------------------------------------------- #

PROBE_MESSAGE = "mutation-coverage reachability probe"
DEFAULT_BUDGET_SECONDS = 600
DEFAULT_MAX_MUTANTS = 60
# The least a mutant's run is given; see `mutant_timeout`.
DEFAULT_TIMEOUT_SECONDS = 900
# The baseline builds the workspace as well as running every test in it, so it has a
# limit of its own.
DEFAULT_BASELINE_TIMEOUT_SECONDS = 1500
# A mutant's limit, as a multiple of the time the baseline took.
MUTANT_TIMEOUT_FACTOR = 1.5

# Calls that are already trivial: replacing them with `Default::default()` is
# either a no-op or a compile error, so they cost a build and tell you nothing.
TRIVIAL_CALLEES = {
    "default",
    "Default::default",
    "String::new",
    "Vec::new",
    "new",
    "clone",
    "to_string",
    "to_owned",
    "into",
    "as_str",
    "as_ref",
    "unwrap_or_default",
}


# --------------------------------------------------------------------------- #
# Source scanning helpers
# --------------------------------------------------------------------------- #


# The state `code_mask` carries when an ordinary string literal is still open at a
# line's end.  No raw string's closing delimiter can be a lone backslash.
OPEN_STRING = "\\"


def _string_end(line: str, i: int) -> int | None:
    """The column after the `"` closing an ordinary string whose content starts at
    column `i`, honouring backslash escapes; None when the line ends first."""
    n = len(line)
    while i < n:
        if line[i] == "\\":
            i += 2
            continue
        if line[i] == '"':
            return i + 1
        i += 1
    return None


def code_mask(
    line: str, in_block_comment: bool = False, raw_close: str | None = None
) -> tuple[list[bool], bool, str | None]:
    """Positions in `line` that are real code, plus the state open at its end.

    False for anything inside a string literal, a char literal, a `//` comment or
    a `/* */` comment.  Every operator below consults this before matching, so a
    `==` inside a doc comment or an `if` inside a string is never mutated.

    RAW STRINGS ARE STATE, not a line-local special case, and the earlier version
    treated them as one.  It recognised `r"` only, by looking at the character
    BEFORE a quote, so `r#"…"#` fell through to the ordinary-string branch and was
    parsed as a string ending at the next `"` inside it — leaving the rest of the
    literal, braces included, marked as code.  A JSON fixture spanning several
    lines then fed unbalanced `{` into the brace matching that decides where a
    `#[cfg(test)]` module ends, `test_region` closed the module a thousand lines
    early, and every test below that point was offered as a mutation candidate.
    Measured on `src/operator.rs`: the module was detected as ending at line 5932
    of 8016.  `raw_close` is the closing delimiter still being looked for, carried
    across lines by `masks_for`.

    An ordinary string is state too, for the same reason: an error message written
    as `"… \\` and continued on the next line left that line read as code, and a
    `(` in its prose broke the bracket walk that decides which braces a line sits
    inside.  `OPEN_STRING` in `raw_close` marks one still open at the line's end.
    """
    mask = [False] * len(line)
    i = 0
    n = len(line)
    if raw_close == OPEN_STRING:
        i = _string_end(line, 0)
        if i is None:
            return mask, in_block_comment, OPEN_STRING
        raw_close = None
    while i < n:
        if raw_close is not None:
            end = line.find(raw_close, i)
            if end == -1:
                return mask, in_block_comment, raw_close
            i = end + len(raw_close)
            raw_close = None
            continue
        if in_block_comment:
            if line.startswith("*/", i):
                in_block_comment = False
                i += 2
            else:
                i += 1
            continue
        c = line[i]
        if line.startswith("//", i):
            break
        if line.startswith("/*", i):
            in_block_comment = True
            i += 2
            continue
        if c == "r":
            # `r"`, `r#"`, `r##"` … — the close is a quote followed by the same
            # number of hashes.  Anything else starting with `r` is an ordinary
            # identifier and falls through to be marked as code.
            j = i + 1
            while j < n and line[j] == "#":
                j += 1
            if j < n and line[j] == '"':
                close = '"' + "#" * (j - i - 1)
                end = line.find(close, j + 1)
                if end == -1:
                    return mask, in_block_comment, close
                i = end + len(close)
                continue
        if c == '"':
            i = _string_end(line, i + 1)
            if i is None:
                return mask, in_block_comment, OPEN_STRING
            continue
        if c == "'":
            # A lifetime (`'a`) is code; a char literal is not.  Both start the
            # same way: a char literal is one character and a quote, or an
            # escape (`'\''`, `'\n'`, `'\u{1F600}'`) and a quote.  The escape
            # matters: read as "the next quote within four", `'\''` ended at its
            # escaped quote and left a stray one that opened a string.
            if line[i + 1 : i + 2] == "\\":
                close = line.find("'", i + 3)
                if close != -1 and close - i <= 11:
                    i = close + 1
                    continue
            elif line[i + 2 : i + 3] == "'":
                i += 3
                continue
            mask[i] = True
            i += 1
            continue
        mask[i] = True
        i += 1
    return mask, in_block_comment, raw_close


def masks_for(lines: list[str]) -> list[list[bool]]:
    out = []
    open_block = False
    open_raw: str | None = None
    for line in lines:
        mask, open_block, open_raw = code_mask(line, open_block, open_raw)
        out.append(mask)
    return out


CFG_ATTR = re.compile(r"^\s*#\[cfg\((?P<pred>.*)\)\]\s*$")
CFG_FEATURE = re.compile(r'feature\s*=\s*"(?P<name>[A-Za-z0-9_.\-]+)"')


def cfg_conditions(predicate: str) -> set[str]:
    """What a `#[cfg(...)]` predicate requires: `test`, and `feature:<name>`.

    `not(...)` anywhere in the predicate returns nothing at all.  Under a negation
    the sense inverts — enabling the named feature REMOVES the code — and a
    requirement read the wrong way round is worse than no requirement.
    """
    if "not(" in predicate:
        return set()
    found = {f"feature:{m.group('name')}" for m in CFG_FEATURE.finditer(predicate)}
    if re.search(r"\btest\b", predicate):
        found.add("test")
    return found


def cfg_regions(lines: list[str], masks: list[list[bool]]) -> dict[int, set[str]]:
    """0-based line index -> the cfg conditions of every item it sits inside.

    Two things depend on this and both were wrong when it only matched the exact
    string `#[cfg(test)]`.

    Mutating a test is pointless — the mutant either fails or does not, and
    either way it says nothing about whether production code is held.  But test
    code is not always spelled `#[cfg(test)]`: `operator.rs` has a whole test
    module behind `#[cfg(all(test, feature = "mcp"))]`, and an exact-string match
    offered every line of it as a candidate.

    And code behind a feature the test command does not enable is not compiled at
    all, so mutating it changes nothing, the suite stays green, and the report
    says the tests do not reach it.  That is true and useless: the tests may cover
    it perfectly well with the feature on.  Knowing which feature guards a changed
    line is what lets the run turn it on.

    `#[cfg(test)]` guards a `mod` in most files here and a bare `fn` in at least
    one (`runner.rs`'s parameterless `run`), and several files have more than one,
    not all at the end, so this brace-matches each item rather than assuming the
    rest of the file is tests.
    """
    marked: dict[int, set[str]] = {}
    for i, line in enumerate(lines):
        m = CFG_ATTR.match(line)
        if not m:
            continue
        conditions = cfg_conditions(m.group("pred"))
        if not conditions:
            continue
        # Walk forward to the item's opening brace, skipping further attributes
        # and doc comments.
        depth = 0
        started = False
        j = i
        while j < len(lines):
            for pos, ch in enumerate(lines[j]):
                if not masks[j][pos]:
                    continue
                if ch == "{":
                    depth += 1
                    started = True
                elif ch == "}":
                    depth -= 1
            marked.setdefault(j, set()).update(conditions)
            if started and depth <= 0:
                break
            if not started and lines[j].rstrip().endswith(";"):
                break  # an item with no body
            j += 1
    return marked


def test_region(lines: list[str], masks: list[list[bool]]) -> set[int]:
    """0-based line indices belonging to a test item, however its cfg is spelled."""
    return {i for i, conditions in cfg_regions(lines, masks).items() if "test" in conditions}


def is_test_file(root: Path, path: str) -> bool:
    """Whether a file under `src/` is compiled for tests alone.

    A test module kept in a file of its own says nothing about it there: the
    `#[cfg(test)]` sits on the `mod name;` that declares the file, in its parent, or
    on a declaration further up.  Without following those, every line of a moved test
    module reads as production code.  An `any(...)` does not count, since that module
    is compiled for another reason too.
    """
    file = Path(path)
    module = file.parent if file.name == "mod.rs" else file.with_suffix("")
    while len(module.parts) > 1:
        parent = module.parent
        if len(parent.parts) == 1:
            candidates = [parent / "lib.rs", parent / "main.rs"]
        else:
            candidates = [parent.with_suffix(".rs"), parent / "mod.rs"]
        declaration = re.compile(rf"^\s*(?:pub(?:\([^)]*\))?\s+)?mod\s+{re.escape(module.name)}\s*;")
        for candidate in candidates:
            if not (root / candidate).exists():
                continue
            lines = (root / candidate).read_text().splitlines()
            for i, line in enumerate(lines):
                if not declaration.match(line):
                    continue
                above = i - 1
                while above >= 0 and lines[above].lstrip().startswith(("#[", "//")):
                    m = CFG_ATTR.match(lines[above])
                    if m and "any(" not in m.group("pred") and "test" in cfg_conditions(m.group("pred")):
                        return True
                    above -= 1
        module = parent
    return False


def enclosing_function(lines: list[str], index: int) -> str:
    """The name of the `fn` a line sits inside, for the report's benefit."""
    pattern = re.compile(r"\bfn\s+([A-Za-z_][A-Za-z0-9_]*)")
    for i in range(index, -1, -1):
        stripped = lines[i].lstrip()
        if stripped.startswith("//"):
            continue
        m = pattern.search(lines[i])
        if m:
            return m.group(1)
    return "<file scope>"


def match_paren(lines: list[str], masks: list[list[bool]], li: int, ci: int) -> tuple[int, int] | None:
    """Given the position of an opening `(`, return the position of its match."""
    depth = 0
    i, j = li, ci
    while i < len(lines):
        start = j if i == li else 0
        for pos in range(start, len(lines[i])):
            if not masks[i][pos]:
                continue
            ch = lines[i][pos]
            if ch == "(":
                depth += 1
            elif ch == ")":
                depth -= 1
                if depth == 0:
                    return (i, pos)
        i += 1
        j = 0
    return None


# --------------------------------------------------------------------------- #
# Mutants
# --------------------------------------------------------------------------- #


@dataclass
class Mutant:
    path: str
    start: int  # 0-based, inclusive
    end: int  # 0-based, inclusive
    operator: str
    before: str  # exact original text of the span, newline-terminated
    after: str  # replacement text, newline-terminated
    probe: str | None  # replacement that panics, or None if none can be built
    function: str
    verdict: str = ""
    detail: str = ""
    reached: str = ""  # "yes" | "no" | "not probed" | "" (not a survivor)
    probe_note: str = ""  # why the probe could not answer, when it could not
    killed_by: str = ""  # "test" | "compiler" | "timeout" | "" (not killed)
    key: str = field(default="", init=False)

    def __post_init__(self) -> None:
        self.key = mutation_key(self.path, self.function, self.operator, self.before, self.after)

    def one_line_before(self) -> str:
        return " ".join(self.before.split())

    def one_line_after(self) -> str:
        return " ".join(self.after.split()) or "(deleted)"


def mutation_key(path: str, function: str, operator: str, before: str, after: str) -> str:
    """A line-number-independent identity for one mutation.

    Keyed on the text rather than the position so that editing the file above a
    ruled-equivalent mutation does not silently unrule it — and so that changing
    the mutated code itself DOES, which is the direction you want.
    """
    payload = "\0".join(
        [path, function, operator, " ".join(before.split()), " ".join(after.split())]
    )
    return hashlib.sha256(payload.encode("utf-8")).hexdigest()[:16]


# --------------------------------------------------------------------------- #
# Operators
# --------------------------------------------------------------------------- #


def _block_open_span(lines: list[str], masks: list[list[bool]], i: int) -> int | None:
    """The last line of a condition whose block opens with `{`, starting at line i.

    An `if` condition here is often three lines of method chain with the brace on
    its own line, which is why this is a span rather than a single line.
    """
    for j in range(i, min(i + 8, len(lines))):
        text = lines[j].rstrip()
        # Only accept a `{` that is real code and is the last thing on the line.
        if not text.endswith("{"):
            continue
        pos = len(text) - 1
        if pos < len(masks[j]) and masks[j][pos]:
            return j
    return None


def op_guard(lines, masks, i, path, fn) -> list[Mutant]:
    stripped = lines[i].lstrip()
    indent = lines[i][: len(lines[i]) - len(stripped)]
    for prefix in ("} else if ", "if "):
        if stripped.startswith(prefix):
            break
    else:
        return []
    condition_head = stripped[len(prefix) :]
    # `if let` / `while let` bind a pattern; a bool literal cannot replace them.
    if condition_head.startswith("let "):
        return []
    end = _block_open_span(lines, masks, i)
    if end is None:
        return []
    before = "".join(lines[i : end + 1])
    if condition_head.strip() in ("true {", "false {"):
        return []
    out = []
    for literal in ("false", "true"):
        out.append(
            Mutant(
                path=path,
                start=i,
                end=end,
                operator=f"GUARD_{literal.upper()}",
                before=before,
                after=f"{indent}{prefix}{literal} {{\n",
                probe=f'{indent}{prefix}panic!("{PROBE_MESSAGE}") {{\n',
                function=fn,
            )
        )
    return out


def _statement_probe(lines: list[str], i: int) -> str:
    """A `panic!` immediately before line `i`, keeping the line itself intact.

    Deliberately not "replace the expression with `panic!`" — that needs the
    expression's left edge, which for a method chain cannot be found by looking
    at text.  Prepending a statement needs nothing but the indent.
    """
    indent = lines[i][: len(lines[i]) - len(lines[i].lstrip())]
    return f'{indent}panic!("{PROBE_MESSAGE}");\n{lines[i]}'


def _code_columns(line: str, mask: list[bool]) -> list[int]:
    """Columns of `line` that are real code and not whitespace."""
    return [p for p in range(min(len(line), len(mask))) if mask[p] and not line[p].isspace()]


def _balanced(line: str, mask: list[bool], start: int, stop: int) -> bool:
    """Do the brackets in `line[start:stop]` open and close within that slice?"""
    depth = 0
    for pos in range(start, stop):
        if pos >= len(mask) or not mask[pos]:
            continue
        if line[pos] in "([{":
            depth += 1
        elif line[pos] in ")]}":
            depth -= 1
            if depth < 0:
                return False
    return depth == 0


def _match_arm_probe(lines: list[str], masks: list[list[bool]], i: int) -> str | None:
    """`PAT => EXPR,` becomes `PAT => { panic!(..); EXPR },`.

    A match arm is not statement position, so `_statement_probe` cannot compile
    there — and match arms are where a `BOOL_LIT_FLIP` on an option table lands.
    Wrapping the arm's body answers exactly the question the probe asks: the panic
    fires if and only if this arm is the one taken.

    Refused unless the `=>` is at bracket depth 0 on the line, the body's own
    brackets balance within the line, and the last code character is a comma — a
    body that opens a block and closes it on a later line is not on this line to
    wrap, and half of one would be rewritten into nonsense.
    """
    line, mask = lines[i], masks[i]
    depth = 0
    arrow = None
    for pos in range(len(line) - 1):
        if pos >= len(mask) or not mask[pos]:
            continue
        ch = line[pos]
        if ch in "([{":
            depth += 1
        elif ch in ")]}":
            depth -= 1
        elif ch == "=" and depth == 0 and line[pos + 1] == ">" and mask[pos + 1]:
            arrow = pos
            break
    if arrow is None:
        return None
    columns = _code_columns(line, mask)
    if not columns or line[columns[-1]] != ",":
        return None
    last = columns[-1]
    body = line[arrow + 2 : last]
    if not body.strip() or not _balanced(line, mask, arrow + 2, last):
        return None
    head, tail = line[:arrow], line[last:]
    return f'{head}=> {{ panic!("{PROBE_MESSAGE}");{body} }}{tail}'


def _closure_body_probe(lines: list[str], masks: list[list[bool]], i: int) -> str | None:
    """`.method(|args| EXPR)` becomes `.method(|args| {{ panic!(..); EXPR }})`.

    The shape `_statement_probe` cannot reach and the one that matters most: a
    single-line predicate in the middle of a `.filter(..)` / `.map(..)` chain is
    idiomatic Rust, and a survivor there was being reported as unmeasured when the
    tests drive it on every load.

    Only when the closure's enclosing call closes at the end of the line, so the
    mutated token cannot be sitting OUTSIDE the closure in a further link of the
    chain.  `.map(|x| x != 0.0).unwrap_or(true)` is the case that rules out: the
    mutation is on `true`, the closure may never run, and a probe answering "was
    the closure called" would answer a different question from the one asked.

    What enforces that is the balance check on the closure's body, and it is the
    only thing that does — an explicit "nothing but `,;?` after the close paren"
    test was written here and deleted, because `close` is chosen as the last code
    character after stripping exactly those, so the test could not fail.  On the
    `.map(..).unwrap_or(..)` line, `close` is `unwrap_or`'s paren while the pipes
    belong to `map`, so the body would have to run past `map`'s own `)` and the
    brackets do not balance.
    """
    line, mask = lines[i], masks[i]
    columns = _code_columns(line, mask)
    if not columns:
        return None
    end = len(columns) - 1
    while end > 0 and line[columns[end]] in ",;?":
        end -= 1
    close = columns[end]
    if line[close] != ")":
        return None
    # The closure's parameter list: `|` … `|`, where the pipes sit at one depth
    # and everything between them looks like a pattern rather than an expression.
    depth = 0
    open_pipe = None
    for pos in range(close):
        if pos >= len(mask) or not mask[pos]:
            continue
        ch = line[pos]
        if ch in "([{":
            depth += 1
        elif ch in ")]}":
            depth -= 1
        elif ch == "|" and open_pipe is None:
            before = line[:pos].rstrip()
            if before.endswith(("(", ",", "move")) or not before:
                open_pipe = (pos, depth)
    if open_pipe is None:
        return None
    start, pipe_depth = open_pipe
    depth = pipe_depth
    shut_pipe = None
    for pos in range(start + 1, close):
        if pos >= len(mask) or not mask[pos]:
            continue
        ch = line[pos]
        if ch in "([{":
            depth += 1
        elif ch in ")]}":
            depth -= 1
        elif ch == "|" and depth == pipe_depth:
            shut_pipe = pos
            break
    if shut_pipe is None:
        return None
    params = line[start + 1 : shut_pipe]
    if not re.fullmatch(r"[A-Za-z0-9_,&()\[\]:<>\s.*]*", params):
        return None
    body = line[shut_pipe + 1 : close]
    if not body.strip() or body.lstrip().startswith("{"):
        return None
    if not _balanced(line, mask, shut_pipe + 1, close):
        return None
    head, tail = line[: shut_pipe + 1], line[close:]
    return f'{head} {{ panic!("{PROBE_MESSAGE}");{body} }}{tail}'


def probe_for(lines: list[str], masks: list[list[bool]], i: int) -> str:
    """The probe most likely to compile at line `i`.

    Three shapes, tried in this order, and the order is the point: a match arm's
    body is the right thing to wrap even when it also contains a closure, because
    the mutated token can be anywhere in the arm.  The statement prepend is last
    because it is the one that works wherever it applies at all.

    Whatever comes back may still fail to compile, and that is a reported answer
    rather than a silent one — `probe_reachability` returns "not probed" with the
    reason and `report()` blocks on it until it is ruled.
    """
    for build in (_match_arm_probe, _closure_body_probe):
        got = build(lines, masks, i)
        if got is not None:
            return got
    return _statement_probe(lines, i)


def _macro_spans(line: str, mask: list[bool]) -> list[tuple[int, int]]:
    spans = []
    for m in re.finditer(r"[A-Za-z_][A-Za-z0-9_]*!\s*[\(\[]", line):
        if mask[m.end() - 1]:
            spans.append((m.start(), len(line)))
    return spans


def op_call_default(lines, masks, i, path, fn) -> list[Mutant]:
    """Replace a call that is a sub-expression with `Default::default()`.

    Restricted to calls nested inside another call: the point is to blank one
    computed value while leaving the surrounding statement intact, which is the
    shape of the defect that hashed a directory's filenames and not its contents.
    Replacing the OUTER call instead deletes the whole statement, which the tests
    generally do notice — so it is the weaker mutation and it is not generated.
    """
    line = lines[i]
    mask = masks[i]
    macros = _macro_spans(line, mask)
    calls: list[tuple[int, int, str]] = []  # (start_col, end_col, callee)
    for m in re.finditer(r"([A-Za-z_][A-Za-z0-9_]*(?:::[A-Za-z_][A-Za-z0-9_]*)*)\s*\(", line):
        open_col = m.end() - 1
        if open_col >= len(mask) or not mask[open_col]:
            continue
        callee = m.group(1)
        if callee in TRIVIAL_CALLEES or callee.split("::")[-1] in TRIVIAL_CALLEES:
            continue
        if line[m.start() - 1 : m.start()] == "!":
            continue  # a macro's name
        close = match_paren(lines, masks, i, open_col)
        if close is None or close[0] != i:
            continue  # multi-line call: leave it to the coarser operators
        start_col = m.start()
        if line[start_col - 1 : start_col] == ".":
            # A method call.  Replacing `recv.method(..)` means replacing the
            # receiver too, or the mutant reads `recv.Default::default()`.  Only a
            # plain identifier receiver can be found reliably from text; anything
            # chained is left alone rather than mangled.
            j = start_col - 1
            k = j - 1
            while k >= 0 and (line[k].isalnum() or line[k] == "_"):
                k -= 1
            if k == j - 1 or (k >= 0 and line[k] in ".)]?"):
                continue
            start_col = k + 1
        calls.append((start_col, close[1], callee))
    if len(calls) < 2:
        return []
    nested = [
        (s, e)
        for s, e, _ in calls
        if any(os_ < s and e < oe for os_, oe, _ in calls)
        and not any(ms <= s < me for ms, me in macros)
    ]
    out = []
    for start_col, end_col in nested[:2]:
        after = line[:start_col] + "Default::default()" + line[end_col + 1 :]
        out.append(
            Mutant(
                path=path,
                start=i,
                end=i,
                operator="CALL_DEFAULT",
                before=line,
                after=after,
                probe=probe_for(lines, masks, i),
                function=fn,
            )
        )
    return out


def op_try_default(lines, masks, i, path, fn) -> list[Mutant]:
    """`expr?` stops propagating and folds into a default instead.

    The failure this models: a `None` that used to force unconditional staleness
    becomes a stable value that compares equal to itself on the next run, so the
    step settles over an artifact that is not there.
    """
    line = lines[i]
    mask = masks[i]
    for m in re.finditer(r"\)\?", line):
        pos = m.start() + 1
        if pos >= len(mask) or not mask[pos]:
            continue
        after = line[:pos] + ".unwrap_or_default()" + line[pos + 1 :]
        return [
            Mutant(
                path=path,
                start=i,
                end=i,
                operator="TRY_DEFAULT",
                before=line,
                after=after,
                probe=probe_for(lines, masks, i),
                function=fn,
            )
        ]
    return []


def op_entry_overwrite(lines, masks, i, path, fn) -> list[Mutant]:
    """`m.entry(k).or_insert(v)` becomes `m.insert(k, v)`: last write wins.

    Modelled on a real survivor.  Two phases record the same key, the first with
    a parsed, source-derived answer and the second with a guess; `or_insert` keeps
    the first, `insert` keeps the guess.
    """
    line = lines[i]
    mask = masks[i]
    m = re.search(r"\.entry\s*\(", line)
    if not m or not mask[m.end() - 1]:
        return []
    close = match_paren(lines, masks, i, m.end() - 1)
    if close is None or close[0] != i:
        return []
    key_expr = line[m.end() : close[1]]
    rest = line[close[1] + 1 :]
    m2 = re.match(r"\s*\.(or_insert|or_default|or_insert_with)\s*\(", rest)
    if not m2:
        return []
    call_open = close[1] + 1 + m2.end() - 1
    close2 = match_paren(lines, masks, i, call_open)
    if close2 is None or close2[0] != i:
        return []
    value_expr = line[call_open + 1 : close2[1]]
    if m2.group(1) == "or_default":
        value_expr = "Default::default()"
    elif m2.group(1) == "or_insert_with":
        cl = re.match(r"\s*\|\|\s*(.*)$", value_expr)
        if not cl:
            return []
        value_expr = cl.group(1)
    receiver = line[: m.start()]
    tail = line[close2[1] + 1 :]
    after = f"{receiver}.insert({key_expr}, {value_expr}){tail}"
    return [
        Mutant(
            path=path,
            start=i,
            end=i,
            operator="ENTRY_OVERWRITE",
            before=line,
            after=after,
            probe=probe_for(lines, masks, i),
            function=fn,
        )
    ]


TOKEN_SWAPS: list[tuple[str, str, str]] = [
    ("CMP_FLIP", " == ", " != "),
    ("CMP_FLIP", " != ", " == "),
    ("ORD_RELAX", " < ", " <= "),
    ("ORD_RELAX", " > ", " >= "),
    ("ORD_RELAX", " <= ", " < "),
    ("ORD_RELAX", " >= ", " > "),
    ("LOGIC_FLIP", " && ", " || "),
    ("LOGIC_FLIP", " || ", " && "),
]


def op_token_swap(lines, masks, i, path, fn) -> list[Mutant]:
    """A comparison, an ordering, a logical connective or a bool literal, flipped.

    Every mutant here carries `_statement_probe`, the same probe the other
    single-line operators take.  It did not, and the cost of that was the defect
    this gate exists to find, one level in: `probe_reachability` returned
    "not probed" without running anything, `report()` sent everything that was
    not "no" into the blocking tier, and the survivor printed under a header
    reading "the tests run this line and none of them noticed" when nothing had
    measured whether any test runs it.  On a function no test calls, the same
    line came out twice under opposite claims — UNREACHED from op_guard and
    UNPINNED from here — and the false one failed the job.
    """
    line = lines[i]
    mask = masks[i]
    probe = probe_for(lines, masks, i)
    out = []
    for operator, needle, replacement in TOKEN_SWAPS:
        pos = line.find(needle)
        if pos == -1 or not all(mask[pos : pos + len(needle)]):
            continue
        after = line[:pos] + replacement + line[pos + len(needle) :]
        out.append(
            Mutant(
                path=path,
                start=i,
                end=i,
                operator=operator,
                before=line,
                after=after,
                probe=probe,
                function=fn,
            )
        )
        break
    for m in re.finditer(r"\b(true|false)\b", line):
        if not all(mask[m.start() : m.end()]):
            continue
        flipped = "false" if m.group(1) == "true" else "true"
        out.append(
            Mutant(
                path=path,
                start=i,
                end=i,
                operator="BOOL_LIT_FLIP",
                before=line,
                after=line[: m.start()] + flipped + line[m.end() :],
                probe=probe,
                function=fn,
            )
        )
        break
    return out


def op_fn_body_default(lines, masks, i, path, fn) -> list[Mutant]:
    """Replace a whole function body with a trivial value.

    Kept for the case it is genuinely good at — a function no test calls at all —
    and NOT relied on for the rest.  Every historical survivor in this repo lived
    inside a function that several tests already drove, where this operator is
    killed at a granularity coarser than the defect and reports the function
    covered.  See the module docstring.
    """
    stripped = lines[i].lstrip()
    if not re.match(r"(pub(\([^)]*\))?\s+)?(async\s+)?(unsafe\s+)?fn\s", stripped):
        return []
    open_line = None
    for j in range(i, min(i + 12, len(lines))):
        text = lines[j].rstrip()
        if text.endswith("{") and masks[j][len(text) - 1]:
            open_line = j
            break
        if text.endswith(";"):
            return []  # a trait signature with no body
    if open_line is None:
        return []
    depth = 0
    close_line = None
    for j in range(open_line, len(lines)):
        for pos, ch in enumerate(lines[j]):
            if not masks[j][pos]:
                continue
            if ch == "{":
                depth += 1
            elif ch == "}":
                depth -= 1
                if depth == 0:
                    close_line = j
                    break
        if close_line is not None:
            break
    if close_line is None or close_line <= open_line + 1:
        return []
    indent = lines[open_line][: len(lines[open_line]) - len(lines[open_line].lstrip())]
    head = "".join(lines[i : open_line + 1])
    before = "".join(lines[i : close_line + 1])
    return [
        Mutant(
            path=path,
            start=i,
            end=close_line,
            operator="FN_BODY_DEFAULT",
            before=before,
            after=f"{head}{indent}    Default::default()\n{indent}}}\n",
            probe=f'{head}{indent}    panic!("{PROBE_MESSAGE}")\n{indent}}}\n',
            function=fn,
        )
    ]


# How many lines an arm's pattern and guard may span before its `=>`.
ARM_HEAD_LINES = 8


@dataclass
class Arm:
    """One arm of a `match`, located by its text.  Positions are 0-based."""

    start: int  # the line the arm begins; nothing but indentation precedes it
    indent: str
    arrow: tuple[int, int]  # the `=` of the arm's `=>`
    guard: tuple[int, int] | None  # the `i` of the guard's `if`, when it has one
    end: int  # the line the arm ends; no code follows it on that line
    pattern: str  # the pattern's text, whitespace collapsed
    last: bool  # the match's closing brace follows it


def _code_after(lines, masks, line: int, col: int):
    """Code characters from (line, col) onward, skipping whitespace."""
    for j in range(line, len(lines)):
        for pos in range(col if j == line else 0, len(lines[j])):
            if pos < len(masks[j]) and masks[j][pos] and not lines[j][pos].isspace():
                yield j, pos, lines[j][pos]


def _code_before(lines, masks, line: int, col: int):
    """Code characters strictly before (line, col), nearest first."""
    for j in range(line, -1, -1):
        for pos in range(min(col, len(lines[j])) if j == line else len(lines[j]), 0, -1):
            p = pos - 1
            if p < len(masks[j]) and masks[j][p] and not lines[j][p].isspace():
                yield j, p, lines[j][p]


def _first_code(lines, masks, line: int, col: int) -> tuple[int, int] | None:
    return next(((j, p) for j, p, _ in _code_after(lines, masks, line, col)), None)


def _first_token(lines, line: int, col: int) -> tuple[int, int] | None:
    """The first character from (line, col) on that is not whitespace or comment.

    Unlike `_first_code`, this stops at a string, char or raw-string literal.  The
    code mask hides a literal and a comment alike, so an arm whose pattern opens
    with `"b"` was taken to begin after the literal, and its widening came out as
    `"b" _ if …`, which the compiler refuses.  (line, col) has to sit outside any
    literal or comment, as the position after a code character does.
    """
    j, p = line, col
    while j < len(lines):
        text = lines[j]
        if p >= len(text):
            j, p = j + 1, 0
        elif text[p].isspace():
            p += 1
        elif text.startswith("//", p):
            p = len(text)
        elif text.startswith("/*", p):
            # Unnested, as `code_mask` reads a block comment.
            close = text.find("*/", p + 2)
            while close == -1:
                j += 1
                if j >= len(lines):
                    return None
                text = lines[j]
                close = text.find("*/")
            p = close + 2
        else:
            return j, p
    return None


def _is_word(ch: str) -> bool:
    return ch.isalnum() or ch == "_"


def _opens_a_match(lines, masks, line: int, col: int) -> bool:
    """Is the `{` at (line, col) the body of a `match`?

    Reads back from the brace to the start of the expression it belongs to — the
    nearest `;`, `,`, brace or unmatched bracket at depth 0 — and looks for the
    keyword.  `macro_rules!` and `select!` bodies have arms with `=>` too, and
    their braces are not a match's.
    """
    depth = 0
    stop = (max(0, line - 4), 0)
    for j, p, ch in _code_before(lines, masks, line, col):
        if j < line - 4:
            break
        if ch in ")]":
            depth += 1
        elif ch in "([":
            if depth == 0:
                stop = (j, p + 1)
                break
            depth -= 1
        elif depth == 0 and ch in ";,{}":
            stop = (j, p + 1)
            break
    text = []
    for j in range(stop[0], line + 1):
        lo = stop[1] if j == stop[0] else 0
        hi = col if j == line else len(lines[j])
        text.append(
            "".join(lines[j][p] if p < len(masks[j]) and masks[j][p] else " " for p in range(lo, hi))
        )
    return re.search(r"\bmatch\b", " ".join(text)) is not None


def arm_at(lines: list[str], masks: list[list[bool]], i: int) -> Arm | None:
    """The `match` arm whose head — pattern, guard and `=>` — holds line `i`.

    None unless the arm has lines of its own: it begins a line, it ends one, and
    it sits directly inside a `match`.  An arm sharing a line with another arm or
    with the match's closing brace cannot be cut out by whole lines, and is left.
    """
    first = _first_code(lines, masks, i, 0)
    if first is None or first[0] != i:
        return None
    # Forward to the `=>`, at the depth line `i` starts at.  A `,` or `;` first
    # means line `i` is in a body, not a head; so does closing a bracket it
    # did not open.
    depth = 0
    arrow = None
    for j, p, ch in _code_after(lines, masks, i, 0):
        if j >= i + ARM_HEAD_LINES:
            return None
        if ch in "([{":
            depth += 1
        elif ch in ")]}":
            depth -= 1
            if depth < 0:
                return None
        elif depth == 0 and ch in ",;":
            return None
        elif (
            depth == 0
            and ch == "="
            and lines[j][p + 1 : p + 2] == ">"
            and masks[j][p + 1]
        ):
            arrow = (j, p)
            break
    if arrow is None:
        return None
    # Back to where the arm begins: the previous arm's `,` or closing `}`, or
    # the match's own `{`.
    depth = 0
    boundary = None
    for j, p, ch in _code_before(lines, masks, i, first[1]):
        if j < i - ARM_HEAD_LINES:
            return None
        if ch in ")]":
            depth += 1
        elif ch in "([":
            if depth == 0:
                return None
            depth -= 1
        elif ch == "}":
            if depth == 0:
                boundary = (j, p)
                break
            depth += 1
        elif ch == "{":
            if depth == 0:
                boundary = (j, p)
                break
            depth -= 1
        elif depth == 0 and ch == ",":
            boundary = (j, p)
            break
        elif depth == 0 and ch == ";":
            return None
    if boundary is None:
        return None
    start = _first_token(lines, boundary[0], boundary[1] + 1)
    if start is None or start[0] == boundary[0]:
        return None
    if lines[start[0]][start[1]] in "|#":
        return None  # a leading `|` or an attribute: not a shape cut cleanly here
    # The brace the arm sits directly inside has to be a match's.
    depth = 0
    opener = None
    for j, p, ch in _code_before(lines, masks, start[0], start[1]):
        if ch in ")]}":
            depth += 1
        elif ch in "([{":
            if depth == 0:
                opener = (j, p, ch)
                break
            depth -= 1
    if opener is None or opener[2] != "{" or not _opens_a_match(lines, masks, opener[0], opener[1]):
        return None
    # The guard: the keyword `if` at depth 0 in the head.
    guard = None
    depth = 0
    for j, p, ch in _code_after(lines, masks, start[0], start[1]):
        if (j, p) == arrow:
            break
        if ch in "([{":
            depth += 1
        elif ch in ")]}":
            depth -= 1
        elif (
            depth == 0
            and lines[j].startswith("if", p)
            and (p == 0 or not _is_word(lines[j][p - 1]))
            and not _is_word(lines[j][p + 2 : p + 3] or " ")
        ):
            guard = (j, p)
            break
    # Forward from the `=>` to the arm's end: a `,` at depth 0, or a block that
    # closes and is not continued by `else`, `.` or `?`, or the match's own `}`.
    depth = 0
    end = None
    last = None
    for j, p, ch in _code_after(lines, masks, arrow[0], arrow[1] + 2):
        if ch in "([{":
            depth += 1
        elif ch in ")]}":
            depth -= 1
            if depth < 0:
                end = last
                break
            if depth == 0 and ch == "}":
                following = _first_code(lines, masks, j, p + 1)
                if following is None:
                    end = (j, p)
                    break
                nj, np_ = following
                nxt = lines[nj][np_]
                if nxt == ",":
                    end = following
                    break
                if nxt in ".?" or (
                    lines[nj].startswith("else", np_)
                    and not _is_word(lines[nj][np_ + 4 : np_ + 5] or " ")
                ):
                    last = (j, p)
                    continue
                end = (j, p)
                break
        elif depth == 0 and ch == ",":
            end = (j, p)
            break
        last = (j, p)
    if end is None:
        return None
    rest = _first_code(lines, masks, end[0], end[1] + 1)
    if rest is not None and rest[0] == end[0]:
        return None  # something else shares the arm's last line
    last = rest is not None and lines[rest[0]][rest[1]] == "}"
    head_stop = guard or arrow
    pattern = "".join(
        lines[j][
            (start[1] if j == start[0] else 0) : (head_stop[1] if j == head_stop[0] else len(lines[j]))
        ]
        for j in range(start[0], head_stop[0] + 1)
    )
    return Arm(
        start=start[0],
        indent=lines[start[0]][: start[1]],
        arrow=arrow,
        guard=guard,
        end=end[0],
        pattern=" ".join(pattern.split()),
        last=last,
    )


# Neither arm operator touches the last arm of a match, and the reason is
# exhaustiveness rather than cost.  In a match that compiles, a value reaching the
# last arm is one no earlier arm took, and some unguarded arm matches it — which
# can only be the last one.  So an unguarded last arm already matches every value
# that reaches it: widening it changes nothing, and deleting it leaves the match
# not exhaustive.  A guarded last arm is reached by no value at all, since the
# unguarded arm that covers each value sits above it.  This is the arm that is
# usually `_ => …`.


def op_arm_delete(lines, masks, i, path, fn) -> list[Mutant]:
    """Delete one arm of a `match`, so its values fall to the arms below it.

    Modelled on arms that shipped with no test taking them: a new variant handled
    by its own arm, where the suite stays green when the arm is gone because every
    value it catches is also caught, differently, by the arm after it.

    The probe is a copy of the arm's own pattern and guard, placed in front of it,
    whose body panics — so it fires exactly when a test takes this arm.
    """
    arm = arm_at(lines, masks, i)
    if arm is None or arm.last:
        return []
    aj, ap = arm.arrow
    head = "".join(lines[arm.start : aj]) + lines[aj][:ap]
    before = "".join(lines[arm.start : arm.end + 1])
    return [
        Mutant(
            path=path,
            start=arm.start,
            end=arm.end,
            operator="ARM_DELETE",
            before=before,
            after="",
            probe=f'{head}=> panic!("{PROBE_MESSAGE}"),\n{before}',
            function=fn,
        )
    ]


def op_arm_widen(lines, masks, i, path, fn) -> list[Mutant]:
    """Widen one arm's pattern to `_`, keeping its guard where it has one.

    Modelled on the arm `Some(_) if reads_no_table(&fn_name)`: widened to
    `_ if reads_no_table(..)` it left the suite green, because no test's `None`
    made the guard true, so nothing held the pattern half of the arm.

    A pattern whose binding the guard or body uses stops compiling once widened;
    the compiler's refusal is set aside by `classify`, not counted as a kill.

    The probe is a `_ => panic!(..)` arm in front of this one, which fires when
    the match reaches this arm at all — the values a widened pattern would take.
    """
    arm = arm_at(lines, masks, i)
    if arm is None or arm.last or arm.pattern == "_":
        return []
    aj, ap = arm.arrow
    guard = ""
    if arm.guard is not None:
        gj, gp = arm.guard
        guard = "".join(lines[j][(gp if j == gj else 0) :] for j in range(gj, aj)) + (
            lines[aj][(gp if aj == gj else 0) : ap]
        )
    before = "".join(lines[arm.start : aj + 1])
    return [
        Mutant(
            path=path,
            start=arm.start,
            end=aj,
            operator="ARM_WIDEN",
            before=before,
            after=f"{arm.indent}_ {guard}{lines[aj][ap:]}",
            probe=f'{arm.indent}_ => panic!("{PROBE_MESSAGE}"),\n{before}',
            function=fn,
        )
    ]


def _enclosing_brace(lines, masks, line: int, col: int) -> tuple[int, int] | None:
    """The unmatched `{` that (line, col) sits directly inside, or None when the
    nearest unmatched bracket is a `(` or `[`, or there is none."""
    depth = 0
    for j, p, ch in _code_before(lines, masks, line, col):
        if ch in ")]}":
            depth += 1
        elif ch in "([{":
            if depth == 0:
                return (j, p) if ch == "{" else None
            depth -= 1
    return None


def _code_text(line: str, mask: list[bool], stop: int) -> str:
    """`line[:stop]` with everything that is not code blanked to spaces."""
    return "".join(line[p] if p < len(mask) and mask[p] else " " for p in range(min(stop, len(line))))


# The path a struct literal opens with: `Name {`, `module::Name {`, `Self {`,
# `Enum::Variant {`, `Name::<T> {`.  The last segment is a type or a variant, so
# it starts upper case; `Self` does too.
_LITERAL_PATH = re.compile(
    r"(?:^|[^A-Za-z0-9_:>])(?:[A-Za-z_][A-Za-z0-9_]*::)*([A-Z][A-Za-z0-9_]*)(?:::<[^{}]*>)?\s*$"
)
# Keywords that, before a `Name {`, make the brace a definition or a block rather
# than a literal: `struct Pair {`, `impl Pair {`, `fn f() -> Pair {`.
_NOT_A_LITERAL = re.compile(r"\b(struct|enum|union|trait|impl|mod|fn)\b")
# A field line: `name: value` and nothing else, the value on the same line.
_FIELD_LINE = re.compile(r"^(\s*)(?:r#)?[a-z_][A-Za-z0-9_]*\s*:(?!:)\s*")
# Values `Default::default()` already equals for their type: replacing them
# changes nothing a test could see, so the mutant is equivalent by construction.
# Any `Type::default()` is skipped: short of an unsizing coercion, `Type` is the
# field's type and the mutant calls the same method.  `Type::new()` is
# skipped only for the std and indexmap types whose empty constructor is their
# `Default`; a user type's `new()` may differ from its `Default`.
TRIVIAL_FIELD_VALUE = re.compile(
    r"Default::default\(\)"
    r"|None|false|\"\"|vec!\[\]|String::from\(\"\"\)"
    r"|0(?:\.0)?(?:_?(?:[iu](?:8|16|32|64|128|size)|f32|f64))?"
    r"|(?:[A-Za-z_][A-Za-z0-9_]*::)*[A-Za-z_][A-Za-z0-9_]*(?:::<[^()]*>)?::default\(\)"
    r"|(?:(?:std::)?(?:collections::|path::|ffi::)?|indexmap::)?"
    r"(?:Vec|VecDeque|String|BTreeMap|BTreeSet|HashMap|HashSet|IndexMap|IndexSet|BinaryHeap"
    r"|PathBuf|OsString)"
    r"(?:::<[^()]*>)?::new\(\)"
)


# Wrappers whose `Default` holds the default of what they wrap, so
# `RefCell::new(Seen::default())` and `AtomicU32::new(0)` equal their default.
_DEFAULT_WRAPPER = re.compile(
    r"(?:(?:std::)?(?:cell::|sync::(?:atomic::)?|rc::|boxed::)?)"
    r"(?:RefCell|Cell|Mutex|RwLock|Rc|Arc|Box|Atomic[A-Za-z0-9]+)(?:::<[^()]*>)?::new\((.*)\)"
)


def _trivial_field_value(value: str) -> bool:
    """Does `value` already equal `Default::default()` for its field's type?"""
    for _ in range(4):
        if TRIVIAL_FIELD_VALUE.fullmatch(value):
            return True
        wrapped = _DEFAULT_WRAPPER.fullmatch(value)
        if wrapped is None:
            return False
        value = wrapped.group(1).strip()
    return False


def _struct_literal_at(lines, masks, i: int) -> bool:
    """Is line `i` directly inside a struct literal's braces?

    The brace has to follow a type path (`Pair {`, `Self {`, `Kind::Named {`) on
    its own line, with no keyword that makes it a definition, and must not sit
    inside an `enum`'s braces, which would make it a struct-like variant's
    declaration.  A struct *pattern* — `let Pair { a, .. } = p`, a match arm, an
    `if let` — reads the same up to its closing brace, so what follows that brace
    decides, past any `)` or `]` of a pattern around it: `=`, `=>`, `|`, `in` or
    a match guard's `if` after it is a pattern.
    """
    opener = _enclosing_brace(lines, masks, i, 0)
    if opener is None:
        return False
    oj, op = opener
    prefix = _code_text(lines[oj], masks[oj], op)
    if not _LITERAL_PATH.search(prefix) or _NOT_A_LITERAL.search(prefix):
        return False
    outer = _enclosing_brace(lines, masks, oj, op)
    if outer is not None:
        text = _code_text(lines[outer[0]], masks[outer[0]], outer[1])
        head = text.strip()
        if not head or head.startswith(">") or re.search(r"\bwhere\b", text):
            # An item's own `{` after split generics or a `where` clause: its
            # `enum` line is above, within the item's header.  A line that
            # cannot be in a type's header ends the search, so a `fn` below
            # an enum is not read as one of its variants.
            for j in range(outer[0] - 1, max(-1, outer[0] - 12), -1):
                above = _code_text(lines[j], masks[j], len(lines[j]))
                if _ITEM_NAME.search(above):
                    text = above
                    break
                if re.search(r"\bfn\b|=>|[;{}|]", above):
                    break
        if re.search(r"\benum\b", text):
            return False
    depth = 0
    for j, p, ch in _code_after(lines, masks, oj, op):
        if ch in "([{":
            depth += 1
        elif ch in ")]}":
            depth -= 1
            if depth == 0:
                # Past the brackets of an enclosing pattern, `Err(E::V { .. })`
                # or `Some([P { .. }])`, to what decides it.
                after = _first_code(lines, masks, j, p + 1)
                while after is not None and lines[after[0]][after[1]] in ")]":
                    after = _first_code(lines, masks, after[0], after[1] + 1)
                if after is None:
                    return True
                rest = lines[after[0]][after[1] :]
                # `|` is an or-pattern; `||` is a boolean after a call.
                or_pattern = rest.startswith("|") and not rest.startswith("||")
                if rest.startswith("=>") or or_pattern or re.match(r"(?:in|if)\b", rest):
                    return False
                return not (rest.startswith("=") and not rest.startswith("=="))
    return False


def op_field_default(lines, masks, i, path, fn) -> list[Mutant]:
    """A struct literal's `name: value,` becomes `name: Default::default(),`.

    Modelled on a pull request whose change was a field added to a literal (and a
    serde attribute, and tests): no other operator touches a field's value, so
    the gate reported no mutable code and exited 0 on a change several tests held.

    Only a field whose whole value is on its line, brackets balanced, ending the
    line with or without its comma.  The shorthand `name,` is left alone.  A value
    `Default::default()` already equals (`None`, `0`, `Vec::new()` …) is skipped,
    since the mutant would be equivalent by construction.  A type with no
    `Default` makes the compiler refuse the mutant, which says nothing about the
    tests, so `classify` sets that refusal aside rather than counting it a kill.

    The probe wraps the value, `name: { panic!(..); value },`, which fires
    exactly when a test builds this literal.
    """
    line, mask = lines[i], masks[i]
    m = _FIELD_LINE.match(line)
    if not m or not all(mask[m.start(0) + len(m.group(1)) : m.end()]):
        return []
    columns = _code_columns(line, mask)
    if not columns:
        return []
    last = columns[-1]
    value_end = last if line[last] == "," else last + 1
    if line[last] != ",":
        # With no comma the value ends the line only if the literal's `}` is
        # next; otherwise it goes on, `.method()` on the line below, and only
        # its head is on this one.
        following = _first_code(lines, masks, i, last + 1)
        if following is None or lines[following[0]][following[1]] != "}":
            return []
    value_start = m.end()
    value = line[value_start:value_end].strip()
    if not value or _trivial_field_value(value):
        return []
    # A string value is masked, so the last code column can sit before it.
    if value_end <= value_start or not _balanced(line, mask, value_start, value_end):
        return []
    if not _struct_literal_at(lines, masks, i):
        return []
    head, tail = line[:value_start], line[value_end:]
    raw = line[value_start:value_end]
    return [
        Mutant(
            path=path,
            start=i,
            end=i,
            operator="FIELD_DEFAULT",
            before=line,
            after=f"{head}Default::default(){tail}",
            probe=f'{head}{{ panic!("{PROBE_MESSAGE}"); {raw.strip()} }}{tail}',
            function=fn,
        )
    ]


# How many lines a wrapped `#[serde(..)]` attribute may span.
SERDE_ATTR_LINES = 12
_SERDE_ATTR = re.compile(r"^(\s*)#\[serde\(")
_ITEM_NAME = re.compile(r"\b(?:struct|enum|union)\s+([A-Za-z_][A-Za-z0-9_]*)")
_MEMBER_NAME = re.compile(r"^\s*(?:pub(?:\([^)]*\))?\s+)?(?:r#)?([A-Za-z_][A-Za-z0-9_]*)\s*([:,({=]|$)")
_OPENER_NAME = re.compile(r"([A-Za-z_][A-Za-z0-9_]*)\s*(?:<[^{}]*>)?\s*$")


def _enclosing_paren(lines, masks, line: int, col: int) -> tuple[int, int] | None:
    """The unmatched `(` that (line, col) sits directly inside, or None."""
    depth = 0
    for j, p, ch in _code_before(lines, masks, line, col):
        if ch in ")]}":
            depth += 1
        elif ch in "([{":
            if depth == 0:
                return (j, p) if ch == "(" else None
            depth -= 1
    return None


def _tuple_position(lines, masks, i: int) -> int | None:
    """Which positional field of a tuple struct or variant line `i` begins, from 0,
    or None when the nearest unmatched bracket is not a `(`.  A comma inside a
    field's generics (`HashMap<K, V>`) separates no fields, so `<` and `>` nest
    here, an arrow's `>` aside."""
    depth = 0
    angle = 0
    commas = 0
    for j, p, ch in _code_before(lines, masks, i, 0):
        if ch in ")]}":
            depth += 1
        elif ch in "([{":
            if depth == 0:
                return commas if ch == "(" else None
            depth -= 1
        elif ch == ">" and lines[j][p - 1 : p] != "-":
            angle += 1
        elif ch == "<":
            angle -= 1
        elif ch == "," and depth == 0 and angle <= 0:
            commas += 1
    return None


def _attribute_item(lines: list[str], masks: list[list[bool]], i: int, head: int | None = None) -> str:
    """What an attribute on line `i` belongs to, for the report and the key.

    A container attribute is followed (past further attributes and doc comments)
    by the `struct` or `enum` line itself, and is named for the type.  A field's
    or a variant's is named for its place: `Type.field`, `Enum::Variant.field`,
    `Enum.Variant`, or `Type.0` for a tuple's first field.  The same attribute on
    two fields is the usual pattern, and the key holds no line number, so a name
    that left the member out would give both one key: `generate` would run the
    first and drop the second as a duplicate.  `i` is the attribute's last line
    and `head` its first, when it spans several.
    """
    member = None
    for j in range(i + 1, min(i + 12, len(lines))):
        stripped = lines[j].lstrip()
        if not stripped.strip() or stripped.startswith(("#[", "//")):
            continue
        m = _ITEM_NAME.search(_code_text(lines[j], masks[j], len(lines[j])))
        if m:
            return m.group(1)
        position = _tuple_position(lines, masks, j)
        if position is not None:
            member = str(position)
        else:
            m = _MEMBER_NAME.match(lines[j])
            member = m.group(1) if m else None
        break
    # The names of the braces the attribute sits inside, innermost last:
    # `enum E {` then `A {` gives `E::A`.
    names: list[str] = []
    at = (i if head is None else head, 0)
    while True:
        # A tuple's `(` when no brace is nearer: its name stands before it.
        opener = _enclosing_brace(lines, masks, *at) or _enclosing_paren(lines, masks, *at)
        if opener is None:
            break
        text = _code_text(lines[opener[0]], masks[opener[0]], opener[1])
        item = _ITEM_NAME.search(text)
        if item is None and (not _OPENER_NAME.search(text) or re.search(r"\bwhere\b", text)):
            # The item's own brace on a line that names nothing (a bare `{`,
            # `> {` closing generics split across lines) or after a `where`
            # clause: the `struct` line is above it, and its name is the
            # type's, not the bound's last word.
            for j in range(opener[0] - 1, max(-1, opener[0] - 12), -1):
                item = _ITEM_NAME.search(_code_text(lines[j], masks[j], len(lines[j])))
                if item:
                    break
        if item is not None:
            names.insert(0, item.group(1))
            break
        m = _OPENER_NAME.search(text)
        if m:
            names.insert(0, m.group(1))
        at = opener
    owner = "::".join(names) or "<file scope>"
    return f"{owner}.{member}" if member else owner


def op_serde_arg_drop(lines, masks, i, path, fn) -> list[Mutant]:
    """Remove one argument of a `#[serde(..)]` attribute; the line, if it is the only one.

    Modelled on a pull request whose change was `#[serde(skip_serializing_if =
    "Option::is_none")]` on a field, a field in a struct literal, and tests: the
    gate reported no mutable code, though removing that attribute reddens several
    tests.  Removing an argument is the one mutation that applies to every serde
    argument alike (`default`, `rename`, `skip_serializing_if`, `flatten` …), and
    it is the change a careless edit makes.

    The attribute may span lines, as rustfmt wraps a long one; a change to any of
    its lines mutates the whole of it, written back on one line.  Nothing but the
    closing `]` may follow its `)`.  Commas inside a string argument are not
    separators: the code mask hides the string.

    It carries no probe, and that is a fact about attributes, not a gap: serde
    takes only a path where a value could go, so no `panic!` can be put inside
    one.  A survivor is reported UNPROBED and fails the job until a test reddens
    or a dated ruling names why it is equivalent.  A compiler refusal (dropping
    `skip` on a field whose type cannot be serialised) counts as a kill: the
    attribute is held, by the compiler.
    """
    head = serde_attribute_start(lines, masks, i)
    if head is None:
        return []
    m = _SERDE_ATTR.match(lines[head])
    assert m is not None
    open_col = m.end() - 1
    close = match_paren(lines, masks, head, open_col)
    assert close is not None
    end, close_col = close
    rest = [p for p in _code_columns(lines[end], masks[end]) if p > close_col]
    if [lines[end][p] for p in rest] != ["]"]:
        return []
    # The arguments, each as its text with whitespace collapsed, split at the
    # commas at depth 0 across however many lines the attribute spans.
    args: list[str] = []
    current: list[tuple[str, bool]] = []

    def finish() -> str:
        # Whitespace collapses between tokens and never inside a string, or the
        # mutant would rename `"first  name"` as well as drop an argument.
        text = []
        for ch, code in current:
            if code and ch.isspace():
                if text and text[-1] != " ":
                    text.append(" ")
            else:
                text.append(ch)
        return "".join(text).strip()

    depth = 0
    if any("/*" in lines[j] for j in range(head, end + 1)):
        return []  # a block comment can sit between arguments; not cut here
    for j in range(head, end + 1):
        lo = open_col + 1 if j == head else 0
        hi = close_col if j == end else _line_comment_start(lines[j], masks[j])
        for pos in range(lo, hi):
            ch = lines[j][pos]
            code = pos < len(masks[j]) and masks[j][pos]
            if code and ch in "([{":
                depth += 1
            elif code and ch in ")]}":
                depth -= 1
            elif code and ch == "," and depth == 0:
                args.append(finish())
                current = []
                continue
            current.append((ch, code or ch == "\n"))
        current.append((" ", True))
    args.append(finish())
    args = [arg for arg in args if arg]
    if not args:
        return []
    indent = m.group(1)
    last = lines[end]
    newline = last[len(last.rstrip("\r\n")) :]
    before = "".join(lines[head : end + 1])
    item = _attribute_item(lines, masks, end, head)
    out = []
    for k in range(len(args)):
        kept = [arg for n, arg in enumerate(args) if n != k]
        after = f"{indent}#[serde({', '.join(kept)})]{newline}" if kept else ""
        out.append(
            Mutant(
                path=path,
                start=head,
                end=end,
                operator="SERDE_ARG_DROP",
                before=before,
                after=after,
                probe=None,
                function=item,
            )
        )
    return out


def _line_comment_start(line: str, mask: list[bool]) -> int:
    """Where a trailing `//` comment begins on `line`, or the line's length.

    The mask hides a string and a comment alike, but a comment runs to the end
    of the line: so the first character after the last code character opens
    either a string (`"…"`, kept) or the comment (`//`, dropped).
    """
    code = [p for p in range(min(len(line), len(mask))) if mask[p]]
    after = code[-1] + 1 if code else 0
    while after < len(line) and line[after].isspace():
        after += 1
    return after if line.startswith("//", after) else len(line)


def serde_attribute_start(lines: list[str], masks: list[list[bool]], i: int) -> int | None:
    """The line a `#[serde(` attribute holding line `i` opens on, or None.

    rustfmt wraps a long attribute one argument to a line, so a changed argument
    can sit several lines below the `#[serde(` that owns it.
    """
    for head in range(i, max(-1, i - SERDE_ATTR_LINES), -1):
        m = _SERDE_ATTR.match(lines[head])
        if m is None or not masks[head][m.end() - 1]:
            continue
        close = match_paren(lines, masks, head, m.end() - 1)
        if close is not None and close[0] >= i:
            return head
        return None
    return None


# Every operator's span must stay inside the item its first line belongs to.
# Nothing re-checks it downstream: a filter that did was removed after a planted
# failure proved no operator can reach the case, and a check nothing can redden
# is the defect this whole gate looks for.  An operator whose span could cross an
# item boundary — into a `#[cfg(test)]` module, for instance — has to consult
# `cfg_regions` itself.
OPERATORS = [
    op_guard,
    op_call_default,
    op_try_default,
    op_entry_overwrite,
    op_token_swap,
    op_fn_body_default,
    op_arm_delete,
    op_arm_widen,
    op_field_default,
]

# Operators for a changed line that is an attribute, which `generate` offers to
# nothing in OPERATORS: none of those has code to rewrite on an attribute line.
ATTRIBUTE_OPERATORS = [
    op_serde_arg_drop,
]

# Operators whose mutation the compiler may refuse for a reason that is no test's
# doing: a deleted arm can leave a match that is not exhaustive, a widened
# pattern can drop a binding the arm uses, and a field's type may have no
# `Default`.  `classify` sets such a refusal aside rather than counting it as a
# kill.
SET_ASIDE_WHEN_REFUSED = {"ARM_DELETE", "ARM_WIDEN", "FIELD_DEFAULT"}

# Why an operator offers no probe, printed beside its survivor.  An operator
# missing from here that returns a mutant with no probe is a defect in it.
NO_PROBE_REASON = {
    "SERDE_ARG_DROP": "an attribute takes only paths, so no panic can be put in one",
}


def generate(path: str, source: str, changed: set[int]) -> list[Mutant]:
    """Every candidate mutation on the changed lines of one file."""
    lines = source.splitlines(keepends=True)
    masks = masks_for(lines)
    skip = test_region(lines, masks)
    out: list[Mutant] = []
    seen: set[str] = set()
    for i in sorted(changed):
        if i >= len(lines) or i in skip:
            continue
        stripped = lines[i].lstrip()
        if stripped.startswith("//") or not stripped.strip():
            continue
        in_attribute = stripped.startswith("#[") or serde_attribute_start(lines, masks, i) is not None
        operators = ATTRIBUTE_OPERATORS if in_attribute else OPERATORS
        fn = enclosing_function(lines, i)
        for operator in operators:
            for mutant in operator(lines, masks, i, path, fn):
                if mutant.after == mutant.before:
                    continue
                if mutant.key in seen:
                    continue
                seen.add(mutant.key)
                out.append(mutant)
    return out


# --------------------------------------------------------------------------- #
# Applying and restoring
# --------------------------------------------------------------------------- #


class Tree:
    """The working tree, with a pristine copy of every file it touches.

    Restores by copying bytes back, never by `git checkout --`: a mutation loop
    that reverts through git will also throw away work that was not committed.
    """

    def __init__(self, root: Path) -> None:
        self.root = root
        self.snapshot_dir = Path(tempfile.mkdtemp(prefix="mutation-coverage-pristine-"))
        self.saved: dict[str, Path] = {}

    def _pristine(self, rel: str) -> Path:
        if rel not in self.saved:
            dest = self.snapshot_dir / rel.replace("/", "__")
            shutil.copyfile(self.root / rel, dest)
            self.saved[rel] = dest
        return self.saved[rel]

    def apply(self, mutant: Mutant, text: str) -> None:
        """Write one mutant, having first proved the span it claims to replace is there.

        A mutation that silently fails to apply produces the same green run as a
        test that cannot fail — the proof reports success in exactly the case it
        exists to catch.  Two things stop that here, and both are errors rather
        than warnings: the span must match the recorded text byte for byte, and
        the result must differ from what was there.

        There is deliberately no read-back of the write.  One was written and then
        deleted: `write_text` followed by `read_text` on the same path always
        agrees, so no planted failure could make it fire, and a check that cannot
        fail is the thing this whole gate exists to find.
        """
        self._pristine(mutant.path)
        target = self.root / mutant.path
        original = target.read_text()
        lines = original.splitlines(keepends=True)
        actual = "".join(lines[mutant.start : mutant.end + 1])
        if actual != mutant.before:
            raise Harness(
                f"anchor mismatch in {mutant.path} at lines "
                f"{mutant.start + 1}-{mutant.end + 1}\n  expected: {mutant.before!r}\n"
                f"  found:    {actual!r}"
            )
        mutated = "".join(lines[: mutant.start]) + text + "".join(lines[mutant.end + 1 :])
        if mutated == original:
            raise Harness(f"mutation for {mutant.key} changes nothing in {mutant.path}")
        target.write_text(mutated)

    def restore(self) -> None:
        for rel, pristine in self.saved.items():
            shutil.copyfile(pristine, self.root / rel)

    def cleanup(self) -> None:
        self.restore()
        shutil.rmtree(self.snapshot_dir, ignore_errors=True)


class Harness(Exception):
    """The harness could not do its job — distinct from a verdict about the code."""


# --------------------------------------------------------------------------- #
# Running the suite
# --------------------------------------------------------------------------- #

TEST_RESULT = re.compile(
    r"^test result: \w+\. (\d+) passed; (\d+) failed(?:; (\d+) ignored)?", re.M
)
FAILED_TEST = re.compile(r"^---- (\S+) stdout ----", re.M)
FAILURE_LIST = re.compile(r"^failures:\n((?:    \S+\n)+)", re.M)
# The end of one failing test's captured output: the next test's header, or the
# list of names libtest prints after every captured output.
FAILURE_SECTION_END = re.compile(r"^(?:---- \S+ stdout ----|failures:)$", re.M)
# Nextest output patterns (cargo-nextest 0.9.x, invoked with --color never and
# --failure-output immediate --status-level fail).
NEXTEST_SUMMARY = re.compile(
    r"^\s*Summary\s+\[[^\]]+\]\s+(\d+)(?:/\d+)?\s+tests?\s+run:\s+(.+)$", re.M
)
NEXTEST_NON_FAIL_STATUS = {
    "PASS",
    "SKIP",
    "SLOW",
    "START",
    "RETRY",
    "LEAK-PASS",
    "TIMEOUT-PASS",
    "XFAIL",
    "FLAKY",
    "Summary",
    "Cancelling",
    "Starting",
    "Running",
    "Compiling",
    "Finished",
}
NEXTEST_STATUS_LINE = re.compile(
    r"^\s*([A-Z][A-Z0-9_+ -]*?|Summary)\s+\[\s*\d+(?:\.\d+)?s\]\s*(.*)$"
)
NEXTEST_TEST_REST = re.compile(r"^(?:\(\s*\d+/\d+\)\s+)?(\S+)\s+(\S+)\s*$")
NEXTEST_STREAM_HEADER = re.compile(
    r"^(?:\s*(?:stdout|stderr)\s+─+\s*|--- (?:STDOUT|STDERR):\s+\S+\s+\S+\s+---)$"
)
NEXTEST_FLAGS = [
    "--color",
    "never",
    "--no-input-handler",
    "--show-progress",
    "none",
    "--status-level",
    "fail",
    "--final-status-level",
    "none",
    "--failure-output",
    "immediate",
]
# The most lines of one failing test's output the baseline report repeats.
FAILURE_OUTPUT_LINES = 60
RUNNING_BANNER = re.compile(r"^\s*Running (?:(unittests) )?(\S+) \(")
DOCTEST_BANNER = re.compile(r"^\s*Doc-tests \S+")
RUNNING_COUNT = re.compile(r"^running (\d+) test")
ANSI_ESCAPE = re.compile(r"\x1b\[[0-9;]*[A-Za-z]")
TARGETED_BATCH_SIZE = 6
TEST_BATCH_SIZE = 12
MAX_NAME_MATCHED_TESTS = 12
GENERIC_PATH_TOKENS = {
    "mod",
    "lib",
    "main",
    "test",
    "tests",
    "common",
    "util",
    "utils",
    "types",
    "error",
    "meta",
}


def _parse_nextest_target(binary_id: str) -> tuple[str, str]:
    """Classify a cargo-nextest binary id (`pkg`, `pkg::bin/name`, `pkg::test`)."""
    if "::" not in binary_id:
        return ("lib", binary_id)
    _, suffix = binary_id.split("::", 1)
    if suffix.startswith("bin/"):
        return ("bin", suffix)
    return ("test-name", suffix)


def _parse_nextest_output(
    out: str,
) -> tuple[bool, int, int, int, int, list[str], tuple[str, str] | None, dict[str, str], bool]:
    """Parse cargo-nextest 0.9.x output apart from any embedded libtest text.

    Returns `(is_nextest, passed, failed, timed_out_count, ignored, failing_tests,
    failing_target, sections, all_timed_out)`.
    """
    clean = ANSI_ESCAPE.sub("", out)
    passed = failed = timed_out_count = ignored = 0
    seen_summary = False
    fail_events: list[tuple[str, str, str]] = []
    captured: dict[str, list[str]] = {}
    current_test: str | None = None
    in_stream = False

    for line in clean.splitlines():
        if sm := NEXTEST_SUMMARY.match(line):
            seen_summary = True
            current_test = None
            in_stream = False
            tail = sm.group(2)
            if pm := re.search(r"(\d+)\s+passed\b", tail):
                passed += int(pm.group(1))
            if fm := re.search(r"(\d+)\s+failed\b", tail):
                failed += int(fm.group(1))
            if tm := re.search(r"(\d+)\s+timed out\b", tail):
                timed_out_count += int(tm.group(1))
            if sk := re.search(r"(\d+)\s+skipped\b", tail):
                ignored += int(sk.group(1))
            continue

        rstripped = line.rstrip()
        if (
            (rstripped and set(rstripped) <= {"─", "-"} and len(rstripped) >= 6)
            or line.startswith(("error:", "Cancelling"))
        ):
            current_test = None
            in_stream = False
            continue

        if m := NEXTEST_STATUS_LINE.match(line):
            status, rest = m.group(1).strip(), m.group(2)
            current_test = None
            in_stream = False
            if status not in NEXTEST_NON_FAIL_STATUS:
                if tm := NEXTEST_TEST_REST.match(rest):
                    binary_id, test_name = tm.group(1), tm.group(2)
                    fail_events.append((status, binary_id, test_name))
                    current_test = test_name
            continue

        if current_test is not None:
            if NEXTEST_STREAM_HEADER.match(line):
                in_stream = True
                continue
            if in_stream:
                text = line[4:] if line.startswith("    ") else line
                captured.setdefault(current_test, []).append(text)

    is_nextest = seen_summary or bool(fail_events)
    if not is_nextest:
        return False, 0, 0, 0, 0, [], None, {}, False

    names: list[str] = []
    for _, _, name in fail_events:
        if name not in names:
            names.append(name)
    failing_target = _parse_nextest_target(fail_events[0][1]) if fail_events else None
    sections: dict[str, str] = {}
    for name, buf in captured.items():
        body = "\n".join(buf).strip("\n")
        if body:
            sections[name] = body
    all_timed_out = (
        (timed_out_count > 0 and failed == 0)
        or (bool(fail_events) and all(s == "TIMEOUT" for s, _, _ in fail_events))
    )
    return (
        True,
        passed,
        failed + timed_out_count,
        timed_out_count,
        ignored,
        names,
        failing_target,
        sections,
        all_timed_out,
    )


def failure_output(out: str) -> dict[str, str]:
    """Each failing test's captured output (its panic message and anything it
    printed), by name, from cargo-nextest (`stdout ───` / `stderr ───`) or
    libtest (`---- <name> stdout ----`)."""
    is_nextest, _, _, _, _, _, _, nextest_sections, _ = _parse_nextest_output(out)
    if is_nextest:
        return nextest_sections
    sections: dict[str, str] = {}
    for header in FAILED_TEST.finditer(out):
        rest = out[header.end():]
        end = FAILURE_SECTION_END.search(rest)
        sections[header.group(1)] = (rest[: end.start()] if end else rest).strip("\n")
    return sections


def parse_target_summary(out: str) -> tuple[tuple[str, str] | None, int, int]:
    """Parse Cargo's test target banners (or cargo-nextest FAIL lines) from `out`.

    Returns `(failing_target, doctest_count, bin_test_count)`.  `failing_target`
    is `(kind, src_path_or_name)` for the first target that failed, where `kind`
    is `"lib"`, `"bin"`, `"test"`, `"test-name"` or `"doc"`.
    """
    is_nextest, _, _, _, _, _, nextest_target, _, _ = _parse_nextest_output(out)
    if is_nextest:
        return nextest_target, 0, 0
    current: tuple[str, str] | None = None
    failed_in: tuple[str, str] | None = None
    doctests = 0
    bin_tests = 0
    for line in ANSI_ESCAPE.sub("", out).splitlines():
        m = RUNNING_BANNER.match(line)
        if m:
            is_unit = bool(m.group(1))
            src = m.group(2).replace("\\", "/")
            if is_unit:
                kind = "lib" if src.endswith("/lib.rs") or src == "lib.rs" else "bin"
                current = (kind, src)
            else:
                current = ("test", src)
            continue
        if DOCTEST_BANNER.match(line):
            current = ("doc", "")
            continue
        cm = RUNNING_COUNT.match(line)
        if cm and current is not None:
            count = int(cm.group(1))
            if current[0] == "doc":
                doctests += count
            elif current[0] == "bin":
                bin_tests += count
            continue
        if line.startswith("test result: FAILED.") and failed_in is None:
            failed_in = current
    return failed_in, doctests, bin_tests


@dataclass
class SuiteRun:
    exit_code: int
    passed: int
    failed: int
    failing_tests: list[str]
    compile_error: bool
    timed_out: bool
    seconds: float
    # Did PROBE_MESSAGE appear in the run's output?  A probe run that reddens for
    # some other reason — a flaky test, a compile warning promoted to an error in
    # one target — is not evidence that the probed line executed, and reading the
    # exit code alone cannot tell the two apart.
    probe_fired: bool = False
    # Each failing test's captured output, by name: the panic message a red
    # baseline repeats, so a failure seen once in CI can be read, not only named.
    failure_output: dict[str, str] = field(default_factory=dict)
    # Tests libtest reported as ignored.  A test that needs a tool the machine
    # lacks is #[ignore]d rather than returning early, so this is where a green
    # earned by skipping shows: a skip that returned early would be in `passed`.
    ignored: int = 0
    # First target that failed in this run, `(kind, src_path)`, when any did.
    failing_target: tuple[str, str] | None = None
    # Number of doctests and bin unit tests Cargo reported running.
    doctests: int = 0
    bin_tests: int = 0
    # True when cargo-nextest finished on its own, but every failed test was killed
    # by nextest's per-test slow-timeout (distinct from `timed_out`, which means the
    # outer wall-clock limit stopped the suite before it finished).
    test_timed_out: bool = False


def caller_home() -> Path:
    """The home the gate was started with, which the scratch homes stand in for."""
    try:
        return Path.home()
    except RuntimeError as exc:
        raise Harness(f"could not find the home directory: {exc}") from exc


def scratch_environment(home: Path) -> dict[str, str]:
    """The caller's environment with HOME moved to `home`.

    arc keeps its keyed databases, run history and fetch cache under the home
    directory unless a variable names another folder.  A mutant that drops that
    variable sends every arc the tests spawn to the developer's own ~/.arcform,
    which then holds databases naming test folders long gone.  Cargo and rustup
    find the toolchain from HOME too, so CARGO_HOME and RUSTUP_HOME are pinned to
    where the real home puts them, or kept if the caller set them.  Incremental
    compilation defaults on so repeated one-line mutations reuse unchanged CGUs.
    """
    env = dict(os.environ)
    real_home = caller_home()
    env.setdefault("CARGO_HOME", str(real_home / ".cargo"))
    env.setdefault("RUSTUP_HOME", str(real_home / ".rustup"))
    env.setdefault("CARGO_INCREMENTAL", "1")
    env["HOME"] = str(home)
    return env


def _link_or_copy(src: str, dst: str) -> None:
    # Linked to its target, not to a link that would dangle in the scratch home.
    src = os.path.realpath(src)
    try:
        os.link(src, dst)
    except OSError:
        shutil.copy2(src, dst)


def seed_scratch_home(home: Path) -> None:
    """Give a scratch home the DuckDB extensions the real home has installed.

    DuckDB installs extensions under ~/.duckdb/extensions, and CI stages ducklake
    and httpfs there before the gate runs so no test downloads them.  An empty
    home would hide them, and a registry that serves nothing would then redden
    the baseline or kill an unrelated mutant.  Only the extensions folder is
    carried over, hard-linked where the file system allows: the rest of ~/.duckdb
    can hold stored secrets.
    """
    source = caller_home() / ".duckdb" / "extensions"
    target = home / ".duckdb" / "extensions"
    try:
        mode = os.stat(source).st_mode
    except FileNotFoundError:
        return
    except OSError as exc:
        raise Harness(f"could not read the DuckDB extensions folder {source}: {exc}") from exc
    if not stat.S_ISDIR(mode):
        raise Harness(f"{source} is not a folder, so no DuckDB extensions can be staged from it")
    try:
        # Links are followed: a relative one would dangle in the scratch home.
        shutil.copytree(source, target, symlinks=False, copy_function=_link_or_copy)
    except OSError as exc:
        raise Harness(
            f"could not stage the DuckDB extensions in {source} into a scratch home: {exc}"
        ) from exc
    finally:
        # The copied directories keep a read-only source's modes, which would
        # stop the scratch home being removed.  Only directories are touched:
        # the files are hard links to the caller's own.
        _make_directories_writable(home)


def _make_directories_writable(root: Path) -> None:
    for directory, _, _ in os.walk(root):
        try:
            mode = os.lstat(directory).st_mode
            os.chmod(directory, mode | stat.S_IRWXU)
        except OSError:
            pass


def remove_scratch_home(home: Path) -> None:
    """Remove a scratch home, or say it could not, rather than leave it silently."""
    _make_directories_writable(home)
    shutil.rmtree(home, ignore_errors=True)
    if home.exists():
        raise Harness(f"could not remove the scratch home {home}")


# How long a timed-out run's output may take to drain once its group is killed.
AFTER_KILL_SECONDS = 10


def _as_text(part: str | bytes | None) -> str:
    """Partial output from a timeout is bytes even with text=True."""
    if isinstance(part, bytes):
        return part.decode("utf-8", "replace")
    return part or ""


def _kill_group(proc: subprocess.Popen) -> None:
    try:
        os.killpg(proc.pid, signal.SIGKILL)
    except (ProcessLookupError, PermissionError):
        pass


def mutant_timeout(least: int | float, baseline: SuiteRun) -> int | float:
    """How long one mutant's run is given, in seconds.

    A timeout counts as a kill, so a limit near what the unmutated suite takes would
    score a mutation no test notices as caught.
    """
    return max(least, MUTANT_TIMEOUT_FACTOR * baseline.seconds)


def stopped_at_limit(limit: int | float) -> str:
    """What to say of a baseline stopped at its limit, which is no verdict on the suite."""
    return (
        f"SETUP: the baseline was stopped at its {limit:g}-second limit, before the suite "
        "finished.\n"
        "       That is not a test failing. Run it again, or raise --baseline-timeout."
    )


def run_suite(root: Path, command: list[str], timeout: int | float) -> SuiteRun:
    """Run `command` in `root` with HOME at a scratch folder, removed afterwards.

    The folder is new for each run, so nothing one mutant's tests leave in it can
    reach the next run, and it is removed whether the run passed, failed or timed
    out.  The suite runs in its own process group, killed before the folder is
    removed: on a timeout, killing cargo alone would leave a test binary, or an arc
    it started, writing into the home after it was cleaned up.
    """
    started = time.monotonic()
    try:
        home = Path(tempfile.mkdtemp(prefix="mutation-coverage-home-"))
    except OSError as exc:
        raise Harness(f"could not make a scratch home: {exc}") from exc
    try:
        seed_scratch_home(home)
        try:
            proc = subprocess.Popen(
                command,
                cwd=root,
                stdout=subprocess.PIPE,
                # Merge stderr into stdout so Cargo's `Running ...` / `Doc-tests`
                # banners stay interleaved with each test binary's `running` and
                # `test result:` lines in chronological order.
                stderr=subprocess.STDOUT,
                text=True,
                errors="replace",
                env=scratch_environment(home),
                start_new_session=True,
            )
        except OSError as exc:
            raise Harness(f"could not start {command[0]}: {exc}") from exc
        try:
            stdout, _ = proc.communicate(timeout=timeout)
            code = proc.returncode
            timed_out = False
        except subprocess.TimeoutExpired:
            _kill_group(proc)
            try:
                stdout, _ = proc.communicate(timeout=AFTER_KILL_SECONDS)
            except subprocess.TimeoutExpired as late:
                # A descendant that made its own process group outlives the
                # kill and can hold the pipe open; keep what arrived and stop.
                stdout = _as_text(late.stdout)
                if proc.stdout is not None:
                    proc.stdout.close()
                proc.wait()
            code = 124
            timed_out = True
        finally:
            # A test may leave a process behind even on a pass or a failure.
            _kill_group(proc)
        out = ANSI_ESCAPE.sub("", stdout or "")
    finally:
        remove_scratch_home(home)
    seconds = time.monotonic() - started
    compile_error = "could not compile" in out
    (
        is_nextest,
        n_passed,
        n_failed,
        _n_timed_out,
        n_ignored,
        n_names,
        n_target,
        n_sections,
        all_timed_out,
    ) = _parse_nextest_output(out)
    test_timed_out = False
    if is_nextest:
        passed, failed, ignored = n_passed, n_failed, n_ignored
        names = n_names
        failed_target, doctests, bin_tests = n_target, 0, 0
        sections = n_sections
        if not compile_error and code != 0 and all_timed_out:
            test_timed_out = True
    else:
        passed = sum(int(m.group(1)) for m in TEST_RESULT.finditer(out))
        failed = sum(int(m.group(2)) for m in TEST_RESULT.finditer(out))
        ignored = sum(int(m.group(3) or 0) for m in TEST_RESULT.finditer(out))
        names = FAILED_TEST.findall(out)
        if not names:
            m = FAILURE_LIST.search(out)
            if m:
                names = [n.strip() for n in m.group(1).splitlines()]
        failed_target, doctests, bin_tests = parse_target_summary(out)
        sections = failure_output(out)
    return SuiteRun(
        exit_code=code,
        passed=passed,
        failed=failed,
        failing_tests=names,
        compile_error=compile_error,
        timed_out=timed_out,
        seconds=seconds,
        probe_fired=PROBE_MESSAGE in out,
        failure_output=sections,
        ignored=ignored,
        failing_target=failed_target,
        doctests=doctests,
        bin_tests=bin_tests,
        test_timed_out=test_timed_out,
    )


# --------------------------------------------------------------------------- #
# The equivalents registry
# --------------------------------------------------------------------------- #


def load_equivalents(path: Path) -> dict[str, str]:
    """key -> the one-line reason it was ruled a non-defect."""
    rulings: dict[str, str] = {}
    if not path.exists():
        return rulings
    for lineno, raw in enumerate(path.read_text().splitlines(), 1):
        line = raw.strip()
        if not line or line.startswith("#"):
            continue
        parts = raw.split("\t")
        if len(parts) < 6:
            raise Harness(
                f"{path}:{lineno}: a ruling needs six tab-separated fields "
                f"(key, path, function, operator, date, reason); found {len(parts)}"
            )
        key = parts[0].strip()
        rulings[key] = f"{parts[4].strip()} — {parts[5].strip()}"
    return rulings


# --------------------------------------------------------------------------- #
# Diff scoping
# --------------------------------------------------------------------------- #


def git(root: Path, *args: str) -> str:
    proc = subprocess.run(
        ["git", *args], cwd=root, capture_output=True, text=True, check=False
    )
    if proc.returncode != 0:
        raise Harness(f"git {' '.join(args)} failed: {proc.stderr.strip()}")
    return proc.stdout


HUNK = re.compile(r"^@@ -\d+(?:,\d+)? \+(\d+)(?:,(\d+))? @@")


def merge_base(root: Path, base: str) -> str:
    """Where this branch left `base`, not where `base` is now.

    Diffing against the tip of the target branch attributes every commit that
    landed on it since the branch was cut to this branch — as DELETIONS, which
    produce no mutants, and as additions in files this branch never touched,
    which produce mutants for somebody else's code.  The first wastes the budget
    and the second reports a survivor against the wrong author.
    """
    proc = subprocess.run(
        ["git", "merge-base", base, "HEAD"],
        cwd=root,
        capture_output=True,
        text=True,
        check=False,
    )
    return proc.stdout.strip() if proc.returncode == 0 and proc.stdout.strip() else base


def diff_text(root: Path, base: str, paths: list[str] | None) -> str:
    """The unified-0 diff this check reads, from the branch point to the tree."""
    base = merge_base(root, base)
    # `--minimal`: on a large file git otherwise settles for a rough diff, which shows
    # lines nobody touched as removed and added again.
    # `--no-renames`: a renamed file otherwise shows no lines, so a test file renamed
    # into production would pass unread; `moved_lines` leaves out the rest.
    args = ["diff", "--unified=0", "--minimal", "--no-renames", "--no-color", base, "--", *(paths or ["src"])]
    return git(root, *args)


# What a line may gain or lose when the item it opens moves to another module: its
# visibility.  Its indentation counts, so a block wrapped in something new is not a move.
VISIBILITY = re.compile(r"^(\s*)pub(?:\([^)]*\))? ")

# The fewest lines with text on them that count as code moved, not as lines that
# happen to match.
MOVED_RUN = 5


def test_lines_at(root: Path, base: str, paths: set[str]) -> dict[str, set[int]]:
    """0-based lines of each of `paths` that were test code where the branch left `base`.

    Read from that commit's own tree, since the branch may have deleted the file or the
    `#[cfg(test)] mod name;` that declared it.
    """
    with tempfile.TemporaryDirectory() as tmp:
        archive = Path(tmp) / "src.tar"
        git(root, "archive", "--format=tar", "-o", str(archive), merge_base(root, base), "src")
        with tarfile.open(archive) as tar:
            tar.extractall(tmp, filter="data")
        result = {}
        for path in paths:
            lines = (Path(tmp) / path).read_text().splitlines(keepends=True)
            if is_test_file(Path(tmp), path):
                result[path] = set(range(len(lines)))
            else:
                result[path] = test_region(lines, masks_for(lines))
        return result


def moved_lines(root: Path, base: str) -> dict[str, set[int]]:
    """0-based line indices added since `base` that another file under `src/` lost.

    Splitting a large file moves thousands of lines and changes none of them, and
    every one is an added line in the diff.  Mutating them would ask whether old code
    is tested, not whether the change is, and would use up the time budget before the
    lines the branch did write.  So a run of added lines is left out when the same
    lines, in the same order, were removed from a different file.  Only visibility may
    differ, since a move between modules has to change it; an edited line inside moved
    code ends the run and is mutated.  Each removed line accounts for one added line,
    so a second copy is new code.  Lines that were test code do not count as moved:
    nothing has ever mutated them, so in production code they are new.
    """
    taken: list[tuple[str, int, str]] = []
    added: dict[str, list[tuple[int, str]]] = {}
    old = new = None
    at = was = 0
    in_header = True
    for line in diff_text(root, base, None).split("\n"):
        m = HUNK.match(line)
        if m:
            at = int(m.group(1)) - 1
            was = int(line.split()[1][1:].split(",")[0]) - 1
            in_header = False
            # Lines on either side of a hunk were not next to one another.
            taken.append(("", 0, ""))
        elif line.startswith("diff --git "):
            old = new = None
            in_header = True
        elif in_header and line.startswith("--- "):
            old = line[6:] if line.startswith("--- a/") and line.endswith(".rs") else None
        elif in_header and line.startswith("+++ "):
            new = line[6:] if line.startswith("+++ b/") and line.endswith(".rs") else None
        elif line.startswith("-") and old:
            taken.append((old, was, VISIBILITY.sub(r"\1", line[1:])))
            was += 1
        elif line.startswith("+") and new:
            added.setdefault(new, []).append((at, VISIBILITY.sub(r"\1", line[1:])))
            at += 1

    if not added or not any(path for path, _, _ in taken):
        return {}
    tests = test_lines_at(root, base, {path for path, _, _ in taken if path})
    removed = [
        ("", "") if n in tests.get(path, ()) else (path, text) for path, n, text in taken
    ]

    places: dict[str, list[int]] = {}
    for j, (path, text) in enumerate(removed):
        if path and text.strip():
            places.setdefault(text, []).append(j)
    used: set[int] = set()
    result: dict[str, set[int]] = {}
    for path, lines in added.items():
        i = 0
        while i < len(lines):
            best, best_at = 0, 0
            for j in places.get(lines[i][1], []):
                n = 0
                while (
                    i + n < len(lines)
                    and j + n < len(removed)
                    and lines[i + n][0] == lines[i][0] + n
                    and removed[j + n] == (removed[j][0], lines[i + n][1])
                    and removed[j][0] != path
                    and j + n not in used
                ):
                    n += 1
                if n > best:
                    best, best_at = n, j
            if sum(1 for _, text in lines[i : i + best] if text.strip()) >= MOVED_RUN:
                result.setdefault(path, set()).update(n for n, _ in lines[i : i + best])
                used.update(range(best_at, best_at + best))
                i += best
            else:
                i += 1
    return result


def deleted_line_count(root: Path, base: str, paths: list[str] | None) -> int:
    """Lines this diff REMOVED from `src/**/*.rs`, which nothing here can mutate.

    Counted so the report can say so.  Without it a diff that only takes code away
    prints the same clean sweep as a diff with nothing wrong in it, and those are
    different facts.
    """
    total = 0
    current: str | None = None
    for line in diff_text(root, base, paths).splitlines():
        if line.startswith("--- a/"):
            current = line[6:]
            continue
        if line.startswith("--- /dev/null") or line.startswith("+++"):
            if line.startswith("--- /dev/null"):
                current = None
            continue
        if (
            line.startswith("-")
            and current
            and current.startswith("src/")
            and current.endswith(".rs")
        ):
            total += 1
    return total


def changed_lines(root: Path, base: str, paths: list[str] | None) -> dict[str, set[int]]:
    """0-based line indices added or modified in `src/**/*.rs` since `base`.

    Deleted lines are not represented: there is nothing left to mutate.  That is a
    real hole, and `deleted_line_count` counts them so `report()` names it — a
    diff that only DELETES a guard is invisible here, and the check that catches
    that one is code review.
    """
    diff = diff_text(root, base, paths)
    result: dict[str, set[int]] = {}
    current: str | None = None
    for line in diff.splitlines():
        if line.startswith("+++ b/"):
            candidate = line[6:]
            current = candidate if candidate.endswith(".rs") else None
            continue
        if line.startswith("+++ /dev/null"):
            current = None
            continue
        m = HUNK.match(line)
        if m and current:
            start = int(m.group(1))
            count = int(m.group(2) or 1)
            if count == 0:
                continue
            result.setdefault(current, set()).update(range(start - 1, start - 1 + count))
    return {p: v for p, v in result.items() if p.startswith("src/") and v}


def declared_features(root: Path) -> set[str]:
    """Feature names the crate actually declares, read from `Cargo.toml`.

    Passing cargo a feature that does not exist is a hard error, so a name picked
    out of a `cfg` attribute is checked against this before it is used.  A plain
    scan of the `[features]` table rather than a TOML parse: `tomllib` is 3.11+,
    and this file otherwise runs on any Python 3 a CI runner ships.
    """
    manifest = root / "Cargo.toml"
    if not manifest.exists():
        return set()
    names: set[str] = set()
    in_features = False
    for raw in manifest.read_text().splitlines():
        line = raw.strip()
        if line.startswith("["):
            in_features = line == "[features]"
            continue
        if in_features and "=" in line and not line.startswith("#"):
            names.add(line.split("=", 1)[0].strip())
    return names


def features_for(root: Path, changed: dict[str, set[int]]) -> tuple[list[str], list[str]]:
    """Cargo features the changed lines need in order to be COMPILED at all.

    Without this the gate has a blind spot of exactly the shape it exists to
    catch.  Code behind an off-by-default feature is not compiled by the default
    test command, so every mutation in it survives for a reason that has nothing
    to do with the tests, and a report full of false survivors is one nobody
    reads.  CI runs the suite twice for the same reason.

    Two sources.  `src/mcp/` is a whole module gated at its declaration in
    `lib.rs`, where nothing inside the module says so.  Everything else is found
    by reading the `cfg` attribute of the item each changed line sits in — which
    is how `NOMINATIONS_MIN_VERSION` in `src/finetype_cli.rs`, a lone
    `#[cfg(feature = "mcp")]` item in an otherwise unconditional file, gets its
    feature turned on.

    Returns the cargo arguments and any feature names the crate does not declare,
    which are reported rather than passed (cargo errors on an unknown feature).
    """
    wanted: set[str] = set()
    if any(p.startswith("src/mcp/") for p in changed):
        wanted.add("mcp")
    for path, line_numbers in changed.items():
        source_path = root / path
        if not source_path.exists():
            continue
        lines = source_path.read_text().splitlines(keepends=True)
        regions = cfg_regions(lines, masks_for(lines))
        for i in line_numbers:
            for condition in regions.get(i, ()):
                if condition.startswith("feature:"):
                    wanted.add(condition.split(":", 1)[1])
    declared = declared_features(root)
    unknown = sorted(wanted - declared)
    usable = sorted(wanted & declared)
    return (["--features", ",".join(usable)] if usable else [], unknown)


# --------------------------------------------------------------------------- #
# Selection under a budget
# --------------------------------------------------------------------------- #


UNCOMMITTED = "0" * 40


def line_ages(
    root: Path, base: str, changed: dict[str, set[int]]
) -> dict[str, dict[int, int]]:
    """How new each changed line is: 0 uncommitted, 1 the newest branch commit, ...

    Read from `git blame` of the working tree, ranked by the branch's commits in
    `git rev-list` order.  A line blamed to no branch commit gets no age and sorts
    with the oldest.  Where blame cannot answer (no history, a file git does not
    track) the file gets no ages, and its candidates run after every dated one;
    when nothing can be dated the whole list is plain round-robin.  The ordering
    is a preference, and a failure to compute it is not a reason to refuse the run.
    """
    try:
        commits = git(root, "rev-list", "--topo-order", f"{merge_base(root, base)}..HEAD").split()
    except Harness:
        return {}
    rank = {sha: i + 1 for i, sha in enumerate(commits)}
    rank[UNCOMMITTED] = 0
    ages: dict[str, dict[int, int]] = {}
    for path, lines in changed.items():
        ranges: list[str] = []
        for first, last in _runs(sorted(lines)):
            ranges += ["-L", f"{first + 1},{last + 1}"]
        try:
            out = git(root, "blame", "--porcelain", *ranges, "--", path)
        except Harness:
            continue
        found: dict[int, int] = {}
        for raw in out.splitlines():
            m = BLAME_HEADER.match(raw)
            if m and m.group(1) in rank:
                found[int(m.group(2)) - 1] = rank[m.group(1)]
        ages[path] = found
    return ages


BLAME_HEADER = re.compile(r"^([0-9a-f]{40}) \d+ (\d+)(?: \d+)?$")


def _runs(lines: list[int]) -> list[tuple[int, int]]:
    """Sorted line numbers folded into inclusive (first, last) runs."""
    runs: list[tuple[int, int]] = []
    for n in lines:
        if runs and n == runs[-1][1] + 1:
            runs[-1] = (runs[-1][0], n)
        else:
            runs.append((n, n))
    return runs


def prioritise(
    mutants: list[Mutant], ages: dict[str, dict[int, int]] | None = None
) -> list[Mutant]:
    """Newest change first, then round-robin across (file, function).

    The budget reaches a handful of candidates in CI, so what runs first is what
    gets checked.  A fix pushed in a review round is the line least likely to
    have a test behind it, and it often lands low in a function the branch had
    already changed; plain round-robin then puts it behind that function's
    earlier candidates and the budget runs out first.  So candidates are grouped
    by the age of the newest line in their span (uncommitted, then the branch's
    newest commit, and so on; a whole-body replacement by its signature line)
    and each group is run before the next.

    Within a group, round-robin: straight source order spends the whole budget
    at the top of the first file, and a diff touching twenty functions should
    mutate all twenty once before it mutates any of them twice.
    """
    ages = ages or {}
    oldest = 1 + max((a for f in ages.values() for a in f.values()), default=0)

    def age(m: Mutant) -> int:
        known = ages.get(m.path, {})
        # The whole-body replacement spans every line of its function, so dating
        # it by its newest line would put it ahead of the fix it contains.  It is
        # dated by its signature.
        last = m.start if m.operator == "FN_BODY_DEFAULT" else m.end
        return min((known[n] for n in range(m.start, last + 1) if n in known), default=oldest)

    by_age: dict[int, list[Mutant]] = {}
    for m in mutants:
        by_age.setdefault(age(m), []).append(m)
    return [m for a in sorted(by_age) for m in _round_robin(by_age[a])]


def _round_robin(mutants: list[Mutant]) -> list[Mutant]:
    buckets: dict[tuple[str, str], list[Mutant]] = {}
    for m in mutants:
        buckets.setdefault((m.path, m.function), []).append(m)
    for group in buckets.values():
        group.sort(key=lambda m: (m.start, m.operator))
    order = sorted(buckets)
    out: list[Mutant] = []
    depth = 0
    while True:
        added = False
        for name in order:
            group = buckets[name]
            if depth < len(group):
                out.append(group[depth])
                added = True
        if not added:
            return out
        depth += 1


# --------------------------------------------------------------------------- #
# Staged target discovery and execution
# --------------------------------------------------------------------------- #


@dataclass
class PackageLayout:
    name: str
    rel_root: str  # POSIX path relative to repo root, "" for the root package
    has_lib: bool
    has_enabled_bin: bool
    has_test_examples: bool
    integration_tests: list[tuple[str, str]]  # sorted (target_name, rel_src_path)
    lib_tests: set[str] = field(default_factory=set)
    # For a target whose root file declares other test files as modules: the names of
    # those modules. A target of one file is not in it.
    test_modules: dict[str, list[str]] = field(default_factory=dict)

    def single_file_tests(self) -> list[str]:
        return [name for name, _ in self.integration_tests if name not in self.test_modules]

    def grouped_tests(self) -> list[str]:
        return [name for name, _ in self.integration_tests if name in self.test_modules]

    def test_names(self) -> set[str]:
        return {name for name, _ in self.integration_tests}

    def test_name_for_src(self, src_path: str) -> str | None:
        norm = src_path.replace("\\", "/")
        for name, rel in self.integration_tests:
            if rel == norm or rel.endswith("/" + norm):
                return name
        return None


@dataclass
class WorkspaceLayout:
    packages: list[PackageLayout]
    changed_tests: set[str]
    has_doctests: bool
    has_bin_tests: bool

    def package_for(self, path: str) -> PackageLayout | None:
        norm = path.replace("\\", "/")
        matches = [
            pkg
            for pkg in self.packages
            if not pkg.rel_root or norm.startswith(pkg.rel_root + "/")
        ]
        if not matches:
            return None
        return max(matches, key=lambda pkg: len(pkg.rel_root))


# `mod name;`, and the file a `#[path = "..."]` among its attributes names.
MOD_DECLARATION = re.compile(
    r'^[ \t]*(?:#\[(?:path\s*=\s*"(?P<path>[^"]+)"|[^\n]*?)\]\s*)*'
    r"(?:pub(?:\([^)]*\))?[ \t]+)?mod[ \t]+(?P<name>[A-Za-z_]\w*)[ \t]*;",
    re.M,
)


def test_files_declared_in(root: Path, rel_src: str) -> dict[str, str]:
    """`{module: repo-relative path}` for each test file the target root `rel_src`
    declares with `mod name;`: `name.rs` beside it, or the file its `#[path]` names.
    A helper folder (`name/mod.rs`) holds no tests of its own, so it is not one."""
    source = root / rel_src
    try:
        text = source.read_text(encoding="utf-8")
    except OSError as err:
        raise Harness(f"cannot read the test target {rel_src}: {err}") from err
    beside = PurePosixPath(rel_src).parent
    files = {
        m["name"]: posixpath.normpath((beside / (m["path"] or f"{m['name']}.rs")).as_posix())
        for m in MOD_DECLARATION.finditer(text)
    }
    return {name: path for name, path in files.items() if (root / path).is_file()}


def _enabled_features_for(pkg_features: dict[str, list[str]], feature_args: list[str]) -> set[str]:
    requested: set[str] = set()
    for i, arg in enumerate(feature_args):
        if arg == "--features" and i + 1 < len(feature_args):
            requested.update(f.strip() for f in feature_args[i + 1].split(",") if f.strip())
    enabled: set[str] = set()
    queue = list(pkg_features.get("default", [])) + [f for f in requested if f in pkg_features]
    while queue:
        feat = queue.pop()
        if feat in enabled or feat.startswith("dep:") or "/" in feat:
            continue
        enabled.add(feat)
        if feat in pkg_features:
            queue.extend(pkg_features[feat])
    return enabled


def _changed_files(root: Path, base: str) -> set[str]:
    """Files modified since `merge_base(root, base)` plus untracked files."""
    files: set[str] = set()
    try:
        mb = merge_base(root, base)
        out = git(root, "diff", "--name-only", mb)
        files.update(line.strip().replace("\\", "/") for line in out.splitlines() if line.strip())
    except Harness:
        pass
    try:
        untracked = git(root, "ls-files", "--others", "--exclude-standard")
        files.update(
            line.strip().replace("\\", "/") for line in untracked.splitlines() if line.strip()
        )
    except Harness:
        pass
    return files


def _list_lib_tests(root: Path, pkg_name: str, feature_args: list[str]) -> set[str]:
    """Unit test names in `pkg_name`'s `--lib` target, read after baseline built it."""
    cmd = ["cargo", "test", "-p", pkg_name, "--lib", *feature_args, "--", "--list"]
    env = dict(os.environ)
    env.setdefault("CARGO_INCREMENTAL", "1")
    proc = subprocess.run(cmd, cwd=root, env=env, capture_output=True, text=True, check=False)
    if proc.returncode != 0:
        return set()
    tests: set[str] = set()
    for line in proc.stdout.splitlines():
        if line.endswith(": test"):
            tests.add(line[: -len(": test")].strip())
    return tests


def _has_bin_tests(root: Path, pkg_name: str, feature_args: list[str]) -> bool:
    """True when `pkg_name`'s `--bins` target has at least one unit test."""
    cmd = ["cargo", "test", "-p", pkg_name, "--bins", *feature_args, "--", "--list"]
    env = dict(os.environ)
    env.setdefault("CARGO_INCREMENTAL", "1")
    proc = subprocess.run(cmd, cwd=root, env=env, capture_output=True, text=True, check=False)
    if proc.returncode != 0:
        return False
    return any(line.endswith(": test") for line in proc.stdout.splitlines())


def discover_workspace_layout(
    root: Path,
    base: str,
    feature_args: list[str],
    baseline: SuiteRun,
    mutated_paths: set[str],
    use_nextest: bool = False,
) -> WorkspaceLayout | None:
    """Inspect Cargo targets and unit-test names so mutants can run in stages.

    Returns None if `cargo metadata` cannot be read, in which case the loop falls
    back to running the full workspace command for every mutant.
    """
    proc = subprocess.run(
        ["cargo", "metadata", "--no-deps", "--format-version", "1"],
        cwd=root,
        capture_output=True,
        text=True,
        check=False,
    )
    if proc.returncode != 0:
        return None
    try:
        meta = json.loads(proc.stdout)
    except json.JSONDecodeError:
        return None

    root_resolved = root.resolve()
    members = set(meta.get("workspace_members", []))
    packages: list[PackageLayout] = []
    for pkg in meta.get("packages", []):
        if members and pkg.get("id") not in members:
            continue
        manifest_dir = Path(pkg["manifest_path"]).resolve().parent
        try:
            rel_dir = manifest_dir.relative_to(root_resolved).as_posix()
        except ValueError:
            continue
        if rel_dir == ".":
            rel_dir = ""
        enabled = _enabled_features_for(pkg.get("features", {}), feature_args)
        has_lib = False
        has_enabled_bin = False
        has_test_examples = False
        integration: list[tuple[str, str]] = []
        for target in pkg.get("targets", []):
            kinds = set(target.get("kind", []))
            req = set(target.get("required-features", []))
            target_enabled = req <= enabled
            if "lib" in kinds:
                has_lib = True
            if "bin" in kinds and target_enabled:
                has_enabled_bin = True
            if "example" in kinds and target.get("test") and target_enabled:
                has_test_examples = True
            if "test" in kinds and target_enabled:
                try:
                    rel_src = Path(target["src_path"]).resolve().relative_to(root_resolved).as_posix()
                except ValueError:
                    rel_src = target["src_path"]
                integration.append((target["name"], rel_src))
        integration.sort(key=lambda pair: pair[0])
        packages.append(
            PackageLayout(
                name=pkg["name"],
                rel_root=rel_dir,
                has_lib=has_lib,
                has_enabled_bin=has_enabled_bin,
                has_test_examples=has_test_examples,
                integration_tests=integration,
            )
        )
    if not packages:
        return None

    changed = _changed_files(root, base)
    # Targets of one file and modules of grouped targets alike, by name.
    changed_tests: set[str] = set()
    for pkg in packages:
        for name, rel_src in pkg.integration_tests:
            declared = test_files_declared_in(root, rel_src)
            if declared:
                pkg.test_modules[name] = sorted(declared)
                changed_tests.update(m for m, path in declared.items() if path in changed)
            elif rel_src in changed:
                changed_tests.add(name)

    has_bin_tests = baseline.bin_tests > 0
    if not has_bin_tests and use_nextest:
        has_bin_tests = any(
            _has_bin_tests(root, pkg.name, feature_args)
            for pkg in packages
            if pkg.has_enabled_bin
        )

    layout = WorkspaceLayout(
        packages=packages,
        changed_tests=changed_tests,
        has_doctests=baseline.doctests > 0,
        has_bin_tests=has_bin_tests,
    )
    touched_pkgs = {
        pkg.name
        for path in mutated_paths
        for pkg in (layout.package_for(path),)
        if pkg is not None and pkg.has_lib
    }
    for pkg in packages:
        if pkg.name in touched_pkgs:
            pkg.lib_tests = _list_lib_tests(root, pkg.name, feature_args)
    return layout


def module_prefixes_for(path: str, pkg_rel_root: str = "") -> list[str]:
    """Candidate Rust module prefixes for a file under `src/`, narrowest first.

    `src/lake/store.rs` -> `["lake::store::", "lake::"]`; `src/record.rs` ->
    `["record::"]`; `src/lib.rs` and `src/main.rs` -> `[]`.
    """
    norm = path.replace("\\", "/")
    if pkg_rel_root and norm.startswith(pkg_rel_root + "/"):
        norm = norm[len(pkg_rel_root) + 1 :]
    if not norm.startswith("src/") or not norm.endswith(".rs"):
        return []
    inner = norm[4:-3]
    if inner in ("lib", "main", "build"):
        return []
    parts = inner.split("/")
    if parts and parts[-1] == "mod":
        parts.pop()
    if not parts:
        return []
    return ["::".join(parts[:k]) + "::" for k in range(len(parts), 0, -1)]


def matching_module_prefixes(path: str, pkg: PackageLayout) -> list[str]:
    """Module prefixes for `path` that match unit tests in `pkg`, strictly widening."""
    if not pkg.lib_tests:
        return []
    out: list[str] = []
    prev_count = 0
    for prefix in module_prefixes_for(path, pkg.rel_root):
        count = sum(1 for name in pkg.lib_tests if prefix in name)
        if count > prev_count:
            out.append(prefix)
            prev_count = count
    return out


def _path_match_tokens(path: str, pkg_rel_root: str) -> tuple[set[str], set[str]]:
    """Return `(whole_word_tokens, substring_tokens)` for matching `tests/*.rs` names."""
    norm = path.replace("\\", "/")
    if pkg_rel_root and norm.startswith(pkg_rel_root + "/"):
        norm = norm[len(pkg_rel_root) + 1 :]
    if norm.startswith("src/"):
        norm = norm[4:]
    if norm.endswith(".rs"):
        norm = norm[:-3]
    parts = [p for p in norm.split("/") if p and p not in GENERIC_PATH_TOKENS]
    words: set[str] = set()
    substrings: set[str] = set()
    for part in parts:
        words.add(part)
        if len(part) >= 4:
            substrings.add(part)
        for tok in part.split("_"):
            if not tok or tok in GENERIC_PATH_TOKENS:
                continue
            if len(tok) >= 3:
                words.add(tok)
            if len(tok) >= 4:
                substrings.add(tok)
    return words, substrings


def _test_matches_path(target_name: str, words: set[str], substrings: set[str]) -> bool:
    name_words = set(target_name.split("_"))
    if target_name in words or (name_words & words):
        return True
    return any(sub in target_name for sub in substrings)


def matching_integration_tests(
    path: str, pkg: PackageLayout, changed_tests: set[str]
) -> list[str]:
    """Integration test files likely to exercise `path`, highest-signal first:
    the names of targets of one file, and of modules of grouped targets.

    Order: branch-changed tests matching `path`'s name, other branch-changed
    tests in `pkg`, then unchanged tests matching `path`'s name (capped).
    """
    words, substrings = _path_match_tokens(path, pkg.rel_root)
    all_names = sorted({*pkg.single_file_tests(), *(m for ms in pkg.test_modules.values() for m in ms)})
    changed_matching = [
        n for n in all_names if n in changed_tests and _test_matches_path(n, words, substrings)
    ]
    changed_other = [n for n in all_names if n in changed_tests and n not in changed_matching]
    matched_other = [
        n
        for n in all_names
        if n not in changed_tests and _test_matches_path(n, words, substrings)
    ][:MAX_NAME_MATCHED_TESTS]
    return changed_matching + changed_other + matched_other


def _chunks(items: list[str], size: int) -> list[list[str]]:
    return [items[i : i + size] for i in range(0, len(items), size)]


# (kind, target_name, test_name): kind is "lib" or "test".
Killer = tuple[str, str, str]


def _failed_test_target_name(run: SuiteRun, pkg: PackageLayout) -> str:
    if not run.failing_target:
        return ""
    kind, ref = run.failing_target
    if kind == "test":
        return pkg.test_name_for_src(ref) or ""
    if kind == "test-name":
        return ref
    return ""


def _killer_from_run(
    run: SuiteRun, stage_kind: str, stage_target: str, pkg: PackageLayout
) -> Killer | None:
    if run.timed_out or run.compile_error or run.exit_code == 0:
        return None
    test_name = run.failing_tests[0] if run.failing_tests else ""
    if stage_kind == "lib":
        return ("lib", "", test_name) if test_name in pkg.lib_tests else None
    if stage_kind == "test":
        target = stage_target or _failed_test_target_name(run, pkg)
        return ("test", target, test_name) if target else None
    return None


def resolve_runner(choice: str) -> str:
    """Resolve `--runner` (`auto`, `nextest`, `cargo-test`) to the active runner."""
    if choice == "cargo-test":
        return "cargo-test"
    has_nextest = shutil.which("cargo-nextest") is not None
    if choice == "nextest":
        if not has_nextest:
            raise Harness("`--runner nextest` was requested, but `cargo-nextest` is not on PATH")
        return "nextest"
    return "nextest" if has_nextest else "cargo-test"


def parse_shard(spec: str) -> tuple[int, int]:
    """Parse a 1-indexed shard spec like `1/3` into `(index, total)`."""
    m = re.fullmatch(r"(\d+)/(\d+)", spec.strip())
    if not m:
        raise ValueError(f"invalid --shard {spec!r}: expected K/N such as 1/3")
    index, total = int(m.group(1)), int(m.group(2))
    if total < 1 or index < 1 or index > total:
        raise ValueError(f"invalid --shard {spec!r}: require 1 <= K <= N")
    return index, total


def select_shard(mutants: list[Mutant], shard_index: int, shard_total: int) -> list[Mutant]:
    """Round-robin slice of prioritised mutants for shard `shard_index` of `shard_total`."""
    return mutants[shard_index - 1 :: shard_total]


def run_baseline(
    root: Path,
    feature_args: list[str],
    timeout: int | float,
    use_nextest: bool,
    partition: tuple[int, int] | None = None,
) -> tuple[SuiteRun, list[str]]:
    """Run the unmutated baseline suite and return `(SuiteRun, display_command)`."""
    if not use_nextest:
        command = ["cargo", "test", "--workspace", *feature_args]
        return run_suite(root, command, timeout), command

    nextest_cmd = [
        "cargo",
        "nextest",
        "run",
        "--workspace",
        *feature_args,
        *NEXTEST_FLAGS,
        "--no-fail-fast",
        "--no-tests",
        "pass",
    ]
    if partition is not None:
        nextest_cmd.extend(["--partition", f"count:{partition[0]}/{partition[1]}"])
    display_cmd = ["cargo", "nextest", "run", "--workspace", *feature_args]
    if partition is not None:
        display_cmd.extend(["--partition", f"count:{partition[0]}/{partition[1]}"])

    started = time.monotonic()
    first = run_suite(root, nextest_cmd, timeout)
    if first.timed_out or first.compile_error or first.exit_code != 0:
        return first, display_cmd

    remaining = timeout - (time.monotonic() - started)
    if remaining <= 0:
        first.timed_out = True
        first.exit_code = 124
        return first, display_cmd
    doc = run_suite(root, ["cargo", "test", "--workspace", *feature_args, "--doc"], remaining)
    merged = SuiteRun(
        exit_code=doc.exit_code,
        passed=first.passed + doc.passed,
        failed=first.failed + doc.failed,
        failing_tests=doc.failing_tests,
        compile_error=doc.compile_error,
        timed_out=doc.timed_out,
        seconds=first.seconds + doc.seconds,
        probe_fired=first.probe_fired or doc.probe_fired,
        failure_output=doc.failure_output,
        ignored=first.ignored + doc.ignored,
        failing_target=doc.failing_target,
        doctests=doc.doctests,
        bin_tests=first.bin_tests,
    )
    return merged, display_cmd


def run_staged(
    root: Path,
    layout: WorkspaceLayout,
    feature_args: list[str],
    full_command: list[str],
    mutant: Mutant,
    killers: dict[tuple[str, str], Killer],
    timeout: int | float,
    use_nextest: bool = False,
) -> tuple[SuiteRun, str]:
    """Run the test suite in stages from cheapest to widest, stopping on any failure.

    Returns `(SuiteRun, stage_label)`.  A mutant is declared green (`exit_code == 0`)
    only after every test target covered by `cargo test --workspace` has passed.
    """
    pkg = layout.package_for(mutant.path)
    if pkg is None:
        return run_suite(root, full_command, timeout), "workspace"

    started = time.monotonic()
    if use_nextest:
        pkg_base = [
            "cargo",
            "nextest",
            "run",
            "-p",
            pkg.name,
            *feature_args,
            *NEXTEST_FLAGS,
            "--fail-fast",
            "--no-tests",
            "pass",
        ]
    else:
        pkg_base = ["cargo", "test", "-p", pkg.name, *feature_args]
    doc_base = ["cargo", "test", "-p", pkg.name, *feature_args]
    bins_fresh = not pkg.has_enabled_bin
    ran_tests: set[str] = set()
    total_passed = 0
    total_ignored = 0

    def remaining_timeout() -> float:
        return timeout - (time.monotonic() - started)

    def timed_out_run() -> SuiteRun:
        return SuiteRun(
            exit_code=124,
            passed=total_passed,
            failed=0,
            failing_tests=[],
            compile_error=False,
            timed_out=True,
            seconds=time.monotonic() - started,
            ignored=total_ignored,
        )

    def exec_stage(cmd: list[str]) -> SuiteRun:
        rem = remaining_timeout()
        if rem <= 0:
            return timed_out_run()
        return run_suite(root, cmd, rem)

    def finish_failure(run: SuiteRun, label: str, stage_kind: str = "", stage_target: str = "") -> tuple[SuiteRun, str]:
        killer = _killer_from_run(run, stage_kind, stage_target, pkg)
        if killer is not None:
            killers[(mutant.path, mutant.function)] = killer
            killers[(mutant.path, "")] = killer
        run.seconds = time.monotonic() - started
        return run, label

    def ensure_bins_fresh() -> tuple[SuiteRun, str] | None:
        nonlocal bins_fresh
        if bins_fresh:
            return None
        run = exec_stage(["cargo", "build", "-p", pkg.name, "--bins", *feature_args])
        if run.timed_out or run.compile_error or run.exit_code != 0:
            return finish_failure(run, "build:bins")
        bins_fresh = True
        return None

    def run_test_batches(
        names: list[str], batch_size: int, harness_args: list[str] | None = None
    ) -> tuple[SuiteRun, str] | None:
        nonlocal bins_fresh, total_passed, total_ignored
        for batch in _chunks(names, batch_size):
            cmd = [*pkg_base]
            for t in batch:
                cmd.extend(["--test", t])
            if harness_args:
                cmd.extend(["--", *harness_args])
            run = exec_stage(cmd)
            bins_fresh = True
            if run.timed_out or run.compile_error or run.exit_code != 0:
                single = batch[0] if len(batch) == 1 else ""
                failed_name = single or _failed_test_target_name(run, pkg)
                label = (
                    f"test:{failed_name}"
                    if failed_name
                    else f"test:{batch[0]}+{len(batch) - 1}"
                )
                return finish_failure(run, label, "test", single)
            ran_tests.update(batch)
            total_passed += run.passed
            total_ignored += run.ignored
        return None

    # Stage 0: remember what killed an earlier mutant in the same function or file.
    # For a remembered integration test target, run only its exact killing test here
    # so a slow multi-test integration binary does not run ahead of cheap module unit
    # tests; the whole target is promoted to the front of Stage 2 if exact misses.
    remembered = killers.get((mutant.path, mutant.function)) or killers.get((mutant.path, ""))
    remembered_test_target: str | None = None
    if remembered is not None:
        r_kind, r_target, r_test = remembered
        if r_kind == "test" and r_target in pkg.test_names():
            remembered_test_target = r_target
            if r_test:
                run = exec_stage([*pkg_base, "--test", r_target, "--", r_test, "--exact"])
                bins_fresh = True
                if run.timed_out or run.compile_error or run.exit_code != 0:
                    return finish_failure(run, f"test:{r_target}", "test", r_target)
        elif r_kind == "lib" and pkg.has_lib and r_test and r_test in pkg.lib_tests:
            failed = ensure_bins_fresh()
            if failed is not None:
                return failed
            run = exec_stage([*pkg_base, "--lib", "--", r_test, "--exact"])
            if run.timed_out or run.compile_error or run.exit_code != 0:
                return finish_failure(run, f"lib:{r_test}", "lib", "")

    # Stage 1: unit tests in the mutated module (narrowest prefix first).
    outer_lib_prefix: str | None = None
    if pkg.has_lib:
        prefixes = matching_module_prefixes(mutant.path, pkg)
        if prefixes:
            failed = ensure_bins_fresh()
            if failed is not None:
                return failed
            prev_prefix: str | None = None
            for prefix in prefixes:
                lib_args = [prefix, "--skip", prev_prefix] if prev_prefix else [prefix]
                run = exec_stage([*pkg_base, "--lib", "--", *lib_args])
                if run.timed_out or run.compile_error or run.exit_code != 0:
                    return finish_failure(run, f"lib:{prefix}", "lib", "")
                total_passed += run.passed
                total_ignored += run.ignored
                prev_prefix = prefix
            outer_lib_prefix = prev_prefix

    # Stage 2: integration tests changed on this branch or matching the mutated file
    # (with any remembered integration target promoted to the front).
    targeted = [
        t for t in matching_integration_tests(mutant.path, pkg, layout.changed_tests) if t not in ran_tests
    ]
    if remembered_test_target in pkg.test_modules:
        # A grouped target holds most of the suite, so promote only the killer's file.
        remembered_test_target = remembered[2].split("::", 1)[0]
        if not any(remembered_test_target in ms for ms in pkg.test_modules.values()):
            remembered_test_target = None
    if remembered_test_target is not None and remembered_test_target not in ran_tests:
        targeted = [remembered_test_target, *[t for t in targeted if t != remembered_test_target]]
    single = set(pkg.single_file_tests())
    failed = run_test_batches([t for t in targeted if t in single], TARGETED_BATCH_SIZE)
    if failed is not None:
        return failed
    # Every grouped target takes the same filters here and `--skip`s them in stage 4, so
    # the two runs split the tests between them whatever else a filter happens to match.
    grouped = pkg.grouped_tests()
    module_filters = [f"{t}::" for t in targeted if t not in single]
    if grouped and module_filters:
        failed = run_test_batches(grouped, len(grouped), module_filters)
        if failed is not None:
            return failed

    # Stage 3: remaining `--lib` unit tests (and bin unit tests, if baseline had any).
    need_rest_lib = pkg.has_lib and (
        outer_lib_prefix is None
        or not pkg.lib_tests
        or any(outer_lib_prefix not in name for name in pkg.lib_tests)
    )
    if need_rest_lib:
        failed = ensure_bins_fresh()
        if failed is not None:
            return failed
        lib_cmd = [*pkg_base, "--lib"]
        if outer_lib_prefix is not None:
            lib_cmd.extend(["--", "--skip", outer_lib_prefix])
        run = exec_stage(lib_cmd)
        if run.timed_out or run.compile_error or run.exit_code != 0:
            return finish_failure(run, "lib:rest" if outer_lib_prefix else "lib", "lib", "")
        total_passed += run.passed
        total_ignored += run.ignored

    if pkg.has_enabled_bin and layout.has_bin_tests:
        failed = ensure_bins_fresh()
        if failed is not None:
            return failed
        run = exec_stage([*pkg_base, "--bins"])
        if run.timed_out or run.compile_error or run.exit_code != 0:
            return finish_failure(run, "bins")
        total_passed += run.passed
        total_ignored += run.ignored

    # Stage 4: all remaining integration tests in batches.
    if grouped:
        skips = [arg for f in module_filters for arg in ("--skip", f)]
        failed = run_test_batches(grouped, len(grouped), skips)
        if failed is not None:
            return failed
    remaining = [t for t in pkg.single_file_tests() if t not in ran_tests]
    failed = run_test_batches(remaining, TEST_BATCH_SIZE)
    if failed is not None:
        return failed

    # Stage 5: doctests, tested examples, and any other workspace packages.
    if layout.has_doctests and pkg.has_lib:
        run = exec_stage([*doc_base, "--doc"])
        if run.timed_out or run.compile_error or run.exit_code != 0:
            return finish_failure(run, "doc")
        total_passed += run.passed
        total_ignored += run.ignored

    if pkg.has_test_examples:
        run = exec_stage([*pkg_base, "--examples"])
        if run.timed_out or run.compile_error or run.exit_code != 0:
            return finish_failure(run, "examples")
        total_passed += run.passed
        total_ignored += run.ignored

    if len(layout.packages) > 1:
        other_cmd = (
            [
                "cargo",
                "nextest",
                "run",
                "--workspace",
                "--exclude",
                pkg.name,
                *feature_args,
                *NEXTEST_FLAGS,
                "--fail-fast",
                "--no-tests",
                "pass",
            ]
            if use_nextest
            else ["cargo", "test", "--workspace", "--exclude", pkg.name, *feature_args]
        )
        run = exec_stage(other_cmd)
        if run.timed_out or run.compile_error or run.exit_code != 0:
            return finish_failure(run, "workspace:other")
        total_passed += run.passed
        total_ignored += run.ignored
        if use_nextest and layout.has_doctests:
            run = exec_stage(
                ["cargo", "test", "--workspace", "--exclude", pkg.name, *feature_args, "--doc"]
            )
            if run.timed_out or run.compile_error or run.exit_code != 0:
                return finish_failure(run, "workspace:other:doc")
            total_passed += run.passed
            total_ignored += run.ignored

    return (
        SuiteRun(
            exit_code=0,
            passed=total_passed,
            failed=0,
            failing_tests=[],
            compile_error=False,
            timed_out=False,
            seconds=time.monotonic() - started,
            ignored=total_ignored,
        ),
        "full",
    )


# --------------------------------------------------------------------------- #
# The run
# --------------------------------------------------------------------------- #


def kill_cause(run: SuiteRun) -> str:
    """What ended a run classify reads as KILLED: a test, the compiler or the
    timeout.  Only a test's kill says the suite holds the line; the report counts
    the three apart so a green earned by the type checker is not read as one
    earned by tests."""
    if run.timed_out or run.test_timed_out:
        return "timeout"
    if run.compile_error:
        return "compiler"
    return "test"


def classify(run: SuiteRun, operator: str = "") -> tuple[str, str]:
    if run.timed_out or run.test_timed_out:
        return "KILLED", "the suite timed out"
    if run.compile_error:
        if operator in SET_ASIDE_WHEN_REFUSED:
            return "SET ASIDE", "rejected by the compiler"
        return "KILLED", "rejected by the compiler"
    if run.exit_code != 0:
        names = ", ".join(run.failing_tests[:4]) or "unnamed"
        more = f" (+{len(run.failing_tests) - 4} more)" if len(run.failing_tests) > 4 else ""
        return "KILLED", f"{names}{more}"
    return "SURVIVED", f"{run.passed} passed, nothing reddened"


def evaluate(
    tree: Tree,
    mutants: list[Mutant],
    command: list[str],
    timeout: int | float,
    budget: float,
    max_mutants: int,
    verbose: bool,
    layout: WorkspaceLayout | None = None,
    feature_args: list[str] | None = None,
    use_nextest: bool = False,
) -> tuple[list[Mutant], list[Mutant]]:
    """Run each mutant until the budget runs out.  Returns (run, not-run)."""
    started = time.monotonic()
    done: list[Mutant] = []
    killers: dict[tuple[str, str], Killer] = {}
    features = feature_args or []
    for index, mutant in enumerate(mutants):
        elapsed = time.monotonic() - started
        if index >= max_mutants or elapsed >= budget:
            return done, mutants[index:]
        tree.apply(mutant, mutant.after)
        try:
            if layout is not None:
                run, stage = run_staged(
                    tree.root,
                    layout,
                    features,
                    command,
                    mutant,
                    killers,
                    timeout,
                    use_nextest=use_nextest,
                )
            else:
                run, stage = run_suite(tree.root, command, timeout), ""
        finally:
            tree.restore()
        mutant.verdict, mutant.detail = classify(run, mutant.operator)
        if mutant.verdict == "KILLED":
            mutant.killed_by = kill_cause(run)
        if verbose:
            via = f", {stage}" if stage else ""
            print(
                f"  [{index + 1}/{min(len(mutants), max_mutants)}] "
                f"{mutant.path}:{mutant.start + 1} {mutant.operator} "
                f"-> {mutant.verdict} ({run.seconds:.0f}s{via})",
                flush=True,
            )
        if mutant.verdict == "SURVIVED":
            mutant.reached, mutant.probe_note = probe_reachability(
                tree,
                mutant,
                command,
                timeout,
                verbose,
                layout=layout,
                feature_args=features,
                killers=killers,
                use_nextest=use_nextest,
            )
        done.append(mutant)
    return done, []


def probe_reachability(
    tree: Tree,
    mutant: Mutant,
    command: list[str],
    timeout: int | float,
    verbose: bool,
    layout: WorkspaceLayout | None = None,
    feature_args: list[str] | None = None,
    killers: dict[tuple[str, str], Killer] | None = None,
    use_nextest: bool = False,
) -> tuple[str, str]:
    """Does any test execute this line at all?  Returns (answer, why not).

    The whole of the equivalent-mutant problem in one question.  A survivor whose
    line no test executes is a different finding from a survivor whose line the
    tests execute and none of them checks — and a report that cannot tell them
    apart is one that gets skimmed.  Put a `panic!` at the same span: if the suite
    stays green the line never runs.

    The answer is "yes", "no", or "not probed" with a reason.  "yes" needs the
    panic's own message in the output, not just a red exit code: a probe run that
    reddens for an unrelated reason says nothing about the line, and treating it
    as a reached line puts a survivor in the blocking tier on no evidence.
    """
    if mutant.probe is None:
        return "not probed", NO_PROBE_REASON.get(mutant.operator, "this operator built no probe")
    tree.apply(mutant, mutant.probe)
    try:
        if layout is not None:
            # Copy killers so a probe's panic does not overwrite what kills real mutations.
            run, _ = run_staged(
                tree.root,
                layout,
                feature_args or [],
                command,
                mutant,
                dict(killers or {}),
                timeout,
                use_nextest=use_nextest,
            )
        else:
            run = run_suite(tree.root, command, timeout)
    finally:
        tree.restore()
    if run.compile_error:
        return (
            "not probed",
            "the probe does not compile at this span (the line is not in statement position)",
        )
    if run.timed_out:
        return "not probed", "the probe run hit the timeout"
    if run.exit_code == 0:
        result, note = "no", ""
    elif run.probe_fired:
        result, note = "yes", ""
    else:
        result, note = "not probed", "the probe run reddened without the panic firing"
    if verbose:
        print(
            f"        reachability probe: executed by a test = {result}"
            + (f" ({note})" if note else ""),
            flush=True,
        )
    return result, note


# --------------------------------------------------------------------------- #
# Reporting
# --------------------------------------------------------------------------- #


DUCKDB_LIBRARIES = ("libduckdb.so", "libduckdb.dylib", "duckdb.dll")


def environment(command: list[str]) -> list[tuple[str, str]]:
    """What the suite had to run against, as (label, state) lines.

    The same suite covers different code on different machines, and the DuckDB
    library decides which DuckDB every test ran.  A test that needs `uv` is
    #[ignore]d and the gate never passes --include-ignored, so it is in the
    baseline's ignored total whatever the `uv` line says.  A report that leaves these out cannot say
    what its green was earned under."""
    uv = shutil.which("uv")
    if "bundled-duckdb" in " ".join(command):
        duckdb = "compiled in (bundled-duckdb)"
    else:
        lib_dir = os.environ.get("DUCKDB_LIB_DIR", "")
        if not lib_dir:
            duckdb = "DUCKDB_LIB_DIR unset: the linker's default search path"
        else:
            found = [n for n in DUCKDB_LIBRARIES if (Path(lib_dir) / n).is_file()]
            duckdb = (
                f"{Path(lib_dir) / found[0]}"
                if found
                else f"DUCKDB_LIB_DIR={lib_dir} holds no DuckDB library"
            )
    inc = os.environ.get("CARGO_INCREMENTAL")
    incremental = (
        f"CARGO_INCREMENTAL={inc}"
        if inc is not None
        else "on (CARGO_INCREMENTAL=1 by default)"
    )
    return [
        ("uv", f"{uv or 'not on PATH'} (tests that need it are ignored either way)"),
        ("duckdb library", duckdb),
        ("incremental", incremental),
        ("home", "a scratch folder for each run, removed after it"),
    ]


def baseline_line(baseline: SuiteRun, partitioned: bool = False) -> str:
    if partitioned:
        return (
            f"{baseline.passed} passed, {baseline.failed} failed, "
            f"{baseline.ignored} skipped (ignored or in another shard)"
        )
    return f"{baseline.passed} passed, {baseline.failed} failed, {baseline.ignored} ignored"


def report(
    mutants: list[Mutant],
    skipped: list[Mutant],
    rulings: dict[str, str],
    baseline: SuiteRun,
    command: list[str],
    elapsed: float,
    strict: bool,
    deleted: int = 0,
    shard: tuple[int, int] | None = None,
    total_candidates: int | None = None,
    partitioned_baseline: bool = False,
) -> int:
    unpinned: list[Mutant] = []
    unreached: list[Mutant] = []
    unprobed: list[Mutant] = []
    equivalent: list[Mutant] = []
    set_aside: list[Mutant] = []
    killed: dict[str, int] = {"test": 0, "compiler": 0, "timeout": 0}
    for m in mutants:
        if m.verdict == "SET ASIDE":
            set_aside.append(m)
        elif m.verdict != "SURVIVED":
            killed[m.killed_by or "test"] += 1
        elif m.key in rulings:
            equivalent.append(m)
        elif m.reached == "no":
            unreached.append(m)
        elif m.reached == "yes":
            unpinned.append(m)
        else:
            # Reachability was not measured.  It keeps its own header — the
            # UNPINNED one asserts the tests execute the line and nothing
            # established that — but it is in the failing set, because "no probe
            # would compile here" is a fact about the line's syntax and not about
            # whether a test drives it.
            unprobed.append(m)

    print()
    print("=" * 78)
    print("MUTATION COVERAGE")
    print("=" * 78)
    print(f"test command      {' '.join(command)}")
    for label, state in environment(command):
        print(f"{label:<18}{state}")
    print(f"baseline          {baseline_line(baseline, partitioned=partitioned_baseline)}")
    if baseline.ignored and not partitioned_baseline:
        print("                  (an ignored test holds nothing below; `cargo test -- --list --ignored` names them)")
    if shard is not None:
        total = total_candidates if total_candidates is not None else len(mutants) + len(skipped)
        print(f"shard             {shard[0]}/{shard[1]} ({len(mutants) + len(skipped)} of {total} candidates)")
    print(f"mutations run     {len(mutants)} in {elapsed / 60:.1f} min")
    print(f"  killed          {sum(killed.values())}")
    print(f"    by a test         {killed['test']}")
    print(f"    by the compiler   {killed['compiler']} (a refusal says nothing of the tests)")
    print(f"    by a timeout      {killed['timeout']}")
    print(f"  unpinned        {len(unpinned)}")
    print(f"  unreached       {len(unreached)}")
    print(f"  unprobed        {len(unprobed)}")
    print(f"  ruled equiv.    {len(equivalent)}")
    print(f"  set aside       {len(set_aside)} (the compiler refused them)")
    if skipped:
        print(f"not checked       {len(skipped)} (budget exhausted)")
    if deleted:
        print(f"deleted lines     {deleted} under src/, not mutated — see the note below")

    def show(title: str, group: list[Mutant], note: str) -> None:
        if not group:
            return
        print()
        print("-" * 78)
        print(f"{title} ({len(group)})")
        print(note)
        print("-" * 78)
        for m in group:
            print()
            print(f"  {m.path}:{m.start + 1}  fn {m.function}  [{m.operator}]")
            print(f"    -  {m.one_line_before()[:150]}")
            print(f"    +  {m.one_line_after()[:150]}")
            print(f"    {m.detail}")
            # Printed for every survivor, in every tier.  Two operators can land
            # on one line and answer differently; without this the reader cannot
            # tell which of the two lines rests on a measurement.
            print(
                f"    reached by a test: {m.reached or 'not measured'}"
                + (f" — {m.probe_note}" if m.probe_note else "")
            )
            if m.key in rulings:
                print(f"    ruled: {rulings[m.key]}")
            print(f"    key: {m.key}")

    show(
        "UNPINNED — the tests run this line and none of them noticed",
        unpinned,
        "Add a test that reddens for the change shown, or rule it equivalent in\n"
        "scripts/mutation-coverage-equivalents.txt with a reason.  These fail the job.",
    )
    show(
        "UNREACHED — no test executes this line at all",
        unreached,
        "A `panic!` at the same place left the suite green.  Either the code is not\n"
        "exercised and should be, or it is genuinely unreachable and the survivor is\n"
        "equivalent.  Advisory unless --strict.",
    )
    show(
        "UNPROBED — the mutation survived and nothing measured whether a test runs it",
        unprobed,
        "The `panic!` probe could not answer, for the reason printed beside each one.\n"
        "This is NOT a claim that the tests run the line and NOT a claim that they do\n"
        "not — it is the absence of the measurement the two tiers above rest on, and\n"
        "the absence is not evidence of safety.  These fail the job.  Add a test that\n"
        "reddens for the change shown, or rule it equivalent in\n"
        "scripts/mutation-coverage-equivalents.txt with a reason.",
    )
    show(
        "RULED EQUIVALENT — a human has already decided these are non-defects",
        equivalent,
        "Listed so the ruling stays visible and can be argued with, not hidden.",
    )
    if set_aside:
        print()
        print("-" * 78)
        print(f"SET ASIDE — the compiler refused these, so they say nothing of the tests ({len(set_aside)})")
        print("A deleted arm can leave a match that is not exhaustive, a widened pattern can")
        print("drop a binding the arm uses, and a field's type may have no `Default`.  Not")
        print("counted as killed; they do not fail the job.")
        print("-" * 78)
        for m in set_aside:
            print(f"  {m.path}:{m.start + 1}  fn {m.function}  [{m.operator}]")
            print(f"    -  {m.one_line_before()[:150]}")
            print(f"    +  {m.one_line_after()[:150]}")
    if skipped:
        print()
        print("-" * 78)
        print(f"NOT CHECKED ({len(skipped)}) — the budget ran out before these")
        print("Listed in run order: newest change first where git blame dated the line,")
        print("then older changes, then lines it could not date.  The budget can stop")
        print("inside any of those, the newest included.")
        print("-" * 78)
        for m in skipped[:20]:
            print(f"  {m.path}:{m.start + 1}  fn {m.function}  [{m.operator}]")
        if len(skipped) > 20:
            print(f"  ... and {len(skipped) - 20} more")

    if deleted:
        print()
        print("-" * 78)
        print(f"NOT MUTATED — this diff DELETED {deleted} line(s) under src/")
        print("-" * 78)
        print("A removed line is not in the tree to rewrite, so no mutation can be built")
        print("for it and nothing above covers it.  A diff whose only change is deleting a")
        print("guard is invisible to this check; code review is what catches that one.")

    print()
    if unpinned or unprobed:
        parts = []
        if unpinned:
            parts.append(f"{len(unpinned)} change(s) no test would notice")
        if unprobed:
            parts.append(f"{len(unprobed)} whose reachability was not measured")
        print(f"FAIL: {', '.join(parts)}.")
        return 1
    if strict and unreached:
        print(f"FAIL (--strict): {len(unreached)} change(s) no test executes.")
        return 1
    if skipped:
        # Still exit 0: the budget reaches a handful of candidates per CI run, so
        # failing on any left over would fail nearly every branch.  The verdict
        # line and a CI warning say this green covers part of the diff.
        message = (
            f"{len(skipped)} of {len(mutants) + len(skipped)} candidate(s) on changed "
            "lines were not run before the budget ran out"
        )
        if os.environ.get("GITHUB_ACTIONS") == "true":
            print(f"::warning title=mutation coverage is partial::{message}.")
        print(f"PASS (PARTIAL): every mutation the budget reached was either caught or ruled; {message}.")
        return 0
    print("PASS: every mutation the budget reached was either caught or ruled.")
    return 0


# --------------------------------------------------------------------------- #
# Fixture mode
# --------------------------------------------------------------------------- #


def run_fixtures(
    root: Path,
    spec: Path,
    ref: str,
    timeout: int | float,
    baseline_timeout: int | float,
    verbose: bool,
) -> int:
    """Apply a recorded set of mutations at one commit and print the verdicts.

    This is the gate's regression fixture: mutations taken from builds that really
    shipped, each recorded with what it should do at each commit.  A harness that
    reports SURVIVED where the mutation is pinned, or KILLED where it is not, is
    broken in the direction that matters, and only a fixture with both answers in
    it can tell.
    """
    fixtures = json.loads(spec.read_text())["fixtures"]
    tree = Tree(root)
    command = ["cargo", "test", "--workspace"]
    print(f"fixture run at {ref} ({git(root, 'rev-parse', '--short', 'HEAD').strip()})")
    baseline = run_suite(root, command, baseline_timeout)
    if baseline.timed_out:
        print(stopped_at_limit(baseline_timeout))
        return 3
    if baseline.exit_code != 0 or baseline.passed == 0:
        print(f"SETUP: baseline is not green at {ref} ({baseline.passed} passed)")
        return 3
    print(f"baseline: {baseline.passed} passed")
    print()
    failures = 0
    for fx in fixtures:
        expected = fx["expect"].get(ref, "N/A")
        mutant = Mutant(
            path=fx["path"],
            start=0,
            end=0,
            operator=fx["operator"],
            before=fx["before"],
            after=fx["after"],
            probe=None,
            function=fx["function"],
        )
        located = locate(root / fx["path"], fx["before"])
        if located is None:
            got = "ABSENT"
        else:
            mutant.start, mutant.end = located
            tree.apply(mutant, mutant.after)
            try:
                run = run_suite(root, command, mutant_timeout(timeout, baseline))
            finally:
                tree.restore()
            got, detail = classify(run, fx["operator"])
            if verbose:
                print(f"    {fx['id']}: {detail}")
        ok = got == expected
        if not ok:
            failures += 1
        print(f"  {'ok  ' if ok else 'FAIL'}  {fx['id']:<8} expected {expected:<9} got {got}")
    tree.cleanup()
    print()
    if failures:
        print(f"FAIL: {failures} fixture(s) did not match the recorded verdict at {ref}.")
        return 1
    print(f"PASS: every fixture matched its recorded verdict at {ref}.")
    return 0


def locate(path: Path, before: str) -> tuple[int, int] | None:
    """The 0-based line span whose text is exactly `before`, or None.

    Exactly one match is required.  Anchoring on the first hit is how a mutation
    lands on a comment that quotes the code instead of on the code.
    """
    if not path.exists():
        return None
    lines = path.read_text().splitlines(keepends=True)
    want = before.splitlines(keepends=True)
    hits = [
        i for i in range(len(lines) - len(want) + 1) if lines[i : i + len(want)] == want
    ]
    if len(hits) != 1:
        return None
    return hits[0], hits[0] + len(want) - 1


# --------------------------------------------------------------------------- #
# Entry point
# --------------------------------------------------------------------------- #


def exit_on_termination() -> None:
    """Turn SIGTERM and SIGHUP into an exit that unwinds through `finally`.

    The suite runs in a session of its own, so a signal sent to the gate's
    process group does not reach it.  Python's default for these signals ends
    the gate without running any cleanup, which would leave the suite running
    and its scratch home behind; raising SystemExit runs the same cleanup a
    finished run does: the suite's group killed, the scratch home removed, the
    mutated file restored.
    """

    def terminate(signum: int, _frame: object) -> None:
        raise SystemExit(128 + signum)

    for signum in (signal.SIGTERM, signal.SIGHUP):
        signal.signal(signum, terminate)


def main(argv: list[str] | None = None) -> int:
    exit_on_termination()
    parser = argparse.ArgumentParser(
        description="Report changed code no test would notice being broken.",
    )
    parser.add_argument("--base", default="origin/main", help="what to diff against")
    parser.add_argument("--paths", nargs="*", help="restrict to these paths")
    parser.add_argument(
        "--budget-seconds",
        type=float,
        default=float(os.environ.get("MUTATION_BUDGET_SECONDS", DEFAULT_BUDGET_SECONDS)),
        help="wall-clock ceiling for the mutation loop",
    )
    parser.add_argument("--max-mutants", type=int, default=DEFAULT_MAX_MUTANTS)
    parser.add_argument(
        "--timeout",
        type=int,
        default=DEFAULT_TIMEOUT_SECONDS,
        help="seconds a mutant's run is given, or 1.5 times the baseline's if longer",
    )
    parser.add_argument(
        "--baseline-timeout",
        type=float,
        default=DEFAULT_BASELINE_TIMEOUT_SECONDS,
        help="seconds the unmutated suite is given",
    )
    parser.add_argument(
        "--strict", action="store_true", help="fail on UNREACHED survivors too"
    )
    parser.add_argument("--fixtures", help="run the recorded fixture set at --ref")
    parser.add_argument("--ref", help="the name the fixture table records verdicts under")
    parser.add_argument(
        "--runner",
        choices=("auto", "nextest", "cargo-test"),
        default="auto",
        help="test runner to drive (auto prefers cargo-nextest when on PATH)",
    )
    parser.add_argument(
        "--shard",
        help="run only shard K/N (1-indexed, e.g. 1/3) of the prioritised candidates",
    )
    parser.add_argument("--list-only", action="store_true", help="print candidates, run none")
    parser.add_argument("--quiet", action="store_true")
    args = parser.parse_args(argv)

    shard: tuple[int, int] | None = None
    if args.shard:
        try:
            shard = parse_shard(args.shard)
        except ValueError as exc:
            print(f"usage: {exc}", file=sys.stderr)
            return 2

    root = Path(
        subprocess.run(
            ["git", "rev-parse", "--show-toplevel"],
            capture_output=True,
            text=True,
            check=False,
        ).stdout.strip()
        or "."
    )
    verbose = not args.quiet

    try:
        if args.fixtures:
            if not args.ref:
                print("usage: --fixtures needs --ref", file=sys.stderr)
                return 2
            return run_fixtures(
                root,
                Path(args.fixtures),
                args.ref,
                args.timeout,
                args.baseline_timeout,
                verbose,
            )

        equivalents = root / "scripts" / "mutation-coverage-equivalents.txt"
        rulings = load_equivalents(equivalents)

        changed = changed_lines(root, args.base, args.paths)
        deleted = deleted_line_count(root, args.base, args.paths)
        if not changed:
            print("No changed lines under src/ — nothing to mutate.")
            if deleted:
                print(
                    f"NOTE: this diff DELETED {deleted} line(s) under src/.  A removed line is"
                )
                print(
                    "      not in the tree to rewrite, so a change that only takes code away"
                )
                print("      is invisible here.  Code review is what catches that one.")
            print("(This check is scoped to the diff by design: it does not walk the crate.)")
            return 0

        test_files = [path for path in changed if is_test_file(root, path)]
        if test_files:
            # Left out before the features are worked out as well: a test's own `cfg`
            # does not say what the production code beside it needs.
            print(f"test files        {len(test_files)} (compiled for tests alone, not mutated)")
            changed = {path: lines for path, lines in changed.items() if path not in test_files}

        moved = moved_lines(root, args.base)
        kept = {path: lines - moved.get(path, set()) for path, lines in changed.items()}
        moved_count = sum(len(v) for v in changed.values()) - sum(len(v) for v in kept.values())
        if moved_count:
            print(f"moved lines       {moved_count} (unchanged from another file, not mutated)")
            changed = {path: lines for path, lines in kept.items() if lines}

        mutants: list[Mutant] = []
        for path, lines in sorted(changed.items()):
            source = (root / path).read_text()
            mutants.extend(generate(path, source, lines))
        mutants = prioritise(mutants, line_ages(root, args.base, changed))

        print(f"changed files     {len(changed)}")
        print(f"changed lines     {sum(len(v) for v in changed.values())}")
        print(f"candidates        {len(mutants)}")
        total_candidates = len(mutants)
        active_shards = 1
        if shard is not None:
            shard_index, shard_total = shard
            active_shards = min(shard_total, total_candidates)
            mutants = select_shard(mutants, shard_index, shard_total)
            print(f"shard             {shard_index}/{shard_total} ({len(mutants)} of {total_candidates} candidates)")
        if args.list_only:
            for m in mutants:
                print(f"  {m.path}:{m.start + 1} fn {m.function} [{m.operator}] {m.key}")
                print(f"      - {m.one_line_before()[:120]}")
                print(f"      + {m.one_line_after()[:120]}")
            return 0
        if not mutants:
            if shard is not None and total_candidates > 0:
                print(
                    f"No candidates assigned to shard {shard[0]}/{shard[1]} "
                    f"({total_candidates} total) — nothing to run."
                )
            else:
                print("No mutable code on the changed lines.")
            return 0

        runner = resolve_runner(args.runner)
        use_nextest = runner == "nextest"
        feature_args, unknown_features = features_for(root, changed)
        partition = (shard[0], active_shards) if (use_nextest and shard is not None and active_shards > 1) else None
        full_command = (
            ["cargo", "nextest", "run", "--workspace", *feature_args, *NEXTEST_FLAGS, "--fail-fast"]
            if use_nextest
            else ["cargo", "test", "--workspace", *feature_args]
        )
        display_command = (
            ["cargo", "nextest", "run", "--workspace", *feature_args]
            + (["--partition", f"count:{partition[0]}/{partition[1]}"] if partition else [])
            if use_nextest
            else ["cargo", "test", "--workspace", *feature_args]
        )
        print(f"test command      {' '.join(display_command)}")
        for label, state in environment(display_command):
            print(f"{label:<18}{state}")
        if unknown_features:
            print(
                "note              a changed line is behind "
                f"{', '.join(unknown_features)}, which Cargo.toml does not declare"
            )
        print("baseline          running...", flush=True)
        baseline, display_command = run_baseline(
            root,
            feature_args,
            args.baseline_timeout,
            use_nextest=use_nextest,
            partition=partition,
        )
        if baseline.timed_out:
            print(stopped_at_limit(args.baseline_timeout))
            return 3
        if baseline.exit_code != 0:
            print("SETUP: the suite is not green before any mutation was applied.")
            print("       Nothing below would mean anything; fix the branch first.")
            for name in baseline.failing_tests[:10]:
                print(f"       failing: {name}")
                lines = baseline.failure_output.get(name, "").splitlines()
                for line in lines[:FAILURE_OUTPUT_LINES]:
                    print(f"         {line}")
                if len(lines) > FAILURE_OUTPUT_LINES:
                    print(f"         ... {len(lines) - FAILURE_OUTPUT_LINES} more lines")
            return 3
        if baseline.passed == 0:
            print("SETUP: the baseline run executed zero tests.")
            print("       A runner with nothing to run prints the same green as one")
            print("       that ran everything, so this is a harness fault, not a pass.")
            return 3
        print(
            f"baseline          {baseline_line(baseline, partitioned=partition is not None)} "
            f"in {baseline.seconds:.0f}s"
        )

        layout = discover_workspace_layout(
            root,
            args.base,
            feature_args,
            baseline,
            {m.path for m in mutants},
            use_nextest=use_nextest,
        )

        baseline_for_timeout = (
            SuiteRun(
                exit_code=baseline.exit_code,
                passed=baseline.passed,
                failed=baseline.failed,
                failing_tests=baseline.failing_tests,
                compile_error=baseline.compile_error,
                timed_out=baseline.timed_out,
                seconds=min(baseline.seconds * active_shards, args.baseline_timeout),
                ignored=baseline.ignored,
            )
            if partition is not None
            else baseline
        )

        tree = Tree(root)
        started = time.monotonic()
        try:
            done, skipped = evaluate(
                tree,
                mutants,
                full_command,
                mutant_timeout(args.timeout, baseline_for_timeout),
                args.budget_seconds,
                args.max_mutants,
                verbose,
                layout=layout,
                feature_args=feature_args,
                use_nextest=use_nextest,
            )
        finally:
            tree.cleanup()
        elapsed = time.monotonic() - started
        return report(
            done,
            skipped,
            rulings,
            baseline,
            display_command,
            elapsed,
            args.strict,
            deleted,
            shard=shard,
            total_candidates=total_candidates,
            partitioned_baseline=partition is not None,
        )
    except Harness as exc:
        print(f"SETUP: {exc}", file=sys.stderr)
        return 3


if __name__ == "__main__":
    sys.exit(main())
