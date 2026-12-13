# /// script
# requires-python = ">=3.10"
# dependencies = ["frictionless==5.19.0"]
# ///
"""End-to-end tests for frictionless_validate.py against real frictionless==5.19.0.

Run under uv:
    uv run operators/frictionless_validate/test_frictionless_validate_e2e.py

Nothing here touches the network at test time: `Package(dict)` validates the
descriptor without opening resource paths.
"""

from __future__ import annotations

import json
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from typing import Any

import frictionless

SCRIPT = Path(__file__).resolve().parent / "frictionless_validate.py"
INSTALLED = frictionless.__version__

EXIT_OK = 0
EXIT_REFUSED = 1
EXIT_ERROR = 2

DATE_PATTERN = "^[0-9]{4}-[0-9]{2}-[0-9]{2}$"
NOTE_PATTERN_ON_DATE = 'constraint "pattern" is not supported by type "date"'
NOTE_PATTERN_ON_INTEGER = 'constraint "pattern" is not supported by type "integer"'
NOTE_MINLENGTH_ON_DATE = 'constraint "minLength" is not supported by type "date"'


def field(name: str, type_: str = "string", **extra: Any) -> dict[str, Any]:
    out: dict[str, Any] = {"name": name, "type": type_, "description": "A column."}
    out.update(extra)
    return out


def package(slug: str, fields: list[dict[str, Any]]) -> dict[str, Any]:
    return {
        "name": slug,
        "resources": [
            {
                "name": slug,
                "path": f"https://example.invalid/{slug}.parquet",
                "schema": {"fields": fields},
            }
        ],
    }


def clean(slug: str = "alpha") -> dict[str, Any]:
    return package(
        slug,
        [
            field("legal_name", constraints={"minLength": 1, "maxLength": 500}),
            field("opened", "date"),
            field("closed", "date"),
        ],
    )


def field_pointer(slug: str, name: str) -> str:
    return f"resources[name={slug}].schema.fields[name={name}]"


def rejection_entry(**overrides: Any) -> dict[str, Any]:
    entry: dict[str, Any] = {
        "package": "alpha",
        "pointer": field_pointer("alpha", "opened"),
        "notes": [NOTE_PATTERN_ON_DATE],
        "blocked_on": "Re-emit descriptor against corrected constraint routing.",
        "reason": "Date field carried a string pattern constraint.",
    }
    entry.update(overrides)
    return entry


