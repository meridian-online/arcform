# /// script
# requires-python = ">=3.10"
# dependencies = [
#   "pymongo==4.20.3",
# ]
# ///
"""MongoDB connector for arcform: browse, sample, read, and write.

Reads one JSON request object from stdin (or --request-file) so credentials never
appear in argv, executes one action (`list`, `describe`, `sample`, `read`, `write`),
and writes one JSON response object to stdout:

    {"ok": ...}
    {"error": "<code>", "message": "..."}

Rows from `sample` and `read` are written as JSON Lines to `<out_path>.part`,
flushed and fsynced, then renamed atomically to `<out_path>`.
"""

from __future__ import annotations

import argparse
import base64
import datetime
import decimal
import json
import math
import os
import signal
import sys
import time
import uuid
from typing import Any

# Writing stages refused anywhere inside an aggregation pipeline, including
# nested pipelines inside $facet, $unionWith, $lookup, etc.
WRITE_STAGES = frozenset({"$out", "$merge"})

BATCH_SIZE = 1000
DESCRIBE_SAMPLE_DOCS = 100


class MongoOpError(Exception):
    """Structured error mapped to arcform's DatabaseErrorCode."""

    def __init__(self, code: str, message: str) -> None:
        super().__init__(message)
        self.code = code
        self.message = message


def scrub(message: str, secrets: list[str]) -> str:
    """Replace any non-empty secret value in `message`."""
    out = message
    for secret in secrets:
        if secret:
            out = out.replace(secret, "***REDACTED***")
    return out


def validate_pipeline(pipeline: Any) -> list[dict[str, Any]]:
    """Validate an aggregation pipeline and refuse any writing stage recursively."""
    if not isinstance(pipeline, list):
        raise MongoOpError(
            "refused",
            "aggregation pipeline must be a JSON array of stage objects",
        )
    for idx, stage in enumerate(pipeline):
        if not isinstance(stage, dict) or not stage:
            raise MongoOpError(
                "refused",
                f"aggregation pipeline stage {idx} must be a non-empty JSON object",
            )
    _check_no_write_stages(pipeline)
    return pipeline


def _check_no_write_stages(node: Any) -> None:
    if isinstance(node, dict):
        for key, value in node.items():
            if isinstance(key, str) and key.strip().lower() in WRITE_STAGES:
                raise MongoOpError(
                    "refused",
                    f"aggregation pipeline stage '{key.strip()}' writes to the database and is "
                    "refused; pipelines must be read-only",
                )
            _check_no_write_stages(value)
    elif isinstance(node, list):
        for item in node:
            _check_no_write_stages(item)


def bson_to_json(value: Any) -> Any:
    """Convert a BSON/Python value into a JSON-serializable value preserving nesting."""
    if value is None:
        return None
    # bool is a subclass of int in Python; check it before int.
    if isinstance(value, bool):
        return value
    if isinstance(value, int):
        return int(value)
    if isinstance(value, float):
        if math.isnan(value) or math.isinf(value):
            return None
        return value
    if isinstance(value, str):
        return value
    if isinstance(value, dict):
        return {str(k): bson_to_json(v) for k, v in value.items()}
    if isinstance(value, (list, tuple)):
        return [bson_to_json(item) for item in value]
    if isinstance(value, datetime.datetime):
        if value.tzinfo is None:
            value = value.replace(tzinfo=datetime.timezone.utc)
        else:
            value = value.astimezone(datetime.timezone.utc)
        return value.isoformat()
    if isinstance(value, datetime.date):
        return value.isoformat()
    if isinstance(value, (bytes, bytearray)):
        return base64.b64encode(bytes(value)).decode("ascii")
    if isinstance(value, (decimal.Decimal, uuid.UUID)):
        return str(value)

    # PyMongo / BSON types checked by type name so unit tests run without pymongo installed.
    cls_name = type(value).__name__
    if cls_name == "Binary":
        return base64.b64encode(bytes(value)).decode("ascii")
    if cls_name == "Regex":
        return f"/{value.pattern}/{value.flags}"
    if cls_name == "Timestamp":
        return f"{value.time}:{value.inc}"
    return str(value)


