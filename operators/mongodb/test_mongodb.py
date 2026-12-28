"""Unit tests for operators/mongodb/mongodb.py (no live server or pymongo needed)."""

from __future__ import annotations

import base64
import datetime
import decimal
import json
import os
import sys
import tempfile
import unittest
import uuid

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import mongodb  # noqa: E402


class FakeObjectId:
    def __init__(self, hex_str: str) -> None:
        self._hex = hex_str

    def __str__(self) -> str:
        return self._hex


FakeObjectId.__name__ = "ObjectId"


class FakeRegex:
    def __init__(self, pattern: str, flags: str) -> None:
        self.pattern = pattern
        self.flags = flags


FakeRegex.__name__ = "Regex"


class FakeTimestamp:
    def __init__(self, time_val: int, inc: int) -> None:
        self.time = time_val
        self.inc = inc


FakeTimestamp.__name__ = "Timestamp"


class PipelineValidationTests(unittest.TestCase):
    def test_read_only_pipeline_accepted(self) -> None:
        pipe = [
            {"$match": {"status": "open"}},
            {"$project": {"_id": 0, "name": "$customer.name", "total": {"$sum": "$items.amount"}}},
            {"$sort": {"name": 1}},
        ]
        self.assertEqual(mongodb.validate_pipeline(pipe), pipe)

    def test_top_level_out_and_merge_refused(self) -> None:
        for stage in ({"$out": "target"}, {"$merge": {"into": "target"}}):
            with self.assertRaises(mongodb.MongoOpError) as ctx:
                mongodb.validate_pipeline([{"$match": {}}, stage])
            self.assertEqual(ctx.exception.code, "refused")
            self.assertIn("writes to the database", ctx.exception.message)

    def test_nested_out_or_merge_in_facet_union_with_or_lookup_refused(self) -> None:
        cases = [
            [{"$facet": {"a": [{"$match": {}}, {"$out": "evil"}]}}],
            [{"$facet": {"b": [{"$merge": {"into": "evil"}}]}}],
            [{"$unionWith": {"coll": "other", "pipeline": [{"$out": "evil"}]}}],
            [{"$unionWith": {"coll": "other", "pipeline": [{"$merge": "evil"}]}}],
            [{"$lookup": {"from": "other", "pipeline": [{"$out": "evil"}], "as": "x"}}],
            [{"$OUT": "upper_case_attempt"}],
        ]
        for pipe in cases:
            with self.assertRaises(mongodb.MongoOpError) as ctx:
                mongodb.validate_pipeline(pipe)
            self.assertEqual(ctx.exception.code, "refused")

    def test_non_list_or_non_object_stage_refused(self) -> None:
        for bad in ({"$match": {}}, ["$match"], [{}]):
            with self.assertRaises(mongodb.MongoOpError) as ctx:
                mongodb.validate_pipeline(bad)
            self.assertEqual(ctx.exception.code, "refused")


class BsonConversionAndSchemaTests(unittest.TestCase):
    def test_bson_to_json_preserves_nesting_and_converts_special_types(self) -> None:
        uid = uuid.UUID("12345678-1234-5678-1234-567812345678")
        doc = {
            "_id": FakeObjectId("507f1f77bcf86cd799439011"),
            "flag": True,
            "count": 42,
            "bad_float": float("nan"),
            "when": datetime.datetime(2026, 12, 28, 10, 30, 0),
            "price": decimal.Decimal("19.95"),
            "raw": b"abc",
            "uid": uid,
            "re": FakeRegex("^foo", "i"),
            "ts": FakeTimestamp(1700000000, 2),
            "nested": {"city": "Sydney", "tags": ["a", "b"]},
        }
        converted = mongodb.bson_to_json(doc)
        self.assertEqual(converted["_id"], "507f1f77bcf86cd799439011")
        self.assertIs(converted["flag"], True)
        self.assertEqual(converted["count"], 42)
        self.assertIsNone(converted["bad_float"])
        self.assertEqual(converted["when"], "2026-12-28T10:30:00+00:00")
        self.assertEqual(converted["price"], "19.95")
        self.assertEqual(converted["raw"], base64.b64encode(b"abc").decode("ascii"))
        self.assertEqual(converted["uid"], str(uid))
        self.assertEqual(converted["re"], "/^foo/i")
        self.assertEqual(converted["ts"], "1700000000:2")
        self.assertEqual(converted["nested"], {"city": "Sydney", "tags": ["a", "b"]})

    def test_summarize_columns_detects_mixed_types_and_nullability(self) -> None:
        docs = [
            {
                "_id": FakeObjectId("507f1f77bcf86cd799439011"),
                "name": "Ann",
                "amount": 10,
                "addr": {"city": "Sydney"},
                "tags": ["vip"],
                "mixed": 42,
            },
            {
                "_id": FakeObjectId("507f1f77bcf86cd799439012"),
                "name": "Bo",
                "amount": 12.5,
                "addr": {"city": "Melbourne"},
                "tags": ["new"],
                "mixed": "pending",
                "note": "optional",
            },
        ]
        cols = {c["name"]: c for c in mongodb.summarize_columns(docs)}
        self.assertEqual(cols["_id"]["type"], "objectId")
        self.assertTrue(cols["_id"]["as_text"])
        self.assertFalse(cols["_id"]["nullable"])
        self.assertEqual(cols["amount"]["type"], "double")
        self.assertFalse(cols["amount"]["as_text"])
        self.assertEqual(cols["addr"]["type"], "object")
        self.assertEqual(cols["tags"]["type"], "array")
        self.assertEqual(cols["mixed"]["type"], "mixed")
        self.assertTrue(cols["mixed"]["as_text"])
        self.assertTrue(cols["note"]["nullable"])


