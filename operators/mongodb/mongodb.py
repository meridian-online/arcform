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
DEFAULT_CONNECT_TIMEOUT_MS = 10_000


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


# MongoDB Extended JSON literal wrapper keys decoded by `bson.json_util`.
# Deliberately excludes legacy `$regex` so query-operator dicts like
# `{"$regex": "^A", "$options": "i", "$ne": "Archived"}` never lose sibling
# operators when decoded.
_EXTENDED_JSON_SINGLE_KEYS = frozenset(
    {
        "$oid",
        "$date",
        "$numberDecimal",
        "$numberLong",
        "$numberInt",
        "$numberDouble",
        "$binary",
        "$uuid",
        "$regularExpression",
        "$timestamp",
        "$minKey",
        "$maxKey",
        "$symbol",
        "$undefined",
        "$code",
    }
)


def _is_extended_json_wrapper(node: dict[str, Any]) -> bool:
    keys = set(node.keys())
    if len(keys) == 1:
        return next(iter(keys)) in _EXTENDED_JSON_SINGLE_KEYS
    if keys == {"$binary", "$type"} or keys == {"$code", "$scope"}:
        return True
    if "$ref" in keys and "$id" in keys and keys <= {"$ref", "$id", "$db"}:
        return True
    return False


def _decode_extended_json_node(node: Any, json_util: Any) -> Any:
    if isinstance(node, list):
        return [_decode_extended_json_node(item, json_util) for item in node]
    if isinstance(node, dict):
        if _is_extended_json_wrapper(node):
            return json_util.loads(
                json.dumps(node, ensure_ascii=False, allow_nan=False)
            )
        return {k: _decode_extended_json_node(v, json_util) for k, v in node.items()}
    return node


def decode_extended_json_pipeline(
    pipeline: list[dict[str, Any]],
    json_util: Any = None,
) -> list[dict[str, Any]]:
    """Decode MongoDB Extended JSON literal wrappers (`$date`, `$oid`, `$numberDecimal`,
    `$regularExpression`, etc.) in a validated read-only pipeline while leaving query
    operator objects (including `$regex` beside `$ne`/`$nin`/`$exists`) untouched.
    """
    if json_util is None:
        from bson import json_util as _json_util

        json_util = _json_util
    return _decode_extended_json_node(pipeline, json_util)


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
    if cls_name == "DatetimeMS":
        return f"DatetimeMS({int(value)})"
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
    if cls_name == "DatetimeMS":
        return ("datetime_ms", True)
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


# ---------------------------------------------------------------------------
# DuckDB type parsing and BSON conversion for database_write
# ---------------------------------------------------------------------------


def _split_top_level(text: str, sep: str = ",") -> list[str]:
    """Split `text` on `sep` outside parentheses and double quotes."""
    parts: list[str] = []
    depth = 0
    in_quote = False
    start = 0
    i = 0
    while i < len(text):
        ch = text[i]
        if ch == '"':
            if in_quote and i + 1 < len(text) and text[i + 1] == '"':
                i += 2
                continue
            in_quote = not in_quote
        elif not in_quote:
            if ch == "(":
                depth += 1
            elif ch == ")":
                depth = max(0, depth - 1)
            elif ch == sep and depth == 0:
                parts.append(text[start:i].strip())
                start = i + 1
        i += 1
    tail = text[start:].strip()
    if tail:
        parts.append(tail)
    return parts


def parse_struct_fields(duckdb_type: str) -> dict[str, str]:
    """Parse `STRUCT(a INT, "b c" VARCHAR)` into `{field_name: field_type}`."""
    s = duckdb_type.strip()
    upper = s.upper()
    if not (upper.startswith("STRUCT(") and s.endswith(")")):
        return {}
    inner = s[7:-1]
    fields: dict[str, str] = {}
    for entry in _split_top_level(inner, ","):
        if not entry:
            continue
        if entry.startswith('"'):
            # Parse double-quoted field name with `""` escapes.
            i = 1
            name_chars: list[str] = []
            while i < len(entry):
                if entry[i] == '"':
                    if i + 1 < len(entry) and entry[i + 1] == '"':
                        name_chars.append('"')
                        i += 2
                        continue
                    i += 1
                    break
                name_chars.append(entry[i])
                i += 1
            name = "".join(name_chars)
            ftype = entry[i:].strip()
        else:
            parts = entry.split(None, 1)
            if len(parts) != 2:
                continue
            name, ftype = parts[0], parts[1].strip()
        fields[name] = ftype
    return fields


