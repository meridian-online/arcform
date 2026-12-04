# /// script
# requires-python = ">=3.10"
# dependencies = ["frictionless==5.19.0"]
# ///
"""frictionless_validate@1 - validate a Data Package descriptor with Frictionless.

Puts a Frictionless Data Package descriptor (`datapackage.json`) through the
reference Frictionless implementation, rather than arc's own reading of it.
Data Package v2's Table Schema field object is a multi-branch `oneOf` by `type`,
so a constraint beside a type that does not allow it is a whole-package refusal
by consumers' toolchains even when every other check passes.

WHICH FIELD, NOT ONLY WHICH MESSAGE. `frictionless` reports notes such as
`constraint "pattern" is not supported by type "date"` without naming the field
that caused them. When the whole descriptor is refused, each uniquely named
field is re-offered in a minimal skeleton package so the notes it draws are
attributed to `resources[name=<resource>].schema.fields[name=<field>]`. Any
note the whole package raises that no single field accounts for is reported
against the package itself (`""` / `(package)`), never dropped.

EXPECTED REJECTIONS AND THE VERSION PIN. An optional rejections JSON file lists
known refusals for a package (or a shared catalogue of packages, filtered to
the descriptor's `name`). Its `frictionless_version` must match the installed
`frictionless` version exactly; a mismatch is refused as a fault (exit 2) even
when the list is empty or names only other packages, because a refusal measured
against one implementation and read against another reads like one measured now.
An entry closes nothing silently: accounted refusals are still reported, and an
entry fails the check (exit 1) when its notes change, its pointer no longer
resolves, the refusal moves to another field, or the package is now accepted.

`frictionless` is imported inside `main()`, so everything above it is
importable and tested with the Python standard library alone.

Run standalone:
    uv run operators/frictionless_validate/frictionless_validate.py \
        --descriptor datapackage.json \
        [--rejections frictionless-rejections.json]
"""

from __future__ import annotations

import argparse
import copy
import json
import re
import sys
from collections import Counter
from dataclasses import dataclass
from pathlib import Path
from typing import Any, TextIO

EXIT_OK = 0
EXIT_REFUSED = 1
EXIT_ERROR = 2

# A field is re-offered inside this minimal skeleton to attribute a refusal note
# to the field that drew it. `Package(dict)` validates the descriptor only and
# never opens `path`.
PROBE_RESOURCE_NAME = "r"

BARE_KEY = re.compile(r"[^.\[\]\"\\\s]+")
BARE_SELECTOR = re.compile(r"[^.\[\]\"\\\s]+")
_JSON_DECODER = json.JSONDecoder()


class CheckError(Exception):
    """A fault in the inputs or environment - not a descriptor refusal."""


class Unresolved(Exception):
    """A pointer that names nothing in the descriptor it was written against."""


@dataclass(frozen=True)
class Step:
    key: str
    select: str | None


def parse_pointer(pointer: str) -> list[Step]:
    """Parse `resources[name=pkg].schema.fields[name=col]`.

    List steps are addressed by the `name` their element carries, never by
    index: a field inserted above the target shifts every index below it, which
    would silently retarget a pinned rejection onto its neighbour. Names that
    contain `.`, `[`, `]`, `"`, `\\` or whitespace are JSON-quoted as
    `[name="..."]`.
    """
    if not pointer or not pointer.strip():
        raise CheckError("a pointer must name at least one step")
    steps: list[Step] = []
    pos = 0
    n = len(pointer)
    while True:
        key_match = BARE_KEY.match(pointer, pos)
        if key_match is None:
            raise CheckError(
                f"{pointer!r}: expected `key` or `key[name=value]` at offset "
                f"{pos}. A list step is addressed by the `name` its element "
                "carries; there is no index form"
            )
        key = key_match.group(0)
        pos = key_match.end()
        select: str | None = None
        if pos < n and pointer[pos] == "[":
            if not pointer.startswith("[name=", pos):
                raise CheckError(
                    f"{pointer!r}: selector at offset {pos} must use "
                    "`[name=value]`. A list step is addressed by the `name` "
                    "its element carries; there is no index form"
                )
            pos += len("[name=")
            if pos < n and pointer[pos] == '"':
                try:
                    select, pos = _JSON_DECODER.raw_decode(pointer, pos)
                except json.JSONDecodeError as exc:
                    raise CheckError(
                        f"{pointer!r}: invalid quoted selector at offset {pos}: {exc}"
                    ) from exc
                if not isinstance(select, str) or not select:
                    raise CheckError(
                        f"{pointer!r}: selector `name` must be a non-empty string"
                    )
            else:
                val_match = BARE_SELECTOR.match(pointer, pos)
                if val_match is None:
                    raise CheckError(
                        f"{pointer!r}: empty or unquoted special selector at "
                        f"offset {pos}; quote names containing '.', '[', ']', "
                        'whitespace or quotes as `[name="..."]`'
                    )
                select = val_match.group(0)
                pos = val_match.end()
            if pos >= n or pointer[pos] != "]":
                raise CheckError(
                    f"{pointer!r}: selector at offset {pos} is missing closing `]`"
                )
            pos += 1
        steps.append(Step(key, select))
        if pos == n:
            return steps
        if pointer[pos] != ".":
            raise CheckError(
                f"{pointer!r}: expected `.` between steps at offset {pos}"
            )
        pos += 1
        if pos == n:
            raise CheckError(f"{pointer!r}: trailing `.` with no following step")