def classify_bson_type(value: Any) -> tuple[str, bool]:
    """Return `(type_name, as_text)` for one non-None BSON/Python value."""
    if isinstance(value, bool):
        return ("bool", False)
    if isinstance(value, int):
        return ("int", False)
    if isinstance(value, float):
        return ("double", False)
    if isinstance(value, str):
        return ("string", False)
    if isinstance(value, dict):
        return ("object", False)
    if isinstance(value, (list, tuple)):
        return ("array", False)
    if isinstance(value, datetime.datetime):
        return ("date", False)
    if isinstance(value, (bytes, bytearray)):
        return ("binary", True)
    if isinstance(value, decimal.Decimal):
        return ("decimal", True)
    if isinstance(value, uuid.UUID):
        return ("uuid", True)

    cls_name = type(value).__name__
    if cls_name == "ObjectId":
        return ("objectId", True)
    if cls_name == "Decimal128":
        return ("decimal", True)
    if cls_name == "Binary":
        return ("binary", True)
    if cls_name == "Regex":
        return ("regex", True)
    if cls_name == "Timestamp":
        return ("timestamp", True)
    return (cls_name.lower(), True)


def summarize_columns(docs: list[dict[str, Any]]) -> list[dict[str, Any]]:
    """Infer ColumnEntry dicts from a sample of MongoDB documents."""
    field_order: list[str] = []
    seen_types: dict[str, set[str]] = {}
    as_text_flags: dict[str, bool] = {}
    present_count: dict[str, int] = {}
    null_seen: dict[str, bool] = {}

    for doc in docs:
        if not isinstance(doc, dict):
            continue
        for key, value in doc.items():
            name = str(key)
            if name not in seen_types:
                field_order.append(name)
                seen_types[name] = set()
                as_text_flags[name] = False
                present_count[name] = 0
                null_seen[name] = False
            present_count[name] += 1
            if value is None:
                null_seen[name] = True
            else:
                type_name, is_text = classify_bson_type(value)
                seen_types[name].add(type_name)
                if is_text:
                    as_text_flags[name] = True

    total = len(docs)
    columns: list[dict[str, Any]] = []
    for name in field_order:
        types = seen_types[name]
        if not types:
            col_type = "null"
            as_text = False
        elif len(types) == 1:
            col_type = next(iter(types))
            as_text = as_text_flags[name]
        elif types == {"int", "double"}:
            col_type = "double"
            as_text = False
        else:
            col_type = "mixed"
            as_text = True
        nullable = null_seen[name] or present_count[name] < total
        columns.append(
            {
                "name": name,
                "type": col_type,
                "nullable": nullable,
                "as_text": as_text,
                "stats": None,
            }
        )
    return columns


def write_jsonl_atomic(docs_iter: Any, out_path: str) -> int:
    """Stream documents as JSON Lines to `<out_path>.part`, then rename atomically."""
    parent = os.path.dirname(os.path.abspath(out_path))
    if parent:
        os.makedirs(parent, exist_ok=True)
    part_path = f"{out_path}.part"
    count = 0
    try:
        with open(part_path, "w", encoding="utf-8") as fh:
            for doc in docs_iter:
                line = json.dumps(
                    bson_to_json(doc),
                    ensure_ascii=False,
                    allow_nan=False,
                )
                fh.write(line)
                fh.write("\n")
                count += 1
            fh.flush()
            os.fsync(fh.fileno())
        os.replace(part_path, out_path)
    except Exception:
        try:
            if os.path.exists(part_path):
                os.remove(part_path)
        except OSError:
            pass
        raise
    return count


def read_jsonl_documents(in_path: str) -> list[dict[str, Any]]:
    """Read JSON Lines documents from `in_path`, validating each line is a JSON object."""
    docs: list[dict[str, Any]] = []
    with open(in_path, "r", encoding="utf-8") as fh:
        for lineno, raw in enumerate(fh, start=1):
            stripped = raw.strip()
            if not stripped:
                continue
            try:
                parsed = json.loads(stripped)
            except json.JSONDecodeError as exc:
                raise MongoOpError(
                    "failed",
                    f"invalid JSON on line {lineno} of input rows: {exc}",
                ) from exc
            if not isinstance(parsed, dict):
                raise MongoOpError(
                    "refused",
                    f"line {lineno} of input rows is not a JSON object",
                )
            docs.append(parsed)
    return docs