def _parse_iso_utc_datetime(raw: str) -> datetime.datetime:
    """Parse a DuckDB DATE or TIMESTAMP/TIMESTAMPTZ string into a UTC datetime."""
    text = raw.strip()
    if len(text) == 10 and text[4] == "-" and text[7] == "-":
        d = datetime.date.fromisoformat(text)
        return datetime.datetime(d.year, d.month, d.day, tzinfo=datetime.timezone.utc)
    # Normalize trailing Z or bare timezone offset like +00 / +1000 / space separator.
    if text.endswith("Z"):
        text = text[:-1] + "+00:00"
    elif " " in text and "T" not in text:
        date_part, rest = text.split(" ", 1)
        text = f"{date_part}T{rest}"
    # DuckDB may write `+00` without `:00` minutes on TIMESTAMPTZ.
    for sign in ("+", "-"):
        pos = text.rfind(sign)
        if pos > 10:
            tz = text[pos + 1 :]
            if len(tz) == 2 and tz.isdigit():
                text = text + ":00"
            elif len(tz) == 4 and tz.isdigit():
                text = text[: pos + 1] + tz[:2] + ":" + tz[2:]
            break
    # Truncate nanoseconds to microseconds, and pad short fractional seconds
    # (e.g. `.1` or `.25` emitted by DuckDB) to 6 digits for Python 3.10 `fromisoformat`.
    if "." in text:
        head, tail = text.split(".", 1)
        frac_end = 0
        while frac_end < len(tail) and tail[frac_end].isdigit():
            frac_end += 1
        frac = tail[:frac_end]
        suffix = tail[frac_end:]
        if frac:
            frac = frac[:6].ljust(6, "0")
            text = f"{head}.{frac}{suffix}"
        else:
            text = f"{head}{suffix}"
    dt = datetime.datetime.fromisoformat(text)
    if dt.tzinfo is None:
        return dt.replace(tzinfo=datetime.timezone.utc)
    return dt.astimezone(datetime.timezone.utc)


def _make_decimal128(value: Any) -> Any:
    dec = value if isinstance(value, decimal.Decimal) else decimal.Decimal(str(value))
    try:
        from bson.decimal128 import Decimal128

        return Decimal128(dec)
    except ImportError:
        return dec


def _make_binary(raw_bytes: bytes) -> Any:
    try:
        from bson.binary import Binary

        return Binary(raw_bytes)
    except ImportError:
        return raw_bytes


def _decode_duckdb_blob(value: str, top_level: bool) -> bytes:
    """Decode a BLOB value: base64 at top level (exported via `base64(col)`), or
    DuckDB's JSON hex-escape string (`\\xNN`) inside nested structs/lists.
    """
    if top_level:
        return base64.b64decode(value)
    out = bytearray()
    i = 0
    while i < len(value):
        if value[i] == "\\" and i + 3 < len(value) and value[i + 1] == "x":
            try:
                out.append(int(value[i + 2 : i + 4], 16))
                i += 4
                continue
            except ValueError:
                pass
        out.extend(value[i].encode("utf-8"))
        i += 1
    return bytes(out)


def _normalize_untyped(value: Any) -> Any:
    """Convert any parsed Decimal back to float for untyped / JSON / float values."""
    if isinstance(value, decimal.Decimal):
        return float(value)
    if isinstance(value, dict):
        return {k: _normalize_untyped(v) for k, v in value.items()}
    if isinstance(value, list):
        return [_normalize_untyped(item) for item in value]
    return value


def convert_value_by_type(value: Any, duckdb_type: str, top_level: bool = True) -> Any:
    """Convert one JSON-decoded value into the matching BSON/Python type for `duckdb_type`."""
    if value is None:
        return None
    t = duckdb_type.strip()
    upper = t.upper()

    # Fixed-size or variable-size arrays (`TYPE[]` or `TYPE[N]`)
    if t.endswith("]"):
        bracket = t.rfind("[")
        if bracket > 0:
            elem_type = t[:bracket].strip()
            if isinstance(value, list):
                return [convert_value_by_type(item, elem_type, top_level=False) for item in value]

    # Embedded STRUCT(...)
    if upper.startswith("STRUCT(") and t.endswith(")"):
        if isinstance(value, dict):
            field_types = parse_struct_fields(t)
            return {
                k: (
                    convert_value_by_type(v, field_types[k], top_level=False)
                    if k in field_types
                    else _normalize_untyped(v)
                )
                for k, v in value.items()
            }

    if upper == "DATE" or upper.startswith("TIMESTAMP"):
        if isinstance(value, str):
            return _parse_iso_utc_datetime(value)
        return value

    if upper.startswith("DECIMAL") or upper.startswith("NUMERIC"):
        return _make_decimal128(value)

    if upper in ("BLOB", "BYTEA", "BINARY", "VARBINARY"):
        if isinstance(value, str):
            return _make_binary(_decode_duckdb_blob(value, top_level=top_level))
        return value

    if upper == "UUID":
        if isinstance(value, str):
            return uuid.UUID(value)
        return value

    if upper in ("DOUBLE", "FLOAT", "REAL", "FLOAT4", "FLOAT8"):
        return float(value)

    if upper in (
        "TINYINT",
        "SMALLINT",
        "INTEGER",
        "INT",
        "BIGINT",
        "UTINYINT",
        "USMALLINT",
        "UINTEGER",
        "UBIGINT",
        "HUGEINT",
        "UHUGEINT",
    ):
        val = int(value)
        # BSON int64 holds signed 64-bit integers; huge integers outside that range are refused.
        if val < -(1 << 63) or val >= (1 << 63):
            raise MongoOpError(
                "refused",
                f"integer value {val} in column of type {t} exceeds MongoDB 64-bit signed range",
            )
        return val

    if upper == "BOOLEAN" or upper == "BOOL":
        return bool(value)

    if upper in ("VARCHAR", "TEXT", "STRING", "CHAR", "BPCHAR"):
        # Plain strings that merely look like dates stay BSON strings.
        return str(value)

    # JSON or any other nested type: keep JSON values, normalizing Decimal -> float.
    return _normalize_untyped(value)