class FrictionlessValidateE2E(unittest.TestCase):
    def setUp(self) -> None:
        self._tmp = tempfile.TemporaryDirectory(prefix="fv-e2e-")
        self.addCleanup(self._tmp.cleanup)
        self.root = Path(self._tmp.name)

    def write_json(self, name: str, data: Any) -> Path:
        path = self.root / name
        path.write_text(json.dumps(data, indent=2) + "\n", encoding="utf-8")
        return path

    def run_script(
        self, descriptor: Path, rejections: Path | None = None
    ) -> subprocess.CompletedProcess[str]:
        cmd = [sys.executable, str(SCRIPT), "--descriptor", str(descriptor)]
        if rejections is not None:
            cmd.extend(["--rejections", str(rejections)])
        return subprocess.run(cmd, capture_output=True, text=True)

    def with_date_pattern(self, slug: str, column: str) -> dict[str, Any]:
        doc = clean(slug)
        target = next(
            f for f in doc["resources"][0]["schema"]["fields"] if f["name"] == column
        )
        target["constraints"] = {"pattern": DATE_PATTERN}
        return doc

    def test_clean_descriptor_is_accepted_without_rejections(self) -> None:
        desc = self.write_json("datapackage.json", clean())
        res = self.run_script(desc)
        self.assertEqual(res.returncode, EXIT_OK, res.stderr)
        self.assertIn("ACCEPTED  alpha", res.stderr)
        self.assertEqual(res.stdout, "")

    def test_resource_without_schema_follows_frictionless_standard(self) -> None:
        desc = self.write_json(
            "datapackage.json",
            {"name": "raw", "resources": [{"name": "raw", "path": "raw.csv"}]},
        )
        res = self.run_script(desc)
        self.assertEqual(res.returncode, EXIT_OK, res.stderr)

    def test_pattern_on_date_fails_naming_field_pointer_and_note(self) -> None:
        desc = self.write_json("datapackage.json", self.with_date_pattern("alpha", "opened"))
        res = self.run_script(desc)
        self.assertEqual(res.returncode, EXIT_REFUSED, res.stderr)
        self.assertIn("REFUSED   alpha", res.stderr)
        self.assertIn(f"{field_pointer('alpha', 'opened')}: {NOTE_PATTERN_ON_DATE}", res.stderr)

    def test_pattern_on_integer_fails_naming_field_pointer_and_note(self) -> None:
        desc = self.write_json(
            "datapackage.json",
            package("alpha", [field("cik", "integer", constraints={"pattern": "^[0-9]+$"})]),
        )
        res = self.run_script(desc)
        self.assertEqual(res.returncode, EXIT_REFUSED, res.stderr)
        self.assertIn(f"{field_pointer('alpha', 'cik')}: {NOTE_PATTERN_ON_INTEGER}", res.stderr)

    def test_accounted_refusal_passes_and_still_prints_refusal(self) -> None:
        desc = self.write_json("datapackage.json", self.with_date_pattern("alpha", "opened"))
        rej = self.write_json(
            "rejections.json",
            {"frictionless_version": INSTALLED, "rejections": [rejection_entry()]},
        )
        res = self.run_script(desc, rej)
        self.assertEqual(res.returncode, EXIT_OK, res.stderr)
        self.assertIn("REFUSED   alpha", res.stderr)
        self.assertIn(f"{field_pointer('alpha', 'opened')}: {NOTE_PATTERN_ON_DATE}", res.stderr)
        self.assertIn("0 fault(s)", res.stderr)

    def test_refusal_moving_to_sibling_date_field_is_caught(self) -> None:
        desc = self.write_json("datapackage.json", self.with_date_pattern("alpha", "closed"))
        rej = self.write_json(
            "rejections.json",
            {"frictionless_version": INSTALLED, "rejections": [rejection_entry()]},
        )
        res = self.run_script(desc, rej)
        self.assertEqual(res.returncode, EXIT_REFUSED, res.stderr)
        self.assertIn(field_pointer("alpha", "closed"), res.stderr)
        self.assertIn("no longer raises here", res.stderr)

    def test_stale_entry_fails_when_fix_lands(self) -> None:
        desc = self.write_json("datapackage.json", clean())
        rej = self.write_json(
            "rejections.json",
            {"frictionless_version": INSTALLED, "rejections": [rejection_entry()]},
        )
        res = self.run_script(desc, rej)
        self.assertEqual(res.returncode, EXIT_REFUSED, res.stderr)
        self.assertIn("ACCEPTS alpha now", res.stderr)

    def test_field_inserted_above_keeps_pin_live_while_rename_fails(self) -> None:
        doc = self.with_date_pattern("alpha", "opened")
        doc["resources"][0]["schema"]["fields"].insert(0, field("inserted"))
        desc = self.write_json("datapackage.json", doc)
        rej = self.write_json(
            "rejections.json",
            {"frictionless_version": INSTALLED, "rejections": [rejection_entry()]},
        )
        res = self.run_script(desc, rej)
        self.assertEqual(res.returncode, EXIT_OK, res.stderr)

        # Rename the pinned field: pointer now names nothing in the descriptor.
        for f in doc["resources"][0]["schema"]["fields"]:
            if f["name"] == "opened":
                f["name"] = "opened_at"
        desc = self.write_json("datapackage.json", doc)
        res = self.run_script(desc, rej)
        self.assertEqual(res.returncode, EXIT_REFUSED, res.stderr)
        self.assertIn("names nothing in the descriptor", res.stderr)

    def test_subset_notes_entry_fails(self) -> None:
        doc = self.with_date_pattern("alpha", "opened")
        target = next(
            f for f in doc["resources"][0]["schema"]["fields"] if f["name"] == "opened"
        )
        target["constraints"]["minLength"] = 10
        desc = self.write_json("datapackage.json", doc)
        rej = self.write_json(
            "rejections.json",
            {"frictionless_version": INSTALLED, "rejections": [rejection_entry()]},
        )
        res = self.run_script(desc, rej)
        self.assertEqual(res.returncode, EXIT_REFUSED, res.stderr)
        self.assertIn(NOTE_MINLENGTH_ON_DATE, res.stderr)

    def test_package_level_refusal_reported_against_package(self) -> None:
        doc = clean()
        doc["name"] = "INVALID NAME!"
        desc = self.write_json("datapackage.json", doc)
        res = self.run_script(desc)
        self.assertEqual(res.returncode, EXIT_REFUSED, res.stderr)
        self.assertIn("(package):", res.stderr)

    def test_version_mismatch_is_refused_with_exit_2_naming_both_versions(self) -> None:
        desc = self.write_json("datapackage.json", clean())
        rej = self.write_json(
            "rejections.json",
            {"frictionless_version": "5.18.0", "rejections": []},
        )
        res = self.run_script(desc, rej)
        self.assertEqual(res.returncode, EXIT_ERROR, res.stderr)
        self.assertIn("5.18.0", res.stderr)
        self.assertIn(INSTALLED, res.stderr)

    def test_missing_resources_refused_by_frictionless(self) -> None:
        desc = self.write_json("datapackage.json", {"name": "alpha"})
        res = self.run_script(desc)
        self.assertEqual(res.returncode, EXIT_REFUSED, res.stderr)
        self.assertIn("'resources' is a required property", res.stderr)

    def test_dotted_resource_and_field_names_can_be_listed_in_rejections(self) -> None:
        doc = {
            "name": "alpha",
            "resources": [
                {
                    "name": "brew.v2",
                    "path": "https://example.invalid/brew.v2.parquet",
                    "schema": {
                        "fields": [
                            field(
                                "geo.date",
                                "date",
                                constraints={"pattern": DATE_PATTERN},
                            )
                        ]
                    },
                }
            ],
        }
        desc = self.write_json("datapackage.json", doc)
        expected_ptr = 'resources[name="brew.v2"].schema.fields[name="geo.date"]'
        res = self.run_script(desc)
        self.assertEqual(res.returncode, EXIT_REFUSED, res.stderr)
        self.assertIn(expected_ptr, res.stderr)

        rej = self.write_json(
            "rejections.json",
            {
                "frictionless_version": INSTALLED,
                "rejections": [rejection_entry(pointer=expected_ptr)],
            },
        )
        res = self.run_script(desc, rej)
        self.assertEqual(res.returncode, EXIT_OK, res.stderr)
        self.assertIn("0 fault(s)", res.stderr)

    def test_relative_sibling_schema_resolves_from_descriptor_directory(self) -> None:
        sub = self.root / "build"
        sub.mkdir()
        (sub / "breweries.schema.json").write_text(
            json.dumps({"fields": [field("id"), field("opened", "date")]}),
            encoding="utf-8",
        )
        desc = sub / "datapackage.json"
        desc.write_text(
            json.dumps(
                {
                    "name": "breweries",
                    "resources": [
                        {
                            "name": "breweries",
                            "path": "breweries.parquet",
                            "schema": "breweries.schema.json",
                        }
                    ],
                }
            )
            + "\n",
            encoding="utf-8",
        )
        # Run from a directory other than `sub` to verify relative lookup uses
        # the descriptor's own directory rather than the process working dir.
        res = subprocess.run(
            [sys.executable, str(SCRIPT), "--descriptor", str(desc)],
            cwd=str(self.root),
            capture_output=True,
            text=True,
        )
        self.assertEqual(res.returncode, EXIT_OK, res.stderr)
        self.assertIn("ACCEPTED  breweries", res.stderr)

    def test_unreadable_or_non_object_descriptor_exits_2(self) -> None:
        res = self.run_script(self.root / "missing.json")
        self.assertEqual(res.returncode, EXIT_ERROR, res.stderr)

        arr = self.write_json("array.json", [1, 2, 3])
        res = self.run_script(arr)
        self.assertEqual(res.returncode, EXIT_ERROR, res.stderr)


if __name__ == "__main__":
    unittest.main()
