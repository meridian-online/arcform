#!/usr/bin/env python3
"""Stdlib-only unit tests for frictionless_validate.py.

Runs without `uv` or `frictionless` installed:
    python3 operators/frictionless_validate/test_frictionless_validate.py
"""

from __future__ import annotations

import io
import json
import sys
import tempfile
import unittest
from pathlib import Path
from typing import Any

sys.path.insert(0, str(Path(__file__).resolve().parent))
import frictionless_validate as fv  # noqa: E402

INSTALLED = "5.19.0"
NOTE_DATE_PATTERN = 'constraint "pattern" is not supported by type "date"'
NOTE_DATE_MINLEN = 'constraint "minLength" is not supported by type "date"'
NOTE_BAD_NAME = "'BAD!' does not match '^([-a-z0-9._/])+$' at property 'name'"


class FakeReason:
    def __init__(self, note: str) -> None:
        self.note = note


class FakeFrictionlessError(Exception):
    def __init__(self, reasons: list[str], summary: str = "descriptor is not valid") -> None:
        super().__init__(summary)
        self.reasons = [FakeReason(r) for r in reasons]
        self.error = FakeReason(summary)


class FakePackage:
    """Minimal stand-in that mirrors Frictionless's refusal shapes without importing it."""

    seen_basepaths: list[str | None] = []

    def __init__(
        self, descriptor: dict[str, Any], *, basepath: str | None = None
    ) -> None:
        self.__class__.seen_basepaths.append(basepath)
        reasons: list[str] = []
        if "resources" not in descriptor:
            reasons.append("'resources' is a required property")
        name = descriptor.get("name")
        if isinstance(name, str) and "!" in name:
            reasons.append(NOTE_BAD_NAME)
        resources = descriptor.get("resources")
        if isinstance(resources, list):
            for res in resources:
                if not isinstance(res, dict):
                    reasons.append("resource is not an object")
                    continue
                schema = res.get("schema")
                if isinstance(schema, dict) and isinstance(schema.get("fields"), list):
                    for field in schema["fields"]:
                        if not isinstance(field, dict):
                            continue
                        constraints = field.get("constraints") or {}
                        if field.get("type") == "date":
                            if "pattern" in constraints:
                                reasons.append(NOTE_DATE_PATTERN)
                            if "minLength" in constraints:
                                reasons.append(NOTE_DATE_MINLEN)
        if reasons:
            raise FakeFrictionlessError(reasons)


def make_descriptor(
    slug: str = "alpha",
    fields: list[dict[str, Any]] | None = None,
    *,
    include_name: bool = True,
) -> dict[str, Any]:
    if fields is None:
        fields = [
            {"name": "id", "type": "string"},
            {"name": "opened", "type": "date"},
            {"name": "closed", "type": "date"},
        ]
    doc: dict[str, Any] = {
        "resources": [
            {
                "name": slug,
                "path": f"{slug}.parquet",
                "schema": {"fields": fields},
            }
        ]
    }
    if include_name:
        doc["name"] = slug
    return doc


def make_entry(**overrides: Any) -> dict[str, Any]:
    entry: dict[str, Any] = {
        "package": "alpha",
        "pointer": "resources[name=alpha].schema.fields[name=opened]",
        "notes": [NOTE_DATE_PATTERN],
        "blocked_on": "Re-emit descriptor against updated schema generator.",
        "reason": "Date column carried a string pattern constraint.",
    }
    entry.update(overrides)
    return entry


class PointerTests(unittest.TestCase):
    def test_parse_and_render_named_pointer(self) -> None:
        ptr = "resources[name=alpha].schema.fields[name=opened]"
        steps = fv.parse_pointer(ptr)
        self.assertEqual(fv.render_pointer(steps), ptr)

    def test_parse_and_render_quoted_selectors_for_special_names(self) -> None:
        for res_name, field_name in [
            ("brew.v2", "opened"),
            ("alpha", "geo.lat"),
            ("brew.v2", "arr[0]"),
            ("alpha", 'a "quoted" \\ name'),
        ]:
            with self.subTest(res_name=res_name, field_name=field_name):
                steps = [
                    fv.Step("resources", res_name),
                    fv.Step("schema", None),
                    fv.Step("fields", field_name),
                ]
                rendered = fv.render_pointer(steps)
                self.assertEqual(fv.parse_pointer(rendered), steps)
                self.assertEqual(fv.canonical_pointer(rendered), rendered)

    def test_rejects_empty_and_index_form_pointers(self) -> None:
        for bad in (
            "",
            "   ",
            "resources[0].schema.fields[0]",
            "fields[id=1]",
            "a..b",
            "resources[name=].schema",
            'resources[name=""].schema',
            'resources[name="unterminated].schema',
            "resources[name=brew.v2].schema",
            "resources[name=alpha].",
            "resources[name=alpha]extra",
        ):
            with self.subTest(bad=bad):
                with self.assertRaises(fv.CheckError):
                    fv.parse_pointer(bad)

    def test_resolve_finds_named_element_and_refuses_missing_or_duplicate(self) -> None:
        doc = make_descriptor()
        target = fv.resolve(
            doc, fv.parse_pointer("resources[name=alpha].schema.fields[name=opened]")
        )
        self.assertEqual(target["name"], "opened")

        with self.assertRaises(fv.Unresolved):
            fv.resolve(doc, fv.parse_pointer("resources[name=alpha].schema.fields[name=missing]"))

        dup = make_descriptor(
            fields=[{"name": "opened", "type": "date"}, {"name": "opened", "type": "date"}]
        )
        with self.assertRaises(fv.Unresolved):
            fv.resolve(dup, fv.parse_pointer("resources[name=alpha].schema.fields[name=opened]"))