def convert_doc_by_types(doc: dict[str, Any], column_types: dict[str, str]) -> dict[str, Any]:
    """Convert every field of `doc` according to its DuckDB column type."""
    if not column_types:
        return _normalize_untyped(doc)
    out: dict[str, Any] = {}
    for key, value in doc.items():
        if key in column_types:
            out[key] = convert_value_by_type(value, column_types[key], top_level=True)
        else:
            out[key] = _normalize_untyped(value)
    return out


MAX_SCHEMA_DEPTH = 8
MAX_STRUCT_FIELDS = 100


class _BsonTypeNode:
    """Recursive accumulator that infers an exact DuckDB SQL type from real BSON values,
    so DuckDB loads JSON Lines with `auto_detect=false, records=true, columns={...}` and
    never guesses dates, times or UUIDs from strings or collapses sparse fields to MAP.
    """

    __slots__ = ("kinds", "fields", "element")

    def __init__(self) -> None:
        self.kinds: set[str] = set()
        self.fields: dict[str, _BsonTypeNode] | None = None
        self.element: _BsonTypeNode | None = None

    def observe(self, value: Any, depth: int = 0) -> None:
        if value is None:
            return
        if depth >= MAX_SCHEMA_DEPTH:
            self.kinds.add("mixed")
            return
        if isinstance(value, dict):
            self.kinds.add("object")
            if self.fields is None:
                self.fields = {}
            for k, v in value.items():
                key = str(k)
                child = self.fields.get(key)
                if child is None:
                    child = _BsonTypeNode()
                    self.fields[key] = child
                child.observe(v, depth + 1)
            return
        if isinstance(value, (list, tuple)):
            self.kinds.add("array")
            if self.element is None:
                self.element = _BsonTypeNode()
            for item in value:
                self.element.observe(item, depth + 1)
            return
        type_name, _ = classify_bson_type(value)
        self.kinds.add(type_name)

    def to_duckdb_type(self, top_level: bool = False) -> str:
        if not self.kinds:
            return "VARCHAR"
        if "mixed" in self.kinds:
            return "JSON"
        if self.kinds == {"bool"}:
            return "BOOLEAN"
        if self.kinds == {"int"}:
            return "BIGINT"
        if self.kinds == {"double"} or self.kinds == {"int", "double"}:
            return "DOUBLE"
        if self.kinds == {"date"}:
            return "TIMESTAMPTZ" if top_level else "VARCHAR"
        if len(self.kinds) == 1:
            only = next(iter(self.kinds))
            if only == "object":
                if not self.fields or len(self.fields) > MAX_STRUCT_FIELDS:
                    return "JSON"
                seen_lower: set[str] = set()
                parts: list[str] = []
                for k, child in self.fields.items():
                    low = k.lower()
                    if not k or low in seen_lower:
                        return "JSON"
                    seen_lower.add(low)
                    quoted = '"' + k.replace('"', '""') + '"'
                    parts.append(f"{quoted} {child.to_duckdb_type(top_level=False)}")
                return f"STRUCT({', '.join(parts)})"
            if only == "array":
                if self.element is None or not self.element.kinds:
                    return "JSON[]"
                return f"{self.element.to_duckdb_type(top_level=False)}[]"
            # Single text-serialized BSON type (string, objectId, decimal, binary, uuid,
            # regex, timestamp) always stays verbatim VARCHAR.
            return "VARCHAR"
        # Multiple distinct BSON types (e.g. int+string, date+string, objectId+string).
        return "JSON"


