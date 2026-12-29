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
        self.assertEqual(kw["datetime_conversion"], "DATETIME_AUTO")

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

    def test_validate_add_new_keys_truncates_datetimes_to_bson_milliseconds(self) -> None:
        t1 = datetime.datetime(2026, 12, 28, 10, 30, 0, 123100, tzinfo=datetime.timezone.utc)
        t2 = datetime.datetime(2026, 12, 28, 10, 30, 0, 123900, tzinfo=datetime.timezone.utc)
        t3 = datetime.datetime(2026, 12, 28, 10, 30, 0, 124000, tzinfo=datetime.timezone.utc)
        # Same millisecond collides in BSON Date and must be refused.
        with self.assertRaises(mongodb.MongoOpError) as ctx:
            mongodb.validate_add_new_keys([{"at": t1}, {"at": t2}], ["at"])
        self.assertEqual(ctx.exception.code, "refused")
        # Also inside nested structs.
        with self.assertRaises(mongodb.MongoOpError) as ctx:
            mongodb.validate_add_new_keys(
                [{"k": {"at": t1}}, {"k": {"at": t2}}],
                ["k"],
            )
        self.assertEqual(ctx.exception.code, "refused")
        # Distinct milliseconds are accepted.
        mongodb.validate_add_new_keys([{"at": t1}, {"at": t3}], ["at"])

    def test_validate_mongodb_field_names_refuses_dots_and_leading_dollar(self) -> None:
        mongodb.validate_mongodb_field_names({"sku": "VARCHAR"}, [{"sku": "A"}])
        for bad in ("a.b", "$price"):
            with self.assertRaises(mongodb.MongoOpError) as ctx:
                mongodb.validate_mongodb_field_names({bad: "VARCHAR"}, [])
            self.assertEqual(ctx.exception.code, "refused")
            self.assertIn(bad, ctx.exception.message)
            with self.assertRaises(mongodb.MongoOpError) as ctx:
                mongodb.validate_mongodb_field_names({}, [{bad: 1}])
            self.assertEqual(ctx.exception.code, "refused")
            self.assertIn(bad, ctx.exception.message)


class FakeUpdateOne:
    def __init__(self, flt: dict, update: dict, upsert: bool = False) -> None:
        self.filter = flt
        self.update = update
        self.upsert = upsert


class FakeCollection:
    def __init__(
        self,
        initial: list[dict],
        fail_after_inserts: int | None = None,
        fail_delete: bool = False,
    ) -> None:
        self.docs = [dict(d) for d in initial]
        self.fail_after_inserts = fail_after_inserts
        self.fail_delete = fail_delete

    def bulk_write(self, ops: list[FakeUpdateOne], ordered: bool = True) -> object:
        inserts_done = 0
        for op in ops:
            doc = dict(op.update["$setOnInsert"])
            matched = any(
                all(existing.get(k) == v for k, v in op.filter.items())
                for existing in self.docs
            )
            if not matched:
                self.docs.append(doc)
                inserts_done += 1
                if self.fail_after_inserts is not None and inserts_done >= self.fail_after_inserts:
                    raise RuntimeError("simulated connection drop mid-batch")

        class _Res:
            upserted_count = inserts_done
            matched_count = len(ops) - inserts_done
            upserted_ids: dict = {}

        return _Res()

    def delete_many(self, flt: dict) -> None:
        if self.fail_delete:
            raise RuntimeError("server still unreachable")
        to_remove = list(flt["_id"]["$in"])
        self.docs = [d for d in self.docs if d.get("_id") not in to_remove]


class FakeBulkWriteError(Exception):
    def __init__(self, message: str, upserted: list[dict]) -> None:
        super().__init__(message)
        self.details = {"upserted": upserted}


FakeBulkWriteError.__name__ = "BulkWriteError"