class RejectionsFileTests(unittest.TestCase):
    def setUp(self) -> None:
        self._tmp = tempfile.TemporaryDirectory(prefix="fv-unit-")
        self.addCleanup(self._tmp.cleanup)
        self.root = Path(self._tmp.name)

    def write_json(self, name: str, data: Any) -> Path:
        path = self.root / name
        path.write_text(json.dumps(data, indent=2) + "\n", encoding="utf-8")
        return path

    def test_version_mismatch_is_refused_naming_both_versions(self) -> None:
        path = self.write_json(
            "rejections.json", {"frictionless_version": "5.18.0", "rejections": []}
        )
        with self.assertRaises(fv.CheckError) as ctx:
            fv.read_rejections(path, INSTALLED)
        self.assertIn("5.18.0", str(ctx.exception))
        self.assertIn(INSTALLED, str(ctx.exception))

    def test_missing_file_and_malformed_top_level_refused(self) -> None:
        with self.assertRaises(fv.CheckError):
            fv.read_rejections(self.root / "nope.json", INSTALLED)

        bad_json = self.root / "bad.json"
        bad_json.write_text("{not json", encoding="utf-8")
        with self.assertRaises(fv.CheckError):
            fv.read_rejections(bad_json, INSTALLED)

        for payload in (
            [],
            {"rejections": []},
            {"frictionless_version": "  ", "rejections": []},
            {"frictionless_version": INSTALLED, "rejections": {}},
        ):
            path = self.write_json("r.json", payload)
            with self.assertRaises(fv.CheckError):
                fv.read_rejections(path, INSTALLED)

    def test_malformed_entries_refused(self) -> None:
        bad_entries: list[Any] = [
            "not-an-object",
            {k: v for k, v in make_entry().items() if k != "reason"},
            {k: v for k, v in make_entry().items() if k != "blocked_on"},
            {k: v for k, v in make_entry().items() if k != "package"},
            make_entry(reason="   "),
            make_entry(blocked_on=""),
            make_entry(notes=[]),
            make_entry(notes=[""]),
            make_entry(notes=[123]),
            make_entry(pointer=123),
            make_entry(pointer="resources[0].schema.fields[0]"),
        ]
        for bad in bad_entries:
            with self.subTest(bad=bad):
                path = self.write_json(
                    "r.json", {"frictionless_version": INSTALLED, "rejections": [bad]}
                )
                with self.assertRaises(fv.CheckError):
                    fv.read_rejections(path, INSTALLED)

    def test_duplicate_package_pointer_pair_refused(self) -> None:
        path = self.write_json(
            "r.json",
            {
                "frictionless_version": INSTALLED,
                "rejections": [
                    make_entry(),
                    make_entry(
                        pointer='resources[name="alpha"].schema.fields[name="opened"]'
                    ),
                ],
            },
        )
        with self.assertRaises(fv.CheckError) as ctx:
            fv.read_rejections(path, INSTALLED)
        self.assertIn("stated twice", str(ctx.exception))