def _write_jsonl_atomic_core(
    docs_iter: Any,
    out_path: str,
) -> tuple[int, list[list[str]], int]:
    """Stream documents as JSON Lines to `<out_path>.part`, inferring exact recursive
    DuckDB column types from the real BSON values in one pass, then rename atomically.
    Top-level keys that differ only by letter case are assigned distinct suffixed column
    names (`Email`, `email_1`) and rewritten in the emitted JSON Lines so no values are
    dropped by DuckDB's case-insensitive column binding.
    Returns `(row_count, [[col_name, duckdb_type], ...], max_line_bytes)` preserving
    first-seen order.
    """
    parent = os.path.dirname(os.path.abspath(out_path))
    if parent:
        os.makedirs(parent, exist_ok=True)
    part_path = f"{out_path}.part"
    count = 0
    max_line_bytes = 0
    nodes: dict[str, _BsonTypeNode] = {}
    exact_to_col: dict[str, str] = {}
    used_lower: set[str] = set()

    def _column_for(exact_name: str) -> str:
        existing = exact_to_col.get(exact_name)
        if existing is not None:
            return existing
        if exact_name.lower() not in used_lower:
            col = exact_name
        else:
            suffix = 1
            while True:
                candidate = f"{exact_name}_{suffix}"
                if candidate.lower() not in used_lower:
                    col = candidate
                    break
                suffix += 1
        exact_to_col[exact_name] = col
        used_lower.add(col.lower())
        nodes[col] = _BsonTypeNode()
        return col

    try:
        with open(part_path, "w", encoding="utf-8") as fh:
            for doc in docs_iter:
                if isinstance(doc, dict):
                    remapped: dict[str, Any] = {}
                    for key, val in doc.items():
                        name = str(key)
                        if not name:
                            continue
                        col = _column_for(name)
                        nodes[col].observe(val, depth=0)
                        remapped[col] = bson_to_json(val)
                    out_obj: Any = remapped
                else:
                    out_obj = bson_to_json(doc)
                line = json.dumps(
                    out_obj,
                    ensure_ascii=False,
                    allow_nan=False,
                )
                line_bytes = len(line.encode("utf-8"))
                if line_bytes > max_line_bytes:
                    max_line_bytes = line_bytes
                fh.write(line)
                fh.write("\n")
                count += 1
            fh.flush()
            os.fsync(fh.fileno())
        os.replace(part_path, out_path)
    except BaseException:
        try:
            if os.path.exists(part_path):
                os.remove(part_path)
        except OSError:
            pass
        raise

    column_types = [
        [name, node.to_duckdb_type(top_level=True)] for name, node in nodes.items()
    ]
    return count, column_types, max_line_bytes


def write_jsonl_atomic(docs_iter: Any, out_path: str) -> int:
    """Stream documents as JSON Lines to `<out_path>.part`, then rename atomically."""
    count, _, _ = _write_jsonl_atomic_core(docs_iter, out_path)
    return count


def read_jsonl_documents(
    in_path: str,
    column_types: dict[str, str] | None = None,
) -> list[dict[str, Any]]:
    """Read JSON Lines documents from `in_path`, preserving exact decimals via `parse_float`
    and converting fields according to `column_types` when provided.
    """
    docs: list[dict[str, Any]] = []
    types = column_types or {}
    with open(in_path, "r", encoding="utf-8") as fh:
        for lineno, raw in enumerate(fh, start=1):
            stripped = raw.strip()
            if not stripped:
                continue
            try:
                parsed = json.loads(stripped, parse_float=decimal.Decimal)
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
            docs.append(convert_doc_by_types(parsed, types))
    return docs


def validate_mongodb_field_names(
    column_types: dict[str, str],
    docs: list[dict[str, Any]],
) -> None:
    """Refuse top-level column/field names containing '.' or starting with '$', which
    MongoDB update operators (`$setOnInsert`) treat differently from `insert_many`.
    """
    for col in column_types:
        if "." in col or col.startswith("$"):
            raise MongoOpError(
                "refused",
                f"column '{col}' cannot be written to MongoDB: top-level field names must not "
                "contain '.' or start with '$'",
            )
    for doc in docs:
        for key in doc:
            if "." in key or key.startswith("$"):
                raise MongoOpError(
                    "refused",
                    f"column '{key}' cannot be written to MongoDB: top-level field names must "
                    "not contain '.' or start with '$'",
                )