def validate_add_new_keys(docs: list[dict[str, Any]], key_fields: list[str]) -> None:
    """Refuse missing/null or repeated key values before writing anything."""
    if not key_fields:
        raise MongoOpError(
            "refused",
            "mode: add_new requires at least one key field",
        )
    seen: set[str] = set()
    for doc in docs:
        parts = []
        for field in key_fields:
            val = doc.get(field)
            if val is None:
                raise MongoOpError(
                    "refused",
                    f"`key` column '{field}' is NULL in a row of the step",
                )
            parts.append(val)
        canonical = json.dumps(parts, sort_keys=True, separators=(",", ":"), allow_nan=False)
        if canonical in seen:
            raise MongoOpError(
                "refused",
                f"`key` ({', '.join(key_fields)}) repeats a value in the step's rows",
            )
        seen.add(canonical)


def build_client_kwargs(conn: dict[str, Any], timeout_ms: int) -> tuple[str | None, dict[str, Any]]:
    """Build `(uri_or_none, kwargs)` for `pymongo.MongoClient` without embedding credentials in a URI."""
    host = (conn.get("host") or "").strip()
    if not host:
        raise MongoOpError(
            "refused",
            "a mongodb connection needs host: the server address",
        )
    if any(ch in host for ch in ("@", "/", "?", "#", "\n", "\r", " ", "\t")):
        raise MongoOpError(
            "refused",
            "mongodb host must be a plain hostname without credentials, paths or query strings",
        )
    database = (conn.get("database") or "").strip()
    if not database:
        raise MongoOpError(
            "refused",
            "a mongodb connection needs database: the database name",
        )

    srv = bool(conn.get("srv", False))
    port = conn.get("port")
    if srv and port is not None:
        raise MongoOpError(
            "refused",
            "a mongodb connection with srv: true cannot specify port",
        )

    effective_timeout = max(1000, int(timeout_ms))
    kwargs: dict[str, Any] = {
        "serverSelectionTimeoutMS": effective_timeout,
        "connectTimeoutMS": effective_timeout,
        "socketTimeoutMS": effective_timeout,
    }
    user = conn.get("user")
    password = conn.get("password")
    if user:
        kwargs["username"] = user
    if password is not None and password != "":
        kwargs["password"] = password
    auth_source = conn.get("auth_source")
    if auth_source:
        kwargs["authSource"] = auth_source
    replica_set = conn.get("replica_set")
    if replica_set:
        kwargs["replicaSet"] = replica_set
    tls = conn.get("tls")
    if tls is not None:
        kwargs["tls"] = bool(tls)

    if srv:
        return (f"mongodb+srv://{host}/", kwargs)
    kwargs["host"] = host
    kwargs["port"] = int(port) if port is not None else 27017
    return (None, kwargs)


def classify_pymongo_error(exc: Exception) -> tuple[str, str]:
    """Map a PyMongo exception to `(DatabaseErrorCode, message)`."""
    cls_name = type(exc).__name__
    msg = str(exc)
    lower = msg.lower()
    code = getattr(exc, "code", None)

    if cls_name == "ConfigurationError":
        return ("refused", msg)
    if cls_name == "ExecutionTimeout" or code == 50 or "maxtimems" in lower:
        return ("time_limit", f"the request ran past its time limit: {msg}")
    if cls_name == "OperationFailure":
        if code in (13, 18) or "authentication failed" in lower or "not authorized" in lower:
            return ("sign_in", msg)
        if code == 26 or "ns not found" in lower:
            return ("not_found", msg)
        if code == 20 or "transaction numbers are only allowed" in lower:
            return ("refused", msg)
        return ("failed", msg)
    if cls_name in ("ServerSelectionTimeoutError", "ConnectionFailure", "AutoReconnect"):
        if "authentication failed" in lower or "auth failed" in lower:
            return ("sign_in", msg)
        return ("unreachable", msg)
    if cls_name == "NetworkTimeout":
        return ("time_limit", f"the request ran past its time limit: {msg}")
    if cls_name == "BulkWriteError":
        details = getattr(exc, "details", None) or {}
        write_errors = details.get("writeErrors") or []
        if write_errors:
            first = write_errors[0]
            return ("failed", first.get("errmsg") or msg)
        return ("failed", msg)
    return ("failed", msg)