class ValidateTests(unittest.TestCase):
    def setUp(self) -> None:
        self._tmp = tempfile.TemporaryDirectory(prefix="fv-validate-")
        self.addCleanup(self._tmp.cleanup)
        self.root = Path(self._tmp.name)

    def write_json(self, name: str, data: Any) -> Path:
        path = self.root / name
        path.write_text(json.dumps(data, indent=2) + "\n", encoding="utf-8")
        return path

    def run_validate(
        self, descriptor_path: Path, rejections_path: Path | None = None
    ) -> tuple[int, dict[str, Any], str]:
        buf = io.StringIO()
        status, findings = fv.validate(
            FakePackage,
            FakeFrictionlessError,
            descriptor_path,
            INSTALLED,
            rejections_path=rejections_path,
            stream=buf,
        )
        return status, findings, buf.getvalue()

    def test_clean_descriptor_passes_without_rejections(self) -> None:
        desc = self.write_json("datapackage.json", make_descriptor())
        status, findings, output = self.run_validate(desc)
        self.assertEqual(status, fv.EXIT_OK, output)
        self.assertTrue(findings["accepted"])
        self.assertIn("ACCEPTED  alpha", output)

    def test_unaccounted_field_refusal_fails_with_pointer_and_note(self) -> None:
        doc = make_descriptor(
            fields=[
                {"name": "id", "type": "string"},
                {"name": "opened", "type": "date", "constraints": {"pattern": "^[0-9]+$"}},
            ]
        )
        desc = self.write_json("datapackage.json", doc)
        status, findings, output = self.run_validate(desc)
        self.assertEqual(status, fv.EXIT_REFUSED, output)
        self.assertFalse(findings["accepted"])
        self.assertIn("resources[name=alpha].schema.fields[name=opened]", output)
        self.assertIn(NOTE_DATE_PATTERN, output)

    def test_accounted_refusal_passes_and_is_still_reported(self) -> None:
        doc = make_descriptor(
            fields=[
                {"name": "opened", "type": "date", "constraints": {"pattern": "^[0-9]+$"}},
            ]
        )
        desc = self.write_json("datapackage.json", doc)
        rej = self.write_json(
            "rejections.json",
            {"frictionless_version": INSTALLED, "rejections": [make_entry()]},
        )
        status, _, output = self.run_validate(desc, rej)
        self.assertEqual(status, fv.EXIT_OK, output)
        self.assertIn("REFUSED   alpha", output)
        self.assertIn("resources[name=alpha].schema.fields[name=opened]", output)
        self.assertIn("0 fault(s)", output)

    def test_refusal_moved_to_another_field_with_same_note_fails_both_ways(self) -> None:
        doc = make_descriptor(
            fields=[
                {"name": "opened", "type": "date"},
                {"name": "closed", "type": "date", "constraints": {"pattern": "^[0-9]+$"}},
            ]
        )
        desc = self.write_json("datapackage.json", doc)
        rej = self.write_json(
            "rejections.json",
            {"frictionless_version": INSTALLED, "rejections": [make_entry()]},
        )
        status, findings, output = self.run_validate(desc, rej)
        self.assertEqual(status, fv.EXIT_REFUSED, output)
        self.assertEqual(len(findings["faults"]), 2)
        self.assertIn("fields[name=closed]", output)
        self.assertIn("no longer raises here", output)

    def test_stale_entry_on_now_accepted_package_fails(self) -> None:
        desc = self.write_json("datapackage.json", make_descriptor())
        rej = self.write_json(
            "rejections.json",
            {"frictionless_version": INSTALLED, "rejections": [make_entry()]},
        )
        status, _, output = self.run_validate(desc, rej)
        self.assertEqual(status, fv.EXIT_REFUSED, output)
        self.assertIn("ACCEPTS alpha now", output)

    def test_subset_notes_in_entry_fails(self) -> None:
        doc = make_descriptor(
            fields=[
                {
                    "name": "opened",
                    "type": "date",
                    "constraints": {"pattern": "^[0-9]+$", "minLength": 10},
                }
            ]
        )
        desc = self.write_json("datapackage.json", doc)
        rej = self.write_json(
            "rejections.json",
            {"frictionless_version": INSTALLED, "rejections": [make_entry()]},
        )
        status, _, output = self.run_validate(desc, rej)
        self.assertEqual(status, fv.EXIT_REFUSED, output)
        self.assertIn("the entry pins", output)
        self.assertIn(NOTE_DATE_MINLEN, output)

    def test_entry_for_other_package_in_shared_rejections_file_is_ignored(self) -> None:
        desc = self.write_json("datapackage.json", make_descriptor("alpha"))
        rej = self.write_json(
            "rejections.json",
            {
                "frictionless_version": INSTALLED,
                "rejections": [
                    make_entry(
                        package="beta",
                        pointer="resources[name=beta].schema.fields[name=opened]",
                    )
                ],
            },
        )
        status, _, output = self.run_validate(desc, rej)
        self.assertEqual(status, fv.EXIT_OK, output)
        self.assertIn("0 stated rejection(s)", output)

    def test_package_level_refusal_attributed_to_package(self) -> None:
        doc = make_descriptor("BAD!")
        desc = self.write_json("datapackage.json", doc)
        status, findings, output = self.run_validate(desc)
        self.assertEqual(status, fv.EXIT_REFUSED, output)
        self.assertIn("", findings["refused"])
        self.assertIn("(package)", output)
        self.assertIn(NOTE_BAD_NAME, output)

        rej = self.write_json(
            "rejections.json",
            {
                "frictionless_version": INSTALLED,
                "rejections": [
                    make_entry(package="BAD!", pointer="", notes=[NOTE_BAD_NAME])
                ],
            },
        )
        status, _, output = self.run_validate(desc, rej)
        self.assertEqual(status, fv.EXIT_OK, output)

    def test_duplicate_field_name_does_not_silently_drop_refusals(self) -> None:
        doc = make_descriptor(
            fields=[
                {"name": "dup", "type": "date", "constraints": {"pattern": "^[0-9]+$"}},
                {"name": "dup", "type": "date", "constraints": {"minLength": 10}},
            ]
        )
        desc = self.write_json("datapackage.json", doc)
        status, findings, _ = self.run_validate(desc)
        self.assertEqual(status, fv.EXIT_REFUSED)
        # Ambiguous name stays at package level with both notes preserved.
        self.assertEqual(
            findings["refused"][""], sorted([NOTE_DATE_PATTERN, NOTE_DATE_MINLEN])
        )

    def test_unnamed_descriptor_with_non_empty_rejections_is_a_fault(self) -> None:
        desc = self.write_json("datapackage.json", make_descriptor(include_name=False))
        rej = self.write_json(
            "rejections.json",
            {"frictionless_version": INSTALLED, "rejections": [make_entry()]},
        )
        with self.assertRaises(fv.CheckError) as ctx:
            self.run_validate(desc, rej)
        self.assertIn("declares no `name`", str(ctx.exception))

    def test_unnamed_descriptor_with_empty_rejections_still_checks_version(self) -> None:
        desc = self.write_json("datapackage.json", make_descriptor(include_name=False))
        rej_ok = self.write_json(
            "ok.json", {"frictionless_version": INSTALLED, "rejections": []}
        )
        status, _, _ = self.run_validate(desc, rej_ok)
        self.assertEqual(status, fv.EXIT_OK)

        rej_bad = self.write_json(
            "bad.json", {"frictionless_version": "5.18.0", "rejections": []}
        )
        with self.assertRaises(fv.CheckError):
            self.run_validate(desc, rej_bad)

    def test_dotted_resource_and_field_names_match_rejection_entries(self) -> None:
        for res_name, field_name, expected_ptr in [
            (
                "brew.v2",
                "opened",
                'resources[name="brew.v2"].schema.fields[name=opened]',
            ),
            (
                "alpha",
                "geo.lat",
                'resources[name=alpha].schema.fields[name="geo.lat"]',
            ),
            (
                "brew.v2",
                "arr[0]",
                'resources[name="brew.v2"].schema.fields[name="arr[0]"]',
            ),
        ]:
            with self.subTest(res_name=res_name, field_name=field_name):
                doc = {
                    "name": "alpha",
                    "resources": [
                        {
                            "name": res_name,
                            "path": f"{res_name}.parquet",
                            "schema": {
                                "fields": [
                                    {
                                        "name": field_name,
                                        "type": "date",
                                        "constraints": {"pattern": "^[0-9]+$"},
                                    }
                                ]
                            },
                        }
                    ],
                }
                desc = self.write_json("datapackage.json", doc)
                status, findings, output = self.run_validate(desc)
                self.assertEqual(status, fv.EXIT_REFUSED, output)
                self.assertIn(expected_ptr, findings["refused"])

                rej = self.write_json(
                    "rejections.json",
                    {
                        "frictionless_version": INSTALLED,
                        "rejections": [make_entry(pointer=expected_ptr)],
                    },
                )
                status, _, output = self.run_validate(desc, rej)
                self.assertEqual(status, fv.EXIT_OK, output)
                self.assertIn("0 fault(s)", output)

    def test_validate_passes_descriptor_parent_as_basepath(self) -> None:
        sub = self.root / "nested"
        sub.mkdir()
        desc = sub / "datapackage.json"
        desc.write_text(json.dumps(make_descriptor()) + "\n", encoding="utf-8")
        FakePackage.seen_basepaths.clear()
        status, _, output = self.run_validate(desc)
        self.assertEqual(status, fv.EXIT_OK, output)
        self.assertEqual(FakePackage.seen_basepaths, [str(sub)])

    def test_fallback_to_error_note_when_reasons_empty(self) -> None:
        class SummaryOnlyPackage:
            def __init__(self, _descriptor: dict[str, Any]) -> None:
                raise FakeFrictionlessError([], summary="summary-level failure")

        notes = fv.refusal_notes(SummaryOnlyPackage, FakeFrictionlessError, {"name": "p"})
        self.assertEqual(notes, ["summary-level failure"])


if __name__ == "__main__":
    unittest.main()