def _bson_key_canonical(value: Any) -> Any:
    """Canonical representation for `add_new` duplicate-key checks matching BSON storage.

    BSON Date stores whole milliseconds since the Unix epoch, so Python datetimes
    within the same millisecond collapse to the same BSON key value.
    """
    if isinstance(value, datetime.datetime):
        if value.tzinfo is None:
            value = value.replace(tzinfo=datetime.timezone.utc)
        else:
            value = value.astimezone(datetime.timezone.utc)
        value = value.replace(microsecond=(value.microsecond // 1000) * 1000)
        return value.isoformat()
    if isinstance(value, dict):
        return {str(k): _bson_key_canonical(v) for k, v in value.items()}
    if isinstance(value, (list, tuple)):
        return [_bson_key_canonical(item) for item in value]
    return bson_to_json(value)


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
            parts.append(_bson_key_canonical(val))
        canonical = json.dumps(parts, sort_keys=True, separators=(",", ":"), allow_nan=False)
        if canonical in seen:
            raise MongoOpError(
                "refused",
                f"`key` ({', '.join(key_fields)}) repeats a value in the step's rows",
            )
        seen.add(canonical)


def build_client_kwargs(
    conn: dict[str, Any],
    timeout_ms: int | None,
) -> tuple[str | None, dict[str, Any]]:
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

    kwargs: dict[str, Any] = {
        "uuidRepresentation": "standard",
        "datetime_conversion": "DATETIME_AUTO",
    }
    if timeout_ms is not None:
        effective_timeout = max(1000, int(timeout_ms))
        kwargs["serverSelectionTimeoutMS"] = effective_timeout
        kwargs["connectTimeoutMS"] = effective_timeout
        kwargs["socketTimeoutMS"] = effective_timeout
    else:
        # Unbounded step: keep a short connect timeout so an unreachable server fails promptly,
        # without capping how long a large read or bulk write may run.
        kwargs["serverSelectionTimeoutMS"] = DEFAULT_CONNECT_TIMEOUT_MS
        kwargs["connectTimeoutMS"] = DEFAULT_CONNECT_TIMEOUT_MS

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


def _remaining_ms(deadline: float | None) -> int | None:
    if deadline is None:
        return None
    left = int((deadline - time.monotonic()) * 1000)
    if left <= 0:
        raise MongoOpError("time_limit", "the request ran past its time limit")
    return max(1, left)


def _max_time_kw(deadline: float | None, snake: bool = False) -> dict[str, int]:
    ms = _remaining_ms(deadline)
    if ms is None:
        return {}
    return {"max_time_ms": ms} if snake else {"maxTimeMS": ms}


def _find_collection_info(db: Any, name: str, deadline: float | None) -> dict[str, Any] | None:
    entries = list(db.list_collections(filter={"name": name}, **_max_time_kw(deadline)))
    for entry in entries:
        if entry.get("name") == name:
            return entry
    return None


def _is_transactional(client: Any, deadline: float | None) -> bool:
    hello = client.admin.command("hello", **_max_time_kw(deadline))
    return bool(hello.get("setName") or hello.get("msg") == "isdbgrid")


def _extract_index_specs(
    index_info: dict[str, Any],
) -> list[tuple[list[tuple[str, Any]], dict[str, Any]]]:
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


def action_list(
    client: Any,
    db: Any,
    _req: dict[str, Any],
    deadline: float | None,
) -> dict[str, Any]:
    entries = list(db.list_collections(**_max_time_kw(deadline)))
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
                db[name].estimated_document_count(**_max_time_kw(deadline))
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


def action_describe(
    client: Any,
    db: Any,
    req: dict[str, Any],
    deadline: float | None,
) -> dict[str, Any]:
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
    cursor = db[collection].find({}, **_max_time_kw(deadline, snake=True)).limit(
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


def action_sample(
    client: Any,
    db: Any,
    req: dict[str, Any],
    deadline: float | None,
) -> dict[str, Any]:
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
        **_max_time_kw(deadline),
    )
    count, column_types, max_line_bytes = _write_jsonl_atomic_core(cursor, out_path)
    return {
        "rows": count,
        "method": "$sample",
        "out_path": out_path,
        "column_types": column_types,
        "max_line_bytes": max_line_bytes,
    }


def parse_read_target(req: dict[str, Any]) -> tuple[str, list[dict[str, Any]] | None]:
    """Extract `(collection, validated_pipeline_or_none)` preserving original JSON key order.

    Rust serializes `serde_json::Value` with sorted object keys, which changes the
    meaning of multi-key `$sort` and embedded-document `$match` objects in MongoDB.
    Callers therefore send `query_json` or `pipeline_json` as raw JSON text, which
    Python's `json.loads` parses into insertion-ordered dicts.
    """
    query_json = req.get("query_json")
    if query_json is not None:
        if not isinstance(query_json, str):
            raise MongoOpError("refused", "`query_json` must be a JSON string")
        try:
            parsed_q = json.loads(query_json)
        except json.JSONDecodeError as exc:
            raise MongoOpError("refused", f"`query_json` is not valid JSON: {exc}") from exc
        if not isinstance(parsed_q, dict):
            raise MongoOpError("refused", "`query_json` must be a JSON object")
        collection = parsed_q.get("collection")
        if not isinstance(collection, str) or not collection.strip():
            raise MongoOpError("refused", "collection name must not be empty")
        raw_pipe = parsed_q.get("pipeline", [])
        return collection, validate_pipeline(raw_pipe)

    collection = req.get("collection") or ""
    pipeline_json = req.get("pipeline_json")
    if pipeline_json is not None:
        if not isinstance(pipeline_json, str):
            raise MongoOpError("refused", "`pipeline_json` must be a JSON string")
        try:
            parsed_pipe = json.loads(pipeline_json)
        except json.JSONDecodeError as exc:
            raise MongoOpError("refused", f"`pipeline` is not valid JSON: {exc}") from exc
        return collection, validate_pipeline(parsed_pipe)

    pipeline = req.get("pipeline")
    if pipeline is not None:
        return collection, validate_pipeline(pipeline)
    return collection, None


def action_read(
    client: Any,
    db: Any,
    req: dict[str, Any],
    deadline: float | None,
) -> dict[str, Any]:
    out_path = req.get("out_path") or ""
    fields = req.get("fields")
    limit = req.get("limit")
    collection, pipeline = parse_read_target(req)

    if not collection or not out_path:
        raise MongoOpError("refused", "read requires collection and out_path")
    if fields is not None and pipeline is not None:
        raise MongoOpError(
            "refused",
            "specify either `fields` or `pipeline`, not both",
        )

    info = _find_collection_info(db, collection, deadline)
    if info is None:
        raise MongoOpError(
            "not_found",
            f"collection '{collection}' does not exist in database '{db.name}'",
        )

    if pipeline is not None:
        effective = decode_extended_json_pipeline(pipeline)
        if limit is not None:
            effective.append({"$limit": max(1, int(limit))})
        cursor = db[collection].aggregate(effective, **_max_time_kw(deadline))
    elif fields is not None:
        if not isinstance(fields, list) or not fields:
            raise MongoOpError("refused", "`fields` must be a non-empty list of field names")
        projection: dict[str, int] = {str(f): 1 for f in fields}
        if "_id" not in projection:
            projection["_id"] = 0
        cursor = db[collection].find({}, projection, **_max_time_kw(deadline, snake=True))
        if limit is not None:
            cursor = cursor.limit(max(1, int(limit)))
    else:
        cursor = db[collection].find({}, **_max_time_kw(deadline, snake=True))
        if limit is not None:
            cursor = cursor.limit(max(1, int(limit)))

    count, column_types, max_line_bytes = _write_jsonl_atomic_core(cursor, out_path)
    return {
        "rows": count,
        "out_path": out_path,
        "column_types": column_types,
        "max_line_bytes": max_line_bytes,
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
    deadline: float | None,
    session: Any = None,
) -> None:
    for start in range(0, len(docs), BATCH_SIZE):
        _remaining_ms(deadline)
        batch = docs[start : start + BATCH_SIZE]
        if session is not None:
            coll.insert_many(batch, ordered=True, session=session)
        else:
            coll.insert_many(batch, ordered=True)


def _drop_staging_quietly(db: Any, staging: str) -> None:
    try:
        db.drop_collection(staging)
    except BaseException:
        pass


# MongoDB error codes whose outcome on a rename cannot be guaranteed untouched
# (timeouts, write-concern uncertainty, shutdown, or primary step-down).
_UNCERTAIN_OPERATION_CODES = frozenset(
    {
        50,  # MaxTimeMSExpired
        64,  # WriteConcernFailed
        79,  # UnknownReplWriteConcern
        89,  # NetworkTimeout
        91,  # ShutdownInProgress
        189,  # PrimarySteppedDown
        10107,  # NotWritablePrimary
        11600,  # InterruptedAtShutdown
        11602,  # InterruptedDueToReplStateChange
        13435,  # NotPrimaryNoSecondaryOk
        13436,  # NotPrimaryOrSecondary
    }
)


def _is_definite_server_refusal(exc: BaseException) -> bool:
    """Return True when `exc` is a definite MongoDB `OperationFailure` refusal (such as
    `NotAuthorized` or `NamespaceExists`) where the server confirmed the rename did not
    happen, rather than a network, timeout, or write-concern uncertainty.
    """
    if type(exc).__name__ != "OperationFailure":
        return False
    code = getattr(exc, "code", None)
    if code in _UNCERTAIN_OPERATION_CODES:
        return False
    has_label = getattr(exc, "has_error_label", None)
    if callable(has_label) and (
        has_label("UnknownTransactionCommitResult")
        or has_label("TransientTransactionError")
    ):
        return False
    lower = str(exc).lower()
    if "maxtimems" in lower or "timeout" in lower or "write concern" in lower:
        return False
    return True


def _stage_and_rename(
    db: Any,
    collection: str,
    docs: list[dict[str, Any]],
    deadline: float | None,
    *,
    info: dict[str, Any] | None,
    index_specs: list[tuple[list[tuple[str, Any]], dict[str, Any]]],
    drop_target: bool,
    action_label: str,
    emit_finalizing: Any = None,
) -> None:
    """Load `docs` into a fresh staging collection carrying `info`/`index_specs`, then
    rename it onto `collection`.

    - Any error before `rename` drops the staging collection and re-raises.
    - A definite server refusal during `rename` (e.g. NotAuthorized, NamespaceExists)
      drops the staging collection and reports an ordinary failure saying the target
      was not changed.
    - Any network, timeout, interrupt, or uncertain error during `rename` skips the
      blocking drop and raises `MongoOpError("unsure", ...)` immediately.
    """
    if emit_finalizing is None:
        emit_finalizing = _emit_finalizing

    staging = f"__arc_stage_{uuid.uuid4().hex[:16]}"
    renaming = False
    try:
        _remaining_ms(deadline)
        _create_staging_with_options(db, staging, info, index_specs)
        if docs:
            _insert_in_batches(db[staging], docs, deadline)
        _remaining_ms(deadline)
        renaming = True
        emit_finalizing()
        db[staging].rename(collection, dropTarget=drop_target)
    except BaseException as exc:
        if not renaming:
            _drop_staging_quietly(db, staging)
            raise
        if isinstance(exc, MongoOpError):
            raise
        if _is_definite_server_refusal(exc):
            _drop_staging_quietly(db, staging)
            code, msg = classify_pymongo_error(exc)
            raise MongoOpError(
                code,
                f"{action_label} {collection} was refused by MongoDB and the target was not "
                f"changed: {msg}",
            ) from exc
        raise MongoOpError(
            "unsure",
            f"{action_label} {collection} failed while finalizing the rename; check its "
            f"contents before running again: {exc}",
        ) from exc


def _emit_progress(stage: str) -> None:
    """Tell the host process about a write milestone on stdout."""
    sys.stdout.write(json.dumps({"progress": stage}) + "\n")
    sys.stdout.flush()


def _emit_finalizing() -> None:
    """Tell the host process that an irreversible rename or commit is starting."""
    _emit_progress("finalizing")


def _add_new_standalone(
    coll: Any,
    docs: list[dict[str, Any]],
    key_fields: list[str],
    deadline: float | None,
    collection: str,
    make_object_id: Any = None,
    make_update_one: Any = None,
    emit_progress: Any = None,
) -> tuple[int, int]:
    """Run `add_new` on a standalone MongoDB server with best-effort rollback.

    Documents without an explicit `_id` receive a client-generated ObjectId recorded
    BEFORE calling `bulk_write`, so even if a disconnect or interrupt hits mid-batch,
    rollback deletes every generated document from the in-flight batch without risking
    pre-existing documents. Emits `standalone_writing` before the first `bulk_write` and
    `rollback_complete` once rollback deletes finish so a hard kill during rollback is
    reported as `unsure`. If an in-flight batch contained user-supplied `_id`s and
    failed without a server `BulkWriteError` summary, or if rollback preparation or
    `delete_many` fails, raises `MongoOpError("unsure", ...)`.
    """
    if make_object_id is None:
        from bson.objectid import ObjectId

        make_object_id = ObjectId
    if make_update_one is None:
        from pymongo import UpdateOne

        make_update_one = UpdateOne
    if emit_progress is None:
        emit_progress = _emit_progress

    inserted = 0
    already_present = 0
    confirmed_inserted_ids: list[Any] = []
    sent_generated_ids: list[Any] = []
    batch_has_user_ids = False
    writing_started = False

    try:
        for start in range(0, len(docs), BATCH_SIZE):
            _remaining_ms(deadline)
            batch_docs = docs[start : start + BATCH_SIZE]
            batch_ops = []
            batch_generated: list[Any] = []
            batch_has_user_ids = False
            for doc in batch_docs:
                if "_id" not in doc:
                    gen_id = make_object_id()
                    doc_to_insert = dict(doc)
                    doc_to_insert["_id"] = gen_id
                    batch_generated.append(gen_id)
                else:
                    doc_to_insert = doc
                    batch_has_user_ids = True
                batch_ops.append(
                    make_update_one(
                        {field: doc[field] for field in key_fields},
                        {"$setOnInsert": doc_to_insert},
                        upsert=True,
                    )
                )
            # Record generated IDs and notify host BEFORE sending the batch so an
            # interruption or disconnect mid-batch can clean up or report `unsure`.
            sent_generated_ids.extend(batch_generated)
            if not writing_started:
                writing_started = True
                emit_progress("standalone_writing")
            res = coll.bulk_write(batch_ops, ordered=True)
            inserted += int(res.upserted_count)
            already_present += int(res.matched_count)
            if res.upserted_ids:
                confirmed_inserted_ids.extend(res.upserted_ids.values())
            batch_has_user_ids = False
    except BaseException as exc:
        is_bulk_write_err = type(exc).__name__ == "BulkWriteError"
        rollback_error: BaseException | None = None
        ids_to_delete: list[Any] = []
        try:
            if is_bulk_write_err:
                details = getattr(exc, "details", None) or {}
                for up in details.get("upserted") or []:
                    if "_id" in up:
                        confirmed_inserted_ids.append(up["_id"])

            # Do not hash `_id` values into a set: STRUCT `_id`s (dict) and
            # Decimal128 are unhashable in Python, and MongoDB `$in` accepts duplicates.
            ids_to_delete = list(confirmed_inserted_ids) + list(sent_generated_ids)
            if ids_to_delete:
                for pos in range(0, len(ids_to_delete), BATCH_SIZE):
                    coll.delete_many(
                        {"_id": {"$in": ids_to_delete[pos : pos + BATCH_SIZE]}}
                    )
        except BaseException as r_exc:
            rollback_error = r_exc

        if rollback_error is not None:
            raise MongoOpError(
                "unsure",
                f"adding rows to {collection} failed ({exc}) after sending "
                f"{len(ids_to_delete)} document(s), and arc could not remove them "
                f"({rollback_error}); check the collection before running again",
            ) from exc

        if batch_has_user_ids and not is_bulk_write_err:
            raise MongoOpError(
                "unsure",
                f"adding rows to {collection} was interrupted mid-batch with user-supplied "
                f"`_id` values ({exc}); check the collection before running again",
            ) from exc

        if writing_started:
            emit_progress("rollback_complete")

        raise

    return inserted, already_present


def action_write(
    client: Any,
    db: Any,
    req: dict[str, Any],
    deadline: float | None,
) -> dict[str, Any]:
    from pymongo import UpdateOne

    collection = req.get("collection") or ""
    in_path = req.get("in_path") or ""
    mode = req.get("mode") or ""
    key_fields = req.get("key") or []
    existing_flag = bool(req.get("existing", False))
    made_here = bool(req.get("made_here", False))
    connection_name = req.get("connection_name") or "mongodb"
    step_name = req.get("step_name") or "database_write"
    raw_columns = req.get("columns") or []
    column_types = {str(pair[0]): str(pair[1]) for pair in raw_columns if len(pair) == 2}

    if not collection or not in_path:
        raise MongoOpError("refused", "write requires collection and in_path")
    if mode not in ("replace", "add_new"):
        raise MongoOpError("refused", f"unknown mode '{mode}'; expected replace or add_new")

    docs = read_jsonl_documents(in_path, column_types=column_types)
    validate_mongodb_field_names(column_types, docs)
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
            _stage_and_rename(
                db,
                collection,
                docs,
                deadline,
                info=None,
                index_specs=[],
                drop_target=False,
                action_label="creating",
            )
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
            deleted = int(db[collection].count_documents({}, **_max_time_kw(deadline)))
            _stage_and_rename(
                db,
                collection,
                docs,
                deadline,
                info=info,
                index_specs=index_specs,
                drop_target=True,
                action_label="replacing",
            )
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
            session.start_transaction()
            committing = False
            try:
                _remaining_ms(deadline)
                del_res = db[collection].delete_many({}, session=session)
                deleted = int(del_res.deleted_count)
                if docs:
                    _insert_in_batches(db[collection], docs, deadline, session=session)
                _remaining_ms(deadline)
                committing = True
                _emit_finalizing()
                session.commit_transaction()
            except BaseException as exc:
                if not committing:
                    try:
                        session.abort_transaction()
                    except BaseException:
                        pass
                    raise
                raise MongoOpError(
                    "unsure",
                    f"replacing {collection} failed while committing the transaction; check "
                    f"whether the new documents were kept before running again: {exc}",
                ) from exc
        return {
            "created": False,
            "deleted": deleted,
            "inserted": len(docs),
            "already_present": 0,
            "made_here": False,
        }

    # mode == "add_new"
    if not exists:
        _stage_and_rename(
            db,
            collection,
            docs,
            deadline,
            info=None,
            index_specs=[],
            drop_target=False,
            action_label="creating",
        )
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

    inserted = 0
    already_present = 0
    if transactional:
        ops = [
            UpdateOne(
                {field: doc[field] for field in key_fields},
                {"$setOnInsert": doc},
                upsert=True,
            )
            for doc in docs
        ]
        with client.start_session() as session:
            session.start_transaction()
            committing = False
            try:
                for start in range(0, len(ops), BATCH_SIZE):
                    _remaining_ms(deadline)
                    res = db[collection].bulk_write(
                        ops[start : start + BATCH_SIZE],
                        ordered=True,
                        session=session,
                    )
                    inserted += int(res.upserted_count)
                    already_present += int(res.matched_count)
                _remaining_ms(deadline)
                committing = True
                _emit_finalizing()
                session.commit_transaction()
            except BaseException as exc:
                if not committing:
                    try:
                        session.abort_transaction()
                    except BaseException:
                        pass
                    raise
                raise MongoOpError(
                    "unsure",
                    f"adding rows to {collection} failed while committing the transaction; "
                    f"check whether the new documents were kept before running again: {exc}",
                ) from exc
    else:
        inserted, already_present = _add_new_standalone(
            db[collection],
            docs,
            key_fields,
            deadline,
            collection,
        )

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
    if action == "read":
        parse_read_target(req)

    raw_timeout = req.get("timeout_ms")
    timeout_ms: int | None = int(raw_timeout) if raw_timeout is not None else None
    uri, kwargs = build_client_kwargs(conn, timeout_ms)
    deadline: float | None = (
        time.monotonic() + max(0.5, timeout_ms / 1000.0) if timeout_ms is not None else None
    )

    from pymongo import MongoClient

    client = MongoClient(uri, **kwargs) if uri is not None else MongoClient(**kwargs)
    try:
        db = client[conn["database"].strip()]
        return ACTIONS[action](client, db, req, deadline)
    finally:
        client.close()


def _install_sigterm_handler() -> None:
    def _handle(_signum: int, _frame: Any) -> None:
        # Ignore any second SIGTERM (e.g. forwarded by uv after arc already signalled
        # this process) so staging drop or standalone rollback runs to completion within
        # the grace period before SIGKILL.
        signal.signal(signal.SIGTERM, signal.SIG_IGN)
        raise SystemExit(143)

    signal.signal(signal.SIGTERM, _handle)


def main(argv: list[str] | None = None) -> int:
    _install_sigterm_handler()
    # Signal the Rust host that uv has finished resolving Python/pymongo and the script
    # itself is now running, so browsing timeouts exclude cold-cache dependency install.
    _emit_progress("started")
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