def _remaining_ms(deadline: float) -> int:
    left = int((deadline - time.monotonic()) * 1000)
    if left <= 0:
        raise MongoOpError("time_limit", "the request ran past its time limit")
    return max(1, left)


def _find_collection_info(db: Any, name: str, deadline: float) -> dict[str, Any] | None:
    entries = list(
        db.list_collections(filter={"name": name}, maxTimeMS=_remaining_ms(deadline))
    )
    for entry in entries:
        if entry.get("name") == name:
            return entry
    return None


def _is_transactional(client: Any, deadline: float) -> bool:
    hello = client.admin.command("hello", maxTimeMS=_remaining_ms(deadline))
    return bool(hello.get("setName") or hello.get("msg") == "isdbgrid")


def _extract_index_specs(index_info: dict[str, Any]) -> list[tuple[list[tuple[str, Any]], dict[str, Any]]]:
    """Extract non-_id_ index definitions suitable for `create_index` on a staging collection."""
    allowed_opts = {
        "unique",
        "sparse",
        "expireAfterSeconds",
        "partialFilterExpression",
        "collation",
        "weights",
        "default_language",
        "language_override",
        "wildcardProjection",
        "hidden",
    }
    specs: list[tuple[list[tuple[str, Any]], dict[str, Any]]] = []
    for name, info in index_info.items():
        if name == "_id_":
            continue
        keys = list(info.get("key", []))
        if not keys:
            continue
        opts: dict[str, Any] = {"name": name}
        for opt_key in allowed_opts:
            if opt_key in info:
                opts[opt_key] = info[opt_key]
        specs.append((keys, opts))
    return specs


def action_list(client: Any, db: Any, _req: dict[str, Any], deadline: float) -> dict[str, Any]:
    entries = list(db.list_collections(maxTimeMS=_remaining_ms(deadline)))
    tables: list[dict[str, Any]] = []
    for entry in sorted(entries, key=lambda e: e.get("name", "")):
        name = entry.get("name", "")
        if not name or name.startswith("system."):
            continue
        is_view = entry.get("type") == "view"
        kind = "view" if is_view else "collection"
        estimated_rows: int | None = None
        if not is_view:
            estimated_rows = int(
                db[name].estimated_document_count(maxTimeMS=_remaining_ms(deadline))
            )
        tables.append(
            {
                "schema": None,
                "name": name,
                "kind": kind,
                "columns": [],
                "estimated_rows": estimated_rows,
                "estimated_bytes": None,
            }
        )
    return {"tables": tables}


def action_describe(client: Any, db: Any, req: dict[str, Any], deadline: float) -> dict[str, Any]:
    collection = req.get("collection") or ""
    if not collection:
        raise MongoOpError("refused", "describe requires a collection name")
    info = _find_collection_info(db, collection, deadline)
    if info is None:
        raise MongoOpError(
            "not_found",
            f"collection '{collection}' does not exist in database '{db.name}'",
        )
    is_view = info.get("type") == "view"
    transactional = _is_transactional(client, deadline)
    unique_keys: list[list[str]] = []
    if not is_view:
        idx_info = db[collection].index_information()
        for idx_name, details in sorted(idx_info.items()):
            if idx_name == "_id_" or not details.get("unique"):
                continue
            cols = [str(field) for field, _ in details.get("key", [])]
            if cols:
                unique_keys.append(cols)
    cursor = db[collection].find({}, max_time_ms=_remaining_ms(deadline)).limit(
        DESCRIBE_SAMPLE_DOCS
    )
    sample_docs = list(cursor)
    columns = summarize_columns(sample_docs)
    return {
        "schema": None,
        "name": collection,
        "columns": columns,
        "primary_key": [] if is_view else ["_id"],
        "unique_keys": unique_keys,
        "foreign_keys": [],
        "referenced_by": [],
        "triggers": [],
        "transactional": transactional,
        "is_view": is_view,
    }