def _render_selector(value: str) -> str:
    if BARE_SELECTOR.fullmatch(value):
        return value
    return json.dumps(value, ensure_ascii=False)


def render_pointer(steps: list[Step]) -> str:
    return ".".join(
        step.key
        if step.select is None
        else f"{step.key}[name={_render_selector(step.select)}]"
        for step in steps
    )


def canonical_pointer(pointer: str) -> str:
    return render_pointer(parse_pointer(pointer)) if pointer else ""


def resolve(document: Any, steps: list[Step]) -> Any:
    """The one value `steps` names, or `Unresolved` - never a first match."""
    here: Any = document
    walked: list[Step] = []
    for step in steps:
        walked.append(step)
        trail = render_pointer(walked)
        if not isinstance(here, dict) or step.key not in here:
            raise Unresolved(f"nothing is declared at {trail}")
        here = here[step.key]
        if step.select is None:
            continue
        if not isinstance(here, list):
            raise Unresolved(
                f"{trail}: {step.key} is a {type(here).__name__}, not a list"
            )
        matched = [
            entry
            for entry in here
            if isinstance(entry, dict) and entry.get("name") == step.select
        ]
        if len(matched) != 1:
            raise Unresolved(
                f"{trail}: {len(matched)} element(s) carry that name, and a "
                "pointer that matches other than exactly one names nothing"
            )
        here = matched[0]
    return here


def probe_package(field: dict[str, Any]) -> dict[str, Any]:
    return {
        "name": "p",
        "resources": [
            {
                "name": PROBE_RESOURCE_NAME,
                "path": "d.csv",
                "schema": {"fields": [field]},
            }
        ],
    }


def refusal_notes(
    package_cls: Any,
    exception_cls: type[BaseException],
    descriptor: dict[str, Any],
    *,
    basepath: str | None = None,
) -> list[str]:
    """Every note the reference implementation raises for `descriptor`; empty if accepted.

    `FrictionlessException` carries the per-field reasons on `.reasons` and the
    package-level summary on `.error`. When `.reasons` is empty, `.error.note`
    is used so a refusal never turns into silence. `basepath`, when supplied,
    lets Frictionless resolve relative external references (such as a sibling
    `"schema": "table.schema.json"`) from the descriptor's own directory.
    """
    try:
        if basepath is not None:
            package_cls(copy.deepcopy(descriptor), basepath=basepath)
        else:
            package_cls(copy.deepcopy(descriptor))
    except exception_cls as exc:
        reasons = [
            reason.note
            for reason in getattr(exc, "reasons", [])
            if getattr(reason, "note", None)
        ]
        if reasons:
            return reasons
        error = getattr(exc, "error", None)
        note = getattr(error, "note", None)
        return [note] if note else [str(exc)]
    return []


def read_descriptor(path: Path) -> dict[str, Any]:
    try:
        document = json.loads(path.read_text(encoding="utf-8"))
    except (OSError, json.JSONDecodeError) as exc:
        raise CheckError(f"{path}: cannot be read as JSON: {exc}") from exc
    if not isinstance(document, dict):
        raise CheckError(f"{path}: is not a JSON object")
    return document