class StandaloneAddNewRollbackTests(unittest.TestCase):
    def test_in_flight_batch_disconnect_deletes_generated_rows_and_keeps_existing(self) -> None:
        existing = {"_id": "pre-existing", "sku": "A"}
        coll = FakeCollection([existing], fail_after_inserts=1)
        counter = iter(["gen-1", "gen-2"])
        progress: list[str] = []
        with self.assertRaises(RuntimeError):
            mongodb._add_new_standalone(
                coll,
                [{"sku": "B"}, {"sku": "C"}],
                ["sku"],
                None,
                "orders",
                make_object_id=lambda: next(counter),
                make_update_one=FakeUpdateOne,
                emit_progress=progress.append,
            )
        # Generated doc from the interrupted in-flight batch was deleted; pre-existing kept.
        self.assertEqual(coll.docs, [existing])
        self.assertEqual(progress, ["standalone_writing", "rollback_complete"])

    def test_failed_rollback_raises_unsure(self) -> None:
        coll = FakeCollection([], fail_after_inserts=1, fail_delete=True)
        counter = iter(["gen-1"])
        progress: list[str] = []
        with self.assertRaises(mongodb.MongoOpError) as ctx:
            mongodb._add_new_standalone(
                coll,
                [{"sku": "B"}],
                ["sku"],
                None,
                "orders",
                make_object_id=lambda: next(counter),
                make_update_one=FakeUpdateOne,
                emit_progress=progress.append,
            )
        self.assertEqual(ctx.exception.code, "unsure")
        self.assertEqual(progress, ["standalone_writing"])

    def test_user_supplied_id_interrupt_raises_unsure_and_does_not_delete_existing(self) -> None:
        existing = {"_id": "user-1", "sku": "A"}
        coll = FakeCollection([existing], fail_after_inserts=1)
        progress: list[str] = []
        with self.assertRaises(mongodb.MongoOpError) as ctx:
            mongodb._add_new_standalone(
                coll,
                [{"_id": "user-1", "sku": "A"}, {"_id": "user-2", "sku": "B"}],
                ["sku"],
                None,
                "orders",
                make_object_id=lambda: "unused",
                make_update_one=FakeUpdateOne,
                emit_progress=progress.append,
            )
        self.assertEqual(ctx.exception.code, "unsure")
        # Pre-existing doc with user-supplied `_id` was never blindly deleted.
        self.assertIn(existing, coll.docs)
        self.assertEqual(progress, ["standalone_writing"])

    def test_unhashable_dict_ids_roll_back_cleanly_on_bulk_write_error(self) -> None:
        existing = {"_id": {"part": 0}, "sku": "A"}
        inserted_dict_id = {"part": 1}

        class DictIdCollection:
            def __init__(self) -> None:
                self.docs = [dict(existing)]

            def bulk_write(self, ops: list[FakeUpdateOne], ordered: bool = True) -> object:
                # Insert first doc with unhashable dict `_id`, then fail second doc with BulkWriteError.
                self.docs.append(dict(ops[0].update["$setOnInsert"]))
                raise FakeBulkWriteError(
                    "E11000 duplicate key",
                    upserted=[{"index": 0, "_id": inserted_dict_id}],
                )

            def delete_many(self, flt: dict) -> None:
                to_remove = list(flt["_id"]["$in"])
                self.docs = [d for d in self.docs if d.get("_id") not in to_remove]

        coll = DictIdCollection()
        progress: list[str] = []
        with self.assertRaises(FakeBulkWriteError):
            mongodb._add_new_standalone(
                coll,
                [{"_id": inserted_dict_id, "sku": "B"}, {"_id": {"part": 2}, "sku": "C"}],
                ["sku"],
                None,
                "orders",
                make_object_id=lambda: "unused",
                make_update_one=FakeUpdateOne,
                emit_progress=progress.append,
            )
        self.assertEqual(coll.docs, [existing])
        self.assertEqual(progress, ["standalone_writing", "rollback_complete"])