def action_sample(client: Any, db: Any, req: dict[str, Any], deadline: float) -> dict[str, Any]:
    collection = req.get("collection") or ""
    out_path = req.get("out_path") or ""
    rows = max(1, int(req.get("rows", 1000)))
    if not collection or not out_path:
        raise MongoOpError("refused", "sample requires collection and out_path")
    info = _find_collection_info(db, collection, deadline)
    if info is None:
        raise MongoOpError(
            "not_found",
            f"collection '{collection}' does not exist in database '{db.name}'",
        )
    cursor = db[collection].aggregate(
        [{"$sample": {"size": rows}}],
        maxTimeMS=_remaining_ms(deadline),
    )
    count = write_jsonl_atomic(cursor, out_path)
    return {
        "rows": count,
        "method": "$sample",
        "out_path": out_path,
    }


def action_read(client: Any, db: Any, req: dict[str, Any], deadline: float) -> dict[str, Any]:
    collection = req.get("collection") or ""
    out_path = req.get("out_path") or ""
    fields = req.get("fields")
    pipeline = req.get("pipeline")
    limit = req.get("limit")

    if not collection or not out_path:
        raise MongoOpError("refused", "read requires collection and out_path")
    if fields is not None and pipeline is not None:
        raise MongoOpError(
            "refused",
            "specify either `fields` or `pipeline`, not both",
        )
    if pipeline is not None:
        pipeline = validate_pipeline(pipeline)

    info = _find_collection_info(db, collection, deadline)
    if info is None:
        raise MongoOpError(
            "not_found",
            f"collection '{collection}' does not exist in database '{db.name}'",
        )

    if pipeline is not None:
        effective = list(pipeline)
        if limit is not None:
            effective.append({"$limit": max(1, int(limit))})
        cursor = db[collection].aggregate(effective, maxTimeMS=_remaining_ms(deadline))
    elif fields is not None:
        if not isinstance(fields, list) or not fields:
            raise MongoOpError("refused", "`fields` must be a non-empty list of field names")
        projection: dict[str, int] = {str(f): 1 for f in fields}
        if "_id" not in projection:
            projection["_id"] = 0
        cursor = db[collection].find({}, projection, max_time_ms=_remaining_ms(deadline))
        if limit is not None:
            cursor = cursor.limit(max(1, int(limit)))
    else:
        cursor = db[collection].find({}, max_time_ms=_remaining_ms(deadline))
        if limit is not None:
            cursor = cursor.limit(max(1, int(limit)))

    count = write_jsonl_atomic(cursor, out_path)
    return {
        "rows": count,
        "out_path": out_path,
    }


def _create_staging_with_options(
    db: Any,
    staging: str,
    info: dict[str, Any] | None,
    index_specs: list[tuple[list[tuple[str, Any]], dict[str, Any]]],
) -> None:
    create_opts: dict[str, Any] = {}
    if info is not None:
        opts = info.get("options") or {}
        for key in ("validator", "validationLevel", "validationAction", "collation"):
            if key in opts:
                create_opts[key] = opts[key]
    db.create_collection(staging, **create_opts)
    for keys, idx_opts in index_specs:
        db[staging].create_index(keys, **idx_opts)


def _insert_in_batches(
    coll: Any,
    docs: list[dict[str, Any]],
    session: Any = None,
) -> None:
    for start in range(0, len(docs), BATCH_SIZE):
        batch = docs[start : start + BATCH_SIZE]
        if session is not None:
            coll.insert_many(batch, ordered=True, session=session)
        else:
            coll.insert_many(batch, ordered=True)