def measure(
    package_cls: Any,
    exception_cls: type[BaseException],
    document: dict[str, Any],
    *,
    basepath: str | None = None,
) -> tuple[dict[str, list[str]], list[str]]:
    """Refusals for one descriptor, keyed by the pointer that names what drew them.

    Returns `(by_pointer, order)` where `order` preserves declaration order so
    reports read down the descriptor rather than by hash order. Any refusal not
    attributable to a uniquely named field stays at `""` (package level).
    """
    whole = Counter(
        refusal_notes(package_cls, exception_cls, document, basepath=basepath)
    )
    by_pointer: dict[str, list[str]] = {}
    order: list[str] = []
    attributed: Counter[str] = Counter()
    if not whole:
        return by_pointer, order

    resources = document.get("resources")
    if isinstance(resources, list):
        resource_name_counts = Counter(
            r.get("name")
            for r in resources
            if isinstance(r, dict)
            and isinstance(r.get("name"), str)
            and r["name"].strip()
        )
        for resource in resources:
            if not isinstance(resource, dict):
                continue
            resource_name = resource.get("name")
            if (
                not isinstance(resource_name, str)
                or not resource_name.strip()
                or resource_name_counts[resource_name] != 1
            ):
                continue
            schema = resource.get("schema")
            if not isinstance(schema, dict):
                continue
            fields = schema.get("fields")
            if not isinstance(fields, list):
                continue
            field_name_counts = Counter(
                f.get("name")
                for f in fields
                if isinstance(f, dict)
                and isinstance(f.get("name"), str)
                and f["name"].strip()
            )
            for field in fields:
                if not isinstance(field, dict):
                    continue
                field_name = field.get("name")
                if (
                    not isinstance(field_name, str)
                    or not field_name.strip()
                    or field_name_counts[field_name] != 1
                ):
                    continue
                notes = refusal_notes(
                    package_cls, exception_cls, probe_package(field)
                )
                if not notes:
                    continue
                pointer = render_pointer(
                    [
                        Step("resources", resource_name),
                        Step("schema", None),
                        Step("fields", field_name),
                    ]
                )
                by_pointer[pointer] = notes
                order.append(pointer)
                attributed.update(notes)

    remainder = whole - attributed
    if remainder:
        by_pointer[""] = sorted(remainder.elements())
        order.append("")
    return by_pointer, order


def read_rejections(path: Path, installed_version: str) -> list[dict[str, Any]]:
    """Read and check a rejections file, refusing any version mismatch or fault."""
    if not path.exists():
        raise CheckError(
            f"{path}: does not exist. A check with a missing rejections file "
            "cannot tell an accounted refusal from an unaccounted one"
        )
    try:
        document = json.loads(path.read_text(encoding="utf-8"))
    except (OSError, json.JSONDecodeError) as exc:
        raise CheckError(f"{path}: cannot be read as JSON: {exc}") from exc
    if not isinstance(document, dict):
        raise CheckError(f"{path}: is not a JSON object")

    stated_version = document.get("frictionless_version")
    if not isinstance(stated_version, str) or not stated_version.strip():
        raise CheckError(f"{path}: states no `frictionless_version`")
    if stated_version != installed_version:
        raise CheckError(
            f"{path}: the entries were measured against frictionless "
            f"{stated_version} and frictionless {installed_version} is "
            "installed. A refusal measured against a different implementation "
            "reads like one measured now - re-measure the entries against "
            f"{installed_version}, or install {stated_version}"
        )

    entries = document.get("rejections")
    if not isinstance(entries, list):
        raise CheckError(f"{path}: `rejections` is not a list")

    seen: set[tuple[str, str]] = set()
    for index, entry in enumerate(entries, start=1):
        if not isinstance(entry, dict):
            raise CheckError(f"{path}: rejection {index} is not an object")
        for key in ("package", "pointer", "notes", "blocked_on", "reason"):
            if key not in entry:
                raise CheckError(
                    f"{path}: rejection {index} states no `{key}`"
                )
        for key in ("package", "blocked_on", "reason"):
            if not isinstance(entry[key], str) or not entry[key].strip():
                raise CheckError(
                    f"{path}: rejection {index}: `{key}` is not a non-empty string"
                )
        notes = entry["notes"]
        if (
            not isinstance(notes, list)
            or not notes
            or not all(isinstance(n, str) and n.strip() for n in notes)
        ):
            raise CheckError(
                f"{path}: rejection {index}: `notes` is not a non-empty list "
                "of non-empty strings. An entry that pins no note is closed by "
                "any refusal of that field"
            )
        pointer = entry["pointer"]
        if not isinstance(pointer, str):
            raise CheckError(
                f"{path}: rejection {index}: `pointer` is not a string"
            )
        # Refused here rather than at match time: a malformed pointer must not
        # read as a pointer that names nothing. Canonicalise so `[name=a]` and
        # `[name="a"]` compare equal for duplicate detection and matching.
        canonical = canonical_pointer(pointer)
        key = (entry["package"], canonical)
        if key in seen:
            raise CheckError(
                f"{path}: rejection {index}: "
                f"{entry['package']}:{canonical or '(package)'} is stated twice, "
                "and two entries for one refusal cannot both be checked"
            )
        seen.add(key)
    return entries