class AtomicJsonlAndKeysTests(unittest.TestCase):
    def test_write_jsonl_atomic_writes_and_leaves_no_part_file(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            out = os.path.join(tmp, "rows.jsonl")
            n = mongodb.write_jsonl_atomic(
                [{"a": 1, "nested": {"x": [1, 2]}}, {"a": 2, "nested": {"x": []}}],
                out,
            )
            self.assertEqual(n, 2)
            self.assertTrue(os.path.exists(out))
            self.assertFalse(os.path.exists(out + ".part"))
            with open(out, encoding="utf-8") as fh:
                lines = fh.read().splitlines()
            self.assertEqual(len(lines), 2)
            self.assertEqual(json.loads(lines[0]), {"a": 1, "nested": {"x": [1, 2]}})

    def test_write_jsonl_atomic_cleans_up_part_file_on_error(self) -> None:
        def failing_iter():
            yield {"a": 1}
            raise RuntimeError("boom")

        with tempfile.TemporaryDirectory() as tmp:
            out = os.path.join(tmp, "rows.jsonl")
            with self.assertRaises(RuntimeError):
                mongodb.write_jsonl_atomic(failing_iter(), out)
            self.assertFalse(os.path.exists(out))
            self.assertFalse(os.path.exists(out + ".part"))

    def test_validate_add_new_keys_refuses_null_and_duplicate(self) -> None:
        mongodb.validate_add_new_keys([{"id": 1}, {"id": 2}], ["id"])
        with self.assertRaises(mongodb.MongoOpError) as ctx:
            mongodb.validate_add_new_keys([{"id": 1}, {"id": None}], ["id"])
        self.assertEqual(ctx.exception.code, "refused")
        with self.assertRaises(mongodb.MongoOpError) as ctx:
            mongodb.validate_add_new_keys([{"id": 1}, {"id": 1}], ["id"])
        self.assertEqual(ctx.exception.code, "refused")


class ConnectionAndScrubTests(unittest.TestCase):
    def test_build_client_kwargs_standard_and_srv(self) -> None:
        uri, kw = mongodb.build_client_kwargs(
            {
                "host": "127.0.0.1",
                "port": 27018,
                "database": "arc_test",
                "user": "arc",
                "password": "secret",
                "auth_source": "admin",
                "replica_set": "rs0",
                "tls": True,
                "srv": False,
            },
            5000,
        )
        self.assertIsNone(uri)
        self.assertEqual(kw["host"], "127.0.0.1")
        self.assertEqual(kw["port"], 27018)
        self.assertEqual(kw["username"], "arc")
        self.assertEqual(kw["password"], "secret")
        self.assertEqual(kw["authSource"], "admin")
        self.assertEqual(kw["replicaSet"], "rs0")
        self.assertTrue(kw["tls"])

        uri_srv, kw_srv = mongodb.build_client_kwargs(
            {"host": "cluster.example.net", "database": "app", "srv": True},
            5000,
        )
        self.assertEqual(uri_srv, "mongodb+srv://cluster.example.net/")
        self.assertNotIn("port", kw_srv)

    def test_srv_with_port_or_inline_creds_in_host_refused(self) -> None:
        with self.assertRaises(mongodb.MongoOpError):
            mongodb.build_client_kwargs(
                {"host": "cluster.example.net", "port": 27017, "database": "app", "srv": True},
                5000,
            )
        with self.assertRaises(mongodb.MongoOpError):
            mongodb.build_client_kwargs(
                {"host": "user:pw@host", "database": "app"},
                5000,
            )

    def test_scrub_redacts_password(self) -> None:
        self.assertEqual(
            mongodb.scrub("auth failed for s3cr3t!", ["s3cr3t!"]),
            "auth failed for ***REDACTED***",
        )

    def test_unbounded_timeout_sets_no_socket_timeout(self) -> None:
        _, kw = mongodb.build_client_kwargs(
            {"host": "127.0.0.1", "port": 27018, "database": "arc_test"},
            None,
        )
        self.assertNotIn("socketTimeoutMS", kw)
        self.assertEqual(kw["serverSelectionTimeoutMS"], mongodb.DEFAULT_CONNECT_TIMEOUT_MS)


class DuckDbTypeConversionTests(unittest.TestCase):
    def test_typed_columns_preserve_dates_decimals_blobs_uuids_and_keep_plain_strings(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            path = os.path.join(tmp, "rows.jsonl")
            row = {
                "d": "2026-12-28",
                "ts": "2026-12-28 10:30:00",
                "tstz": "2026-12-28 10:30:00+00",
                "amount": "12345678901234.5678",
                "raw": base64.b64encode(b"\x00\x01\xff").decode("ascii"),
                "uid": "12345678-1234-5678-1234-567812345678",
                "looks_like_date": "2026-12-28",
                "nested": {"when": "2026-12-28 00:00:00", "price": 19.95},
                "dates": ["2026-01-01", "2026-01-02"],
            }
            with open(path, "w", encoding="utf-8") as fh:
                fh.write(json.dumps(row) + "\n")

            col_types = {
                "d": "DATE",
                "ts": "TIMESTAMP",
                "tstz": "TIMESTAMP WITH TIME ZONE",
                "amount": "DECIMAL(18,4)",
                "raw": "BLOB",
                "uid": "UUID",
                "looks_like_date": "VARCHAR",
                "nested": "STRUCT(when TIMESTAMP, price DECIMAL(10,2))",
                "dates": "DATE[]",
            }
            docs = mongodb.read_jsonl_documents(path, column_types=col_types)
            self.assertEqual(len(docs), 1)
            doc = docs[0]
            self.assertEqual(
                doc["d"],
                datetime.datetime(2026, 12, 28, 0, 0, 0, tzinfo=datetime.timezone.utc),
            )
            self.assertEqual(
                doc["ts"],
                datetime.datetime(2026, 12, 28, 10, 30, 0, tzinfo=datetime.timezone.utc),
            )
            self.assertEqual(
                doc["tstz"],
                datetime.datetime(2026, 12, 28, 10, 30, 0, tzinfo=datetime.timezone.utc),
            )
            self.assertEqual(str(doc["amount"]), "12345678901234.5678")
            self.assertEqual(bytes(doc["raw"]), b"\x00\x01\xff")
            self.assertEqual(doc["uid"], uuid.UUID("12345678-1234-5678-1234-567812345678"))
            self.assertIsInstance(doc["looks_like_date"], str)
            self.assertEqual(doc["looks_like_date"], "2026-12-28")
            self.assertEqual(
                doc["nested"]["when"],
                datetime.datetime(2026, 12, 28, 0, 0, 0, tzinfo=datetime.timezone.utc),
            )
            self.assertEqual(str(doc["nested"]["price"]), "19.95")
            self.assertEqual(
                doc["dates"],
                [
                    datetime.datetime(2026, 1, 1, 0, 0, 0, tzinfo=datetime.timezone.utc),
                    datetime.datetime(2026, 1, 2, 0, 0, 0, tzinfo=datetime.timezone.utc),
                ],
            )

    def test_hugeint_outside_bson_int64_range_refused(self) -> None:
        with self.assertRaises(mongodb.MongoOpError) as ctx:
            mongodb.convert_value_by_type(1 << 80, "HUGEINT")
        self.assertEqual(ctx.exception.code, "refused")


if __name__ == "__main__":
    unittest.main()