class PipelineOrderAndSignalTests(unittest.TestCase):
    def test_parse_read_target_preserves_key_order_from_raw_json(self) -> None:
        raw_pipe = '[{"$sort": {"total": -1, "name": 1}}, {"$match": {"addr": {"zip": "2000", "city": "Sydney"}}}]'
        coll, pipe = mongodb.parse_read_target({"collection": "orders", "pipeline_json": raw_pipe})
        self.assertEqual(coll, "orders")
        assert pipe is not None
        self.assertEqual(list(pipe[0]["$sort"].keys()), ["total", "name"])
        self.assertEqual(list(pipe[1]["$match"]["addr"].keys()), ["zip", "city"])

        raw_query = json.dumps({"collection": "orders", "pipeline": [{"$sort": {"z": -1, "a": 1}}]})
        coll2, pipe2 = mongodb.parse_read_target({"query_json": raw_query})
        self.assertEqual(coll2, "orders")
        assert pipe2 is not None
        self.assertEqual(list(pipe2[0]["$sort"].keys()), ["z", "a"])

    def test_decimal_list_converts_elements_to_decimals(self) -> None:
        converted = mongodb.convert_value_by_type(
            ["12345678901234.5678", "0.0001"],
            "DECIMAL(18,4)[]",
            top_level=True,
        )
        self.assertEqual([str(x) for x in converted], ["12345678901234.5678", "0.0001"])

    def test_sigterm_handler_ignores_subsequent_sigterms(self) -> None:
        import signal

        prev = signal.getsignal(signal.SIGTERM)
        try:
            mongodb._install_sigterm_handler()
            handler = signal.getsignal(signal.SIGTERM)
            self.assertTrue(callable(handler))
            with self.assertRaises(SystemExit) as ctx:
                handler(signal.SIGTERM, None)
            self.assertEqual(ctx.exception.code, 143)
            self.assertEqual(signal.getsignal(signal.SIGTERM), signal.SIG_IGN)
        finally:
            signal.signal(signal.SIGTERM, prev)

    def test_short_fractional_seconds_parse_on_all_pythons(self) -> None:
        self.assertEqual(
            mongodb._parse_iso_utc_datetime("2026-12-28 10:30:00.1"),
            datetime.datetime(2026, 12, 28, 10, 30, 0, 100000, tzinfo=datetime.timezone.utc),
        )
        self.assertEqual(
            mongodb._parse_iso_utc_datetime("2026-12-28 10:30:00.25+00"),
            datetime.datetime(2026, 12, 28, 10, 30, 0, 250000, tzinfo=datetime.timezone.utc),
        )
        self.assertEqual(
            mongodb._parse_iso_utc_datetime("2026-12-28 10:30:00.123456789+05:30"),
            datetime.datetime(2026, 12, 28, 5, 0, 0, 123456, tzinfo=datetime.timezone.utc),
        )

    def test_write_jsonl_atomic_core_infers_recursive_duckdb_types_from_bson(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            out = os.path.join(tmp, "rows.jsonl")
            docs = [
                {
                    "time_str": "09:30",
                    "none_str": "none",
                    "upper_uuid": "ABCDEF01-2345-6789-ABCD-EF0123456789",
                    "created": datetime.datetime(2026, 1, 15, 0, 0, 0),
                    "nested": {
                        "at": datetime.datetime(2026, 1, 15, 0, 0, 0),
                        "label": "09:30",
                    },
                    "tags": ["09:30", "none"],
                    "score": 42,
                },
                {
                    "time_str": "1:30",
                    "none_str": "none",
                    "upper_uuid": "ABCDEF01-2345-6789-ABCD-EF0123456780",
                    "created": datetime.datetime(2026, 6, 20, 0, 0, 0),
                    "nested": {
                        "at": datetime.datetime(2026, 6, 20, 0, 0, 0),
                        "label": "none",
                    },
                    "tags": ["1:30"],
                    "score": "pending",
                    "sparse": 7,
                },
            ]
            count, col_types, max_bytes = mongodb._write_jsonl_atomic_core(docs, out)
            self.assertEqual(count, 2)
            self.assertGreater(max_bytes, 0)
            self.assertEqual(
                col_types,
                [
                    ["time_str", "VARCHAR"],
                    ["none_str", "VARCHAR"],
                    ["upper_uuid", "VARCHAR"],
                    ["created", "TIMESTAMPTZ"],
                    ["nested", 'STRUCT("at" VARCHAR, "label" VARCHAR)'],
                    ["tags", "VARCHAR[]"],
                    ["score", "JSON"],
                    ["sparse", "BIGINT"],
                ],
            )

    def test_case_variant_top_level_fields_keep_all_values_in_distinct_columns(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            out = os.path.join(tmp, "case_variants.jsonl")
            docs = [
                {"Email": "a@example.com"},
                {"email": "b@example.com"},
                {"Email": "c1@example.com", "email": "c2@example.com"},
            ]
            count, col_types, _ = mongodb._write_jsonl_atomic_core(docs, out)
            self.assertEqual(count, 3)
            self.assertEqual(col_types, [["Email", "VARCHAR"], ["email_1", "VARCHAR"]])
            with open(out, encoding="utf-8") as fh:
                lines = [json.loads(line) for line in fh]
            self.assertEqual(
                lines,
                [
                    {"Email": "a@example.com"},
                    {"email_1": "b@example.com"},
                    {"Email": "c1@example.com", "email_1": "c2@example.com"},
                ],
            )

    def test_decode_extended_json_preserves_siblings_beside_regex(self) -> None:
        class FakeJsonUtil:
            def loads(self, raw: str) -> object:
                obj = json.loads(raw)
                if "$regex" in obj:
                    # Mimic pymongo's legacy regex parser dropping sibling operators!
                    return f"LEGACY_REGEX({obj['$regex']})"
                if "$oid" in obj:
                    return FakeObjectId(obj["$oid"])
                if "$date" in obj:
                    return f"DECODED_DATE({obj['$date']})"
                if "$regularExpression" in obj:
                    return f"DECODED_RE({obj['$regularExpression']['pattern']})"
                return obj

        pipe = [
            {
                "$match": {
                    "name": {"$regex": "^A", "$options": "i", "$ne": "Archived"},
                    "owner": {"$regex": "^X", "$ne": {"$oid": "507f1f77bcf86cd799439011"}},
                    "created": {"$gte": {"$date": "2026-05-01T00:00:00Z"}},
                    "pattern": {"$regularExpression": {"pattern": "^B", "options": "i"}},
                }
            }
        ]
        decoded = mongodb.decode_extended_json_pipeline(pipe, json_util=FakeJsonUtil())
        match = decoded[0]["$match"]
        # All three keys beside `$regex` stay intact.
        self.assertEqual(
            match["name"],
            {"$regex": "^A", "$options": "i", "$ne": "Archived"},
        )
        # Extended JSON inside a sibling operator beside `$regex` still decodes.
        self.assertEqual(match["owner"]["$regex"], "^X")
        self.assertIsInstance(match["owner"]["$ne"], FakeObjectId)
        self.assertEqual(str(match["owner"]["$ne"]), "507f1f77bcf86cd799439011")
        # Canonical Extended JSON wrappers decode normally.
        self.assertEqual(match["created"]["$gte"], "DECODED_DATE(2026-05-01T00:00:00Z)")
        self.assertEqual(match["pattern"], "DECODED_RE(^B)")

    def test_nesting_past_depth_limit_infers_json(self) -> None:
        def wrap(leaf: object) -> dict:
            val: object = leaf
            for _ in range(mongodb.MAX_SCHEMA_DEPTH):
                val = {"k": val}
            return {"deep": val}

        with tempfile.TemporaryDirectory() as tmp:
            out_obj = os.path.join(tmp, "deep_obj.jsonl")
            _, col_obj, _ = mongodb._write_jsonl_atomic_core([wrap({"leaf": 1})], out_obj)
            self.assertEqual(len(col_obj), 1)
            self.assertTrue(col_obj[0][1].endswith("JSON" + ")" * mongodb.MAX_SCHEMA_DEPTH), col_obj)

            out_scalar = os.path.join(tmp, "deep_scalar.jsonl")
            _, col_scalar, _ = mongodb._write_jsonl_atomic_core([wrap(5)], out_scalar)
            self.assertEqual(len(col_scalar), 1)
            self.assertTrue(
                col_scalar[0][1].endswith("JSON" + ")" * mongodb.MAX_SCHEMA_DEPTH),
                col_scalar,
            )

    def test_out_of_range_datetime_ms_loads_without_breaking_in_range_dates(self) -> None:
        class FakeDatetimeMS:
            def __init__(self, ms: int) -> None:
                self._ms = ms

            def __int__(self) -> int:
                return self._ms

        FakeDatetimeMS.__name__ = "DatetimeMS"

        with tempfile.TemporaryDirectory() as tmp:
            out = os.path.join(tmp, "dates.jsonl")
            docs = [
                {
                    "in_range": datetime.datetime(2026, 1, 15, 0, 0, 0),
                    "only_oor": FakeDatetimeMS(9999999999999999),
                    "mixed_dt": datetime.datetime(2026, 1, 15, 0, 0, 0),
                },
                {
                    "in_range": datetime.datetime(2026, 6, 20, 0, 0, 0),
                    "only_oor": FakeDatetimeMS(-9999999999999999),
                    "mixed_dt": FakeDatetimeMS(9999999999999999),
                },
            ]
            count, col_types, _ = mongodb._write_jsonl_atomic_core(docs, out)
            self.assertEqual(count, 2)
            self.assertEqual(
                col_types,
                [
                    ["in_range", "TIMESTAMPTZ"],
                    ["only_oor", "VARCHAR"],
                    ["mixed_dt", "JSON"],
                ],
            )
            with open(out, encoding="utf-8") as fh:
                lines = [json.loads(line) for line in fh]
            self.assertEqual(lines[0]["only_oor"], "DatetimeMS(9999999999999999)")
            self.assertEqual(lines[1]["mixed_dt"], "DatetimeMS(9999999999999999)")


class FakeOperationFailure(Exception):
    def __init__(self, message: str, code: int) -> None:
        super().__init__(message)
        self.code = code


FakeOperationFailure.__name__ = "OperationFailure"


class StageAndRenameTests(unittest.TestCase):
    def _make_db(self, rename_exc: BaseException):
        dropped: list[str] = []

        class _Coll:
            def __init__(self, name: str) -> None:
                self.name = name

            def insert_many(self, batch: list, ordered: bool = True) -> None:
                pass

            def rename(self, target: str, dropTarget: bool = False) -> None:
                raise rename_exc

        class _Db:
            def create_collection(self, name: str, **opts: object) -> None:
                pass

            def __getitem__(self, name: str) -> _Coll:
                return _Coll(name)

            def drop_collection(self, name: str) -> None:
                dropped.append(name)

        return _Db(), dropped

    def test_definite_server_refusal_drops_staging_and_reports_ordinary_error(self) -> None:
        db, dropped = self._make_db(FakeOperationFailure("not authorized on admin", code=13))
        with self.assertRaises(mongodb.MongoOpError) as ctx:
            mongodb._stage_and_rename(
                db,
                "orders",
                [{"a": 1}],
                None,
                info=None,
                index_specs=[],
                drop_target=False,
                action_label="creating",
                emit_finalizing=lambda: None,
            )
        self.assertEqual(ctx.exception.code, "sign_in")
        self.assertIn("target was not changed", ctx.exception.message)
        self.assertEqual(len(dropped), 1)

    def test_disconnect_or_timeout_during_rename_raises_unsure_without_dropping(self) -> None:
        for exc in (
            RuntimeError("connection closed"),
            FakeOperationFailure("operation exceeded time limit", code=50),
        ):
            db, dropped = self._make_db(exc)
            with self.assertRaises(mongodb.MongoOpError) as ctx:
                mongodb._stage_and_rename(
                    db,
                    "orders",
                    [{"a": 1}],
                    None,
                    info=None,
                    index_specs=[],
                    drop_target=True,
                    action_label="replacing",
                    emit_finalizing=lambda: None,
                )
            self.assertEqual(ctx.exception.code, "unsure")
            self.assertEqual(dropped, [])


if __name__ == "__main__":
    unittest.main()