def validate(
    package_cls: Any,
    exception_cls: type[BaseException],
    descriptor_path: Path,
    installed_version: str,
    rejections_path: Path | None = None,
    stream: TextIO | None = None,
) -> tuple[int, dict[str, Any]]:
    """Validate one descriptor, optionally against a version-pinned rejections file."""
    out = stream if stream is not None else sys.stderr
    document = read_descriptor(descriptor_path)
    raw_name = document.get("name")
    declared_name = (
        raw_name.strip()
        if isinstance(raw_name, str) and raw_name.strip()
        else None
    )
    label = declared_name or descriptor_path.name

    entries: list[dict[str, Any]] = []
    if rejections_path is not None:
        all_entries = read_rejections(rejections_path, installed_version)
        if declared_name is None:
            if all_entries:
                raise CheckError(
                    f"{descriptor_path}: declares no `name`, so entries in "
                    f"{rejections_path} cannot be matched to it"
                )
        else:
            entries = [
                entry for entry in all_entries if entry["package"] == declared_name
            ]

    measured, order = measure(
        package_cls,
        exception_cls,
        document,
        basepath=str(descriptor_path.parent),
    )
    stated = {canonical_pointer(entry["pointer"]): entry for entry in entries}
    faults: list[str] = []

    # 1) Every refusal the reference implementation raises must match an entry.
    for pointer in order:
        notes = measured[pointer]
        where = f"{label}:{pointer}" if pointer else f"{label}: (package)"
        entry = stated.get(pointer)
        if entry is None:
            if rejections_path is not None:
                faults.append(
                    f"{where} - refused by the reference implementation and "
                    f"no entry in {rejections_path.name} accounts for it: "
                    + "; ".join(notes)
                )
            else:
                faults.append(
                    f"{where} - refused by the reference implementation: "
                    + "; ".join(notes)
                )
            continue
        if list(entry["notes"]) != list(notes):
            faults.append(
                f"{where} - the entry pins "
                + "; ".join(entry["notes"])
                + " and the reference implementation now says "
                + "; ".join(notes)
            )

    # 2) Every entry for this package must still match a live refusal.
    for entry in entries:
        pointer = canonical_pointer(entry["pointer"])
        where = f"{label}:{pointer}" if pointer else f"{label}: (package)"
        if not measured:
            faults.append(
                f"{where} - the reference implementation ACCEPTS {label} now. "
                "The refusal this entry records is closed; delete the entry"
            )
            continue
        if pointer:
            try:
                resolve(document, parse_pointer(pointer))
            except Unresolved as exc:
                faults.append(
                    f"{where} - the entry's pointer names nothing in the "
                    f"descriptor: {exc}"
                )
                continue
        if pointer not in measured:
            faults.append(
                f"{where} - the entry records a refusal the reference "
                f"implementation no longer raises here, though {label} is "
                "still refused elsewhere; delete it"
            )

    findings = {
        "frictionless_version": installed_version,
        "package": label,
        "accepted": not measured,
        "refused": measured,
        "faults": faults,
    }

    if not measured:
        print(f"ACCEPTED  {label}", file=out)
    else:
        print(f"REFUSED   {label}", file=out)
        for pointer in order:
            where = pointer or "(package)"
            for note in measured[pointer]:
                print(f"            {where}: {note}", file=out)
    for fault in faults:
        print(f"frictionless_validate: {fault}", file=out)

    status_word = "accepted" if not measured else "refused"
    print(
        f"frictionless {installed_version}: {label} {status_word}; "
        f"{len(entries)} stated rejection(s); {len(faults)} fault(s)",
        file=out,
    )
    return (EXIT_REFUSED if faults else EXIT_OK), findings


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        description="Validate a Frictionless Data Package descriptor."
    )
    parser.add_argument(
        "--descriptor",
        required=True,
        help="Path to the Data Package descriptor JSON file.",
    )
    parser.add_argument(
        "--rejections",
        default=None,
        help="Optional JSON file listing version-pinned expected rejections.",
    )
    args = parser.parse_args(argv)

    try:
        import frictionless
        from frictionless import Package
        from frictionless.exception import FrictionlessException
    except ImportError:
        print(
            "frictionless_validate: `frictionless` is not importable; run "
            "through `uv run --script`",
            file=sys.stderr,
        )
        return EXIT_ERROR

    descriptor_path = Path(args.descriptor)
    rejections_path = Path(args.rejections) if args.rejections is not None else None

    try:
        status, _ = validate(
            Package,
            FrictionlessException,
            descriptor_path,
            frictionless.__version__,
            rejections_path=rejections_path,
        )
    except CheckError as exc:
        print(f"frictionless_validate: {exc}", file=sys.stderr)
        return EXIT_ERROR
    return status


if __name__ == "__main__":
    sys.exit(main())