def action_write(client: Any, db: Any, req: dict[str, Any], deadline: float) -> dict[str, Any]:
    from pymongo import UpdateOne

    collection = req.get("collection") or ""
    in_path = req.get("in_path") or ""
    mode = req.get("mode") or ""
    key_fields = req.get("key") or []
    existing_flag = bool(req.get("existing", False))
    made_here = bool(req.get("made_here", False))
    connection_name = req.get("connection_name") or "mongodb"
    step_name = req.get("step_name") or "database_write"

    if not collection or not in_path:
        raise MongoOpError("refused", "write requires collection and in_path")
    if mode not in ("replace", "add_new"):
        raise MongoOpError("refused", f"unknown mode '{mode}'; expected replace or add_new")

    docs = read_jsonl_documents(in_path)
    if mode == "add_new":
        validate_add_new_keys(docs, key_fields)

    info = _find_collection_info(db, collection, deadline)
    exists = info is not None
    if exists and info.get("type") == "view":
        raise MongoOpError(
            "refused",
            f"{collection} is a view in {connection_name}, and database_write writes to a "
            "collection; name a collection in `into`",
        )
    if exists and not made_here and not existing_flag:
        raise MongoOpError(
            "refused",
            f"{collection} already exists in {connection_name}, and this Protocol did not make "
            f"it. If you mean to use it, add existing: true to step '{step_name}'",
        )

    transactional = _is_transactional(client, deadline)

    if mode == "replace":
        if not exists:
            staging = f"__arc_stage_{uuid.uuid4().hex[:16]}"
            try:
                _create_staging_with_options(db, staging, None, [])
                if docs:
                    _insert_in_batches(db[staging], docs)
                db[staging].rename(collection, dropTarget=False)
            except Exception:
                try:
                    db.drop_collection(staging)
                except Exception:
                    pass
                raise
            return {
                "created": True,
                "deleted": 0,
                "inserted": len(docs),
                "already_present": 0,
                "made_here": True,
            }

        if made_here:
            # A collection this step made: load into a staging collection carrying the
            # same indexes and validators, then swap it atomically over the old one.
            index_specs = _extract_index_specs(db[collection].index_information())
            deleted = int(db[collection].count_documents({}, maxTimeMS=_remaining_ms(deadline)))
            staging = f"__arc_stage_{uuid.uuid4().hex[:16]}"
            try:
                _create_staging_with_options(db, staging, info, index_specs)
                if docs:
                    _insert_in_batches(db[staging], docs)
                db[staging].rename(collection, dropTarget=True)
            except Exception:
                try:
                    db.drop_collection(staging)
                except Exception:
                    pass
                raise
            return {
                "created": False,
                "deleted": deleted,
                "inserted": len(docs),
                "already_present": 0,
                "made_here": True,
            }

        # Existing collection made elsewhere: replace in one transaction so a failure
        # leaves the old documents untouched. Needs a replica set or mongos.
        if not transactional:
            raise MongoOpError(
                "refused",
                f"{collection} was not made by this step, so replacing its documents safely "
                "requires a multi-document transaction, which MongoDB supports only on a "
                "replica set (this server is standalone)",
            )
        with client.start_session() as session:
            with session.start_transaction():
                del_res = db[collection].delete_many({}, session=session)
                deleted = int(del_res.deleted_count)
                if docs:
                    _insert_in_batches(db[collection], docs, session=session)
        return {
            "created": False,
            "deleted": deleted,
            "inserted": len(docs),
            "already_present": 0,
            "made_here": False,
        }

    # mode == "add_new"
    if not exists:
        staging = f"__arc_stage_{uuid.uuid4().hex[:16]}"
        try:
            _create_staging_with_options(db, staging, None, [])
            if docs:
                _insert_in_batches(db[staging], docs)
            db[staging].rename(collection, dropTarget=False)
        except Exception:
            try:
                db.drop_collection(staging)
            except Exception:
                pass
            raise
        return {
            "created": True,
            "deleted": 0,
            "inserted": len(docs),
            "already_present": 0,
            "made_here": True,
        }

    if not docs:
        return {
            "created": False,
            "deleted": 0,
            "inserted": 0,
            "already_present": 0,
            "made_here": made_here,
        }

    ops = [
        UpdateOne(
            {field: doc[field] for field in key_fields},
            {"$setOnInsert": doc},
            upsert=True,
        )
        for doc in docs
    ]
    inserted = 0
    already_present = 0
    if transactional:
        with client.start_session() as session:
            with session.start_transaction():
                for start in range(0, len(ops), BATCH_SIZE):
                    res = db[collection].bulk_write(
                        ops[start : start + BATCH_SIZE],
                        ordered=True,
                        session=session,
                    )
                    inserted += int(res.upserted_count)
                    already_present += int(res.matched_count)
    else:
        for start in range(0, len(ops), BATCH_SIZE):
            res = db[collection].bulk_write(
                ops[start : start + BATCH_SIZE],
                ordered=True,
            )
            inserted += int(res.upserted_count)
            already_present += int(res.matched_count)

    return {
        "created": False,
        "deleted": 0,
        "inserted": inserted,
        "already_present": already_present,
        "made_here": made_here,
    }


ACTIONS = {
    "list": action_list,
    "describe": action_describe,
    "sample": action_sample,
    "read": action_read,
    "write": action_write,
}


def dispatch(req: dict[str, Any]) -> dict[str, Any]:
    """Execute one request dict and return the payload dict."""
    action = req.get("action")
    if action not in ACTIONS:
        raise MongoOpError(
            "refused",
            f"unknown action '{action}'; expected list, describe, sample, read or write",
        )
    conn = req.get("connection")
    if not isinstance(conn, dict):
        raise MongoOpError("refused", "request must include a 'connection' object")

    # Validate pipelines before opening a network connection so invalid pipelines
    # fail immediately even offline.
    if action == "read" and req.get("pipeline") is not None:
        validate_pipeline(req["pipeline"])

    timeout_ms = int(req.get("timeout_ms", 10_000))
    uri, kwargs = build_client_kwargs(conn, timeout_ms)
    deadline = time.monotonic() + max(0.5, timeout_ms / 1000.0)

    from pymongo import MongoClient

    client = MongoClient(uri, **kwargs) if uri is not None else MongoClient(**kwargs)
    try:
        db = client[conn["database"].strip()]
        return ACTIONS[action](client, db, req, deadline)
    finally:
        client.close()


def _install_sigterm_handler() -> None:
    def _handle(_signum: int, _frame: Any) -> None:
        sys.exit(143)

    signal.signal(signal.SIGTERM, _handle)


def main(argv: list[str] | None = None) -> int:
    _install_sigterm_handler()
    parser = argparse.ArgumentParser(description="arcform MongoDB connector")
    parser.add_argument(
        "--request-file",
        help="Optional path to JSON request file (defaults to reading stdin)",
    )
    args = parser.parse_args(argv)

    secrets: list[str] = []
    try:
        if args.request_file:
            with open(args.request_file, "r", encoding="utf-8") as fh:
                raw = fh.read()
        else:
            raw = sys.stdin.read()
        req = json.loads(raw)
        if not isinstance(req, dict):
            raise MongoOpError("refused", "request must be a JSON object")
        conn = req.get("connection")
        if isinstance(conn, dict):
            pw = conn.get("password")
            if isinstance(pw, str) and pw:
                secrets.append(pw)
        payload = dispatch(req)
        sys.stdout.write(json.dumps({"ok": payload}, ensure_ascii=False) + "\n")
        sys.stdout.flush()
        return 0
    except MongoOpError as exc:
        sys.stdout.write(
            json.dumps(
                {"error": exc.code, "message": scrub(exc.message, secrets)},
                ensure_ascii=False,
            )
            + "\n"
        )
        sys.stdout.flush()
        return 1
    except Exception as exc:
        code, message = classify_pymongo_error(exc)
        sys.stdout.write(
            json.dumps(
                {"error": code, "message": scrub(message, secrets)},
                ensure_ascii=False,
            )
            + "\n"
        )
        sys.stdout.flush()
        return 1


if __name__ == "__main__":
    raise SystemExit(main())
