# /// script
# requires-python = ">=3.11"
# dependencies = ["snowflake-connector-python==5.4.0"]
# ///
"""database_write@1 Snowflake helper — load Parquet into a temporary table and write in one transaction.

DuckDB's Snowflake extension attaches read-only, so `database_write@1` exports the
Protocol's table to a local Parquet file and runs this frozen script under `uv`.

Credentials arrive in a mode-0600 JSON file (`--auth-file`), never in argv or the
environment. `client_store_temporary_credential` is always False so the connector
stores nothing in the system Keychain.

`snowflake.connector` is imported lazily inside `open_connection()`, so every check,
quoting helper, type mapping, SQL generator, and transaction flow is importable and
tested with the standard library alone.
"""
from __future__ import annotations

import argparse
import json
import os
import re
import sys
import time
from typing import Any, Callable

ERROR_TRAILER_PREFIX = "arc-snowflake-error: "


class WriteError(Exception):
    """Structured failure reported back to arc's `database_write@1` operator."""

    def __init__(
        self,
        kind: str,
        message: str,
        added_columns: list[list[str]] | None = None,
    ) -> None:
        super().__init__(message)
        self.kind = kind  # "failed" | "left" | "unsure"
        self.message = message
        self.added_columns = list(added_columns or [])


def sf_ident(value: str) -> str:
    """Double-quoted Snowflake identifier."""
    return '"' + value.replace('"', '""') + '"'


def sf_literal(value: str) -> str:
    """Single-quoted Snowflake string literal."""
    return "'" + value.replace("\\", "\\\\").replace("'", "''") + "'"


def sf_like_exact(value: str) -> str:
    """Snowflake LIKE pattern matching `value` literally."""
    escaped = (
        value.replace("\\", "\\\\")
        .replace("%", "\\%")
        .replace("_", "\\_")
    )
    return sf_literal(escaped)


def sf_table(database: str | None, schema: str, table: str) -> str:
    """Fully qualified quoted Snowflake table name."""
    if database and database.strip():
        return f"{sf_ident(database.strip())}.{sf_ident(schema)}.{sf_ident(table)}"
    return f"{sf_ident(schema)}.{sf_ident(table)}"


def sf_file_uri(path: str) -> str:
    """Format a local filesystem path as a quoted Snowflake PUT file:// URI."""
    norm = path.replace("\\", "/")
    if norm.startswith("/"):
        uri = f"file://{norm}"
    else:
        uri = f"file:///{norm}"
    return sf_literal(uri)


def duckdb_type_to_snowflake(duck_type: str) -> str:
    """Map a DuckDB column type name to the closest Snowflake SQL type."""
    ty = duck_type.strip()
    upper = ty.upper()
    if upper.endswith("]") and "[" in upper:
        return "ARRAY"
    if upper.startswith(("STRUCT(", "MAP(", "UNION(")) or upper == "JSON":
        return "VARIANT"
    if upper in ("TIMESTAMP WITH TIME ZONE", "TIMESTAMPTZ"):
        return "TIMESTAMP_TZ"
    if upper.startswith("TIMESTAMP_TZ"):
        return "TIMESTAMP_TZ"
    if upper in ("TIMESTAMP", "DATETIME") or upper.startswith(("TIMESTAMP_S", "TIMESTAMP_MS", "TIMESTAMP_NS", "TIMESTAMP_NTZ")):
        return "TIMESTAMP_NTZ"
    if upper == "DATE":
        return "DATE"
    if upper == "TIME" or upper.startswith("TIME "):
        return "TIME"
    if upper in ("BOOLEAN", "BOOL"):
        return "BOOLEAN"
    if upper in (
        "TINYINT",
        "SMALLINT",
        "INTEGER",
        "INT",
        "INT1",
        "INT2",
        "INT4",
        "INT8",
        "BIGINT",
        "HUGEINT",
        "UTINYINT",
        "USMALLINT",
        "UINTEGER",
        "UBIGINT",
        "UHUGEINT",
    ):
        return "NUMBER(38,0)"
    if upper in ("FLOAT", "REAL", "FLOAT4", "DOUBLE", "FLOAT8"):
        return "FLOAT"
    if upper in ("BLOB", "BYTEA", "BINARY", "VARBINARY"):
        return "BINARY"
    m = re.match(r"^(?:DECIMAL|NUMERIC)\s*\(\s*(\d+)\s*,\s*(\d+)\s*\)$", upper)
    if m:
        p = min(max(int(m.group(1)), 1), 38)
        s = min(max(int(m.group(2)), 0), p)
        return f"NUMBER({p},{s})"
    if upper in ("VARCHAR", "TEXT", "STRING", "CHAR", "UUID"):
        return "VARCHAR"
    return "VARCHAR"


def parse_sf_data_type(raw: str) -> str:
    """Parse Snowflake's JSON `data_type` from SHOW COLUMNS into a Snowflake SQL type."""
    try:
        val = json.loads(raw)
    except (ValueError, TypeError):
        return str(raw).strip() or "VARCHAR"
    if not isinstance(val, dict):
        return str(raw).strip() or "VARCHAR"
    kind = str(val.get("type") or "").upper()
    if kind == "FIXED":
        p = val.get("precision")
        s = val.get("scale")
        if p is not None and s is not None:
            return f"NUMBER({int(p)},{int(s)})"
        if p is not None:
            return f"NUMBER({int(p)},0)"
        return "NUMBER"
    if kind == "TEXT":
        length = val.get("length")
        fixed = bool(val.get("fixed", False))
        if fixed and length is not None:
            return f"CHAR({int(length)})"
        if length is not None and int(length) < 16_777_216:
            return f"VARCHAR({int(length)})"
        return "VARCHAR"
    if kind == "REAL":
        return "FLOAT"
    if kind in ("TIME", "TIMESTAMP_TZ", "TIMESTAMP_LTZ", "TIMESTAMP_NTZ"):
        scale = val.get("scale")
        if scale is not None:
            return f"{kind}({int(scale)})"
        return kind
    if kind:
        return kind
    return "VARCHAR"


def _is_missing_or_denied(exc: Exception) -> bool:
    lower = str(exc).lower()
    return (
        "does not exist or not authorized" in lower
        or "object does not exist, or operation cannot be performed" in lower
        or "002043" in lower
        or "insufficient privileges" in lower
    )


def _is_confirmed_snowflake_rejection(exc: Exception) -> bool:
    """Return True only when `exc` is positively a server-side Snowflake SQL rejection.

    Fails closed on transport, HTTP, timeout, cancellation, and unknown exceptions so
    an ambiguous DDL failure probes `SHOW COLUMNS` or reports `unsure` instead of
    claiming the server undid it.
    """
    cls_name = type(exc).__name__
    errno = getattr(exc, "errno", None)
    sqlstate = getattr(exc, "sqlstate", None)
    is_sf_sql_error = cls_name == "ProgrammingError" or (
        isinstance(errno, int) and isinstance(sqlstate, str) and bool(sqlstate)
    )
    if not is_sf_sql_error:
        return False

    # Snowflake timeout/cancellation and client/HTTP error numbers are not confirmed rollbacks.
    if isinstance(errno, int) and (errno == 604 or 250000 <= errno < 300000):
        return False
    if isinstance(sqlstate, str) and (sqlstate == "57014" or sqlstate.startswith("08")):
        return False

    lower = str(exc).lower()
    ambiguous = (
        "timed out",
        "timeout",
        "connection reset",
        "connection aborted",
        "connection closed",
        "broken pipe",
        "unexpected eof",
        "eof occurred",
        "network",
        "socket",
        "interrupted",
        "cancelled",
        "canceled",
    )
    return not any(word in lower for word in ambiguous)


def _is_statement_timeout(exc: Exception) -> bool:
    """Return True when `exc` is Snowflake's server-side statement timeout cancellation
    (distinct from an explicit user cancel)."""
    lower = str(exc).lower()
    if "statement reached its statement or warehouse timeout" in lower:
        return True
    errno = getattr(exc, "errno", None)
    return isinstance(errno, int) and errno == 604 and "timeout" in lower


def _emit_milestone(payload: dict[str, Any]) -> None:
    """Write one flushed JSON progress line to stdout before/after mutating DDL or COMMIT."""
    sys.stdout.write(json.dumps(payload, separators=(",", ":"), ensure_ascii=True) + "\n")
    sys.stdout.flush()


def _col_map(cursor: Any) -> dict[str, int]:
    desc = getattr(cursor, "description", None) or []
    return {str(col[0]).lower(): idx for idx, col in enumerate(desc)}


def _cell(row: tuple[Any, ...], cmap: dict[str, int], name: str, fallback: int) -> str:
    idx = cmap.get(name, fallback)
    if 0 <= idx < len(row) and row[idx] is not None:
        return str(row[idx])
    return ""


def _sf_schema_scope(database: str | None, schema: str) -> str:
    if database:
        return f"IN SCHEMA {sf_ident(database)}.{sf_ident(schema)}"
    return f"IN SCHEMA {sf_ident(schema)}"


def _resolve_database(cursor: Any, raw_db: str | None) -> str | None:
    if not raw_db or not raw_db.strip():
        return None
    db = raw_db.strip()
    try:
        cursor.execute(f"SHOW DATABASES LIKE {sf_like_exact(db)}")
        rows = cursor.fetchall() or []
        cmap = _col_map(cursor)
        names = [_cell(r, cmap, "name", 1) for r in rows if _cell(r, cmap, "name", 1)]
        for name in names:
            if name == db:
                return name
        ci = [n for n in names if n.lower() == db.lower()]
        if len(ci) == 1:
            return ci[0]
        if len(ci) > 1:
            raise WriteError(
                "failed",
                f"database {db} is ambiguous: matches {_list_names(sorted(ci))}; "
                "use the exact database name",
            )
    except WriteError:
        raise
    except Exception as exc:
        if not _is_missing_or_denied(exc):
            raise

    upper = db.upper()
    if upper == db:
        return db
    try:
        cursor.execute(f"SHOW SCHEMAS IN DATABASE {sf_ident(db)} LIMIT 1")
        return db
    except Exception as first_err:
        if not _is_missing_or_denied(first_err):
            raise
        try:
            cursor.execute(f"SHOW SCHEMAS IN DATABASE {sf_ident(upper)} LIMIT 1")
            return upper
        except Exception as second_err:
            if _is_missing_or_denied(second_err):
                return db
            raise


def _resolve_existing_schema(cursor: Any, database: str | None, raw_schema: str) -> str:
    """Resolve `raw_schema` casing against existing schemas so new tables land in the
    existing schema (e.g. `public` -> `PUBLIC`). Refuses ambiguous case-insensitive matches."""
    schema = raw_schema.strip() or "PUBLIC"
    scope = f"IN DATABASE {sf_ident(database)}" if database else ""
    sql = f"SHOW SCHEMAS LIKE {sf_like_exact(schema)} {scope}".strip()
    try:
        cursor.execute(sql)
        rows = cursor.fetchall() or []
        cmap = _col_map(cursor)
        names = [_cell(r, cmap, "name", 1) for r in rows]
        for name in names:
            if name == schema:
                return name
        ci = [n for n in names if n.lower() == schema.lower()]
        if len(ci) == 1:
            return ci[0]
        if len(ci) > 1:
            raise WriteError(
                "failed",
                f"schema {schema} is ambiguous: matches {_list_names(sorted(ci))}; "
                "use the exact schema name",
            )
    except WriteError:
        raise
    except Exception as exc:
        if not _is_missing_or_denied(exc):
            raise
    return schema


def _find_relation(
    cursor: Any,
    database: str | None,
    schema: str,
    table: str,
) -> tuple[str, str, str] | None:
    """Return `(actual_schema, actual_name, kind)` where `kind` is 'table' or 'view',
    or None if no matching table or view exists in `schema`. Considers tables and views
    together so an exact view match beats a case-insensitive table match, and refuses
    ambiguous case-insensitive matches."""
    like = sf_like_exact(table)
    scope = _sf_schema_scope(database, schema)
    candidates: list[tuple[str, str, str]] = []

    try:
        cursor.execute(f"SHOW TABLES LIKE {like} {scope}")
        rows = cursor.fetchall() or []
        cmap = _col_map(cursor)
        for r in rows:
            rel_schema = _cell(r, cmap, "schema_name", 3) or schema
            rel_name = _cell(r, cmap, "name", 1)
            if rel_name:
                candidates.append((rel_schema, rel_name, "table"))
    except Exception as exc:
        if not _is_missing_or_denied(exc):
            raise

    try:
        cursor.execute(f"SHOW VIEWS LIKE {like} {scope}")
        rows = cursor.fetchall() or []
        cmap = _col_map(cursor)
        for r in rows:
            rel_schema = _cell(r, cmap, "schema_name", 4) or schema
            rel_name = _cell(r, cmap, "name", 1)
            if rel_name:
                candidates.append((rel_schema, rel_name, "view"))
    except Exception as exc:
        if not _is_missing_or_denied(exc):
            raise

    exact = [m for m in candidates if m[1] == table]
    if len(exact) == 1:
        return exact[0]
    if len(exact) > 1:
        raise WriteError(
            "failed",
            f"{schema}.{table} is ambiguous: matches "
            f"{_list_names(sorted(f'{n} ({k})' for _, n, k in exact))}",
        )

    ci = [m for m in candidates if m[1].lower() == table.lower()]
    if len(ci) == 1:
        return ci[0]
    if len(ci) > 1:
        raise WriteError(
            "failed",
            f"{schema}.{table} is ambiguous: matches "
            f"{_list_names(sorted(f'{n} ({k})' for _, n, k in ci))}; "
            "use the exact table name",
        )
    return None


def _resolve_dest_column(
    col: str, existing_cols: list[dict[str, Any]], into: str
) -> dict[str, Any] | None:
    """Resolve `col` against `existing_cols` preferring an exact match and refusing
    ambiguous case-insensitive matches."""
    for c in existing_cols:
        if c["name"] == col:
            return c
    ci = [c for c in existing_cols if c["name"].lower() == col.lower()]
    if len(ci) == 1:
        return ci[0]
    if len(ci) > 1:
        raise WriteError(
            "failed",
            f"{into} has more than one column matching {col} "
            f"({_list_names(sorted(c['name'] for c in ci))}); match the exact column name",
        )
    return None


def _resolve_source_column(
    name: str, source: list[tuple[str, str]], label: str
) -> tuple[str, str] | None:
    """Resolve `name` against `source` `(col, type)` pairs preferring exact spelling and
    refusing ambiguous case-insensitive matches."""
    for col, ty in source:
        if col == name:
            return (col, ty)
    ci = [(col, ty) for col, ty in source if col.lower() == name.lower()]
    if len(ci) == 1:
        return ci[0]
    if len(ci) > 1:
        raise WriteError(
            "failed",
            f"{label} has more than one column matching {name} "
            f"({_list_names(sorted(c for c, _ in ci))}); match the exact column name",
        )
    return None


def _show_columns(cursor: Any, full_table: str) -> list[dict[str, Any]]:
    cursor.execute(f"SHOW COLUMNS IN TABLE {full_table}")
    rows = cursor.fetchall() or []
    cmap = _col_map(cursor)
    cols: list[dict[str, Any]] = []
    for row in rows:
        name = _cell(row, cmap, "column_name", 2)
        raw_ty = _cell(row, cmap, "data_type", 3)
        null_flag = _cell(row, cmap, "null?", 4)
        default_val = _cell(row, cmap, "default", 5)
        auto_val = _cell(row, cmap, "autoincrement", 10)
        nullable = null_flag.upper() not in ("NOT_NULL", "FALSE")
        fills_itself = bool(default_val.strip() or auto_val.strip())
        cols.append(
            {
                "name": name,
                "sf_type": parse_sf_data_type(raw_ty),
                "nullable": nullable,
                "fills_itself": fills_itself,
            }
        )
    return cols


def _referenced_by_other_tables(
    cursor: Any,
    full_table: str,
    actual_schema: str,
    actual_name: str,
) -> list[str]:
    """Return sorted `schema.table` names of other tables referencing `full_table` via FK."""
    try:
        cursor.execute(f"SHOW EXPORTED KEYS IN TABLE {full_table}")
        rows = cursor.fetchall() or []
        cmap = _col_map(cursor)
    except Exception as exc:
        if _is_missing_or_denied(exc):
            into = f"{actual_schema}.{actual_name}"
            raise WriteError(
                "failed",
                f"{into} cannot be replaced: arc could not read the table's foreign-key "
                "constraints, so it cannot verify that no other table points to its rows; "
                "use mode: add_new or grant read access to INFORMATION_SCHEMA constraints",
            ) from exc
        raise

    this_key = (actual_schema, actual_name)
    pointing: set[str] = set()
    for row in rows:
        pk_db = _cell(row, cmap, "pk_database_name", 1)
        fk_db = _cell(row, cmap, "fk_database_name", 5)
        fk_schema = _cell(row, cmap, "fk_schema_name", 6)
        fk_table = _cell(row, cmap, "fk_table_name", 7)
        if not fk_table:
            continue
        same_db = (not fk_db) or (not pk_db) or (fk_db == pk_db)
        if same_db and (fk_schema, fk_table) == this_key:
            continue
        if not same_db:
            other = f"{fk_db}.{fk_schema}.{fk_table}" if fk_schema else f"{fk_db}.{fk_table}"
        else:
            other = f"{fk_schema}.{fk_table}" if fk_schema else fk_table
        pointing.add(other)
    return sorted(pointing)


def _affected_count(cursor: Any, fallback: int) -> int:
    row = cursor.fetchone()
    if row is not None and len(row) > 0 and row[0] is not None:
        try:
            return max(0, int(row[0]))
        except (TypeError, ValueError):
            pass
    rc = getattr(cursor, "rowcount", None)
    if isinstance(rc, int) and rc >= 0:
        return rc
    return fallback


def _list_names(names: list[str]) -> str:
    return ", ".join(names)


def execute_write(
    cursor: Any,
    req: dict[str, Any],
    *,
    clock: Callable[[], float] = time.time,
) -> dict[str, Any]:
    """Inspect destination, load Parquet into a temporary table, and apply in one transaction."""
    conn_name = str(req["connection_name"])
    step_name = str(req["step_name"])
    raw_db = req.get("database")
    raw_schema = str(req.get("schema") or "PUBLIC")
    raw_table = str(req["table"])
    mode = str(req["mode"])
    keys = [str(k) for k in req.get("key") or []]
    existing_flag = bool(req.get("existing", False))
    made = req.get("made")  # None or {"table": "SCHEMA.NAME", "columns": [[col, duck_ty], ...]}
    source: list[tuple[str, str]] = [(str(c), str(t)) for c, t in req["columns"]]
    offered_rows = int(req.get("offered_rows", 0))
    parquet_path = str(req["parquet_path"])
    raw_deadline_epoch = req.get("deadline_epoch")
    raw_timeout = req.get("timeout_seconds")
    if raw_deadline_epoch is not None:
        deadline: float | None = float(raw_deadline_epoch)
    elif raw_timeout is not None and float(raw_timeout) > 0:
        deadline = clock() + float(raw_timeout)
    else:
        deadline = None

    headroom_seconds = 2.0
    near_deadline_margin_seconds = 2.0

    def remaining_statement_timeout(
        altered: list[list[str]] | None = None,
    ) -> int | None:
        if deadline is None:
            return None
        left = deadline - clock()
        if left <= 0:
            if altered:
                added_names = _list_names([c for c, _ in altered])
                raise WriteError(
                    "left",
                    f"the step's time limit ran out. Added column(s) {added_names} stayed on {into}",
                    altered,
                )
            raise WriteError("timeout", "the step's time limit ran out")
        return max(1, int(left - headroom_seconds))

    def refresh_statement_timeout(
        altered: list[list[str]] | None = None,
    ) -> None:
        limit = remaining_statement_timeout(altered)
        if limit is None:
            return
        cursor.execute(f"ALTER SESSION SET STATEMENT_TIMEOUT_IN_SECONDS = {limit}")

    def execute_bounded(
        sql: str,
        altered: list[list[str]] | None = None,
    ) -> None:
        limit = remaining_statement_timeout(altered)
        if limit is None:
            cursor.execute(sql)
        else:
            cursor.execute(sql, timeout=limit)

    def is_step_deadline_timeout(exc: BaseException) -> bool:
        if deadline is None or not _is_statement_timeout(exc):
            return False
        return (deadline - clock()) <= (headroom_seconds + near_deadline_margin_seconds)

    database = _resolve_database(cursor, raw_db)
    resolved_schema = _resolve_existing_schema(cursor, database, raw_schema)
    found = _find_relation(cursor, database, resolved_schema, raw_table)

    create = False
    made_here = False
    add_columns: list[tuple[str, str]] = []
    dest_cols_for_source: list[str] = []
    temp_col_types: list[str] = []

    if found is None:
        create = True
        made_here = True
        actual_schema = resolved_schema
        actual_name = raw_table
        into = f"{actual_schema}.{actual_name}"
        dest_cols_for_source = [col for col, _ in source]
        temp_col_types = [duckdb_type_to_snowflake(ty) for _, ty in source]
    else:
        actual_schema, actual_name, kind = found
        into = f"{actual_schema}.{actual_name}"
        if kind == "view":
            raise WriteError(
                "failed",
                f"{into} is a view in {conn_name}, and database_write writes to a table; "
                "name a table in `into`",
            )
        full_dest = sf_table(database, actual_schema, actual_name)

        made_matches = False
        if isinstance(made, dict):
            db_ok = True
            if isinstance(made.get("database"), str):
                db_ok = database is not None and made["database"] == database
            if db_ok and isinstance(made.get("schema"), str) and isinstance(made.get("table"), str):
                made_matches = (made["schema"], made["table"]) == (actual_schema, actual_name)
            elif db_ok and isinstance(made.get("table"), str):
                made_matches = made["table"] == into
        made_here = made_matches
        if not made_here and not existing_flag:
            raise WriteError(
                "failed",
                f"{into} already exists in {conn_name}, and this Protocol did not make it. "
                f"If you mean to use it, add existing: true to step '{step_name}'",
            )

        if mode == "replace":
            pointing = _referenced_by_other_tables(cursor, full_dest, actual_schema, actual_name)
            if pointing:
                raise WriteError(
                    "failed",
                    f"{into} cannot be replaced: {_list_names(pointing)} point to its rows",
                )

        existing_cols = _show_columns(cursor, full_dest)
        resolved_dest_cols: list[dict[str, Any] | None] = []
        matched_dest_names: set[str] = set()
        for col, _ in source:
            dest_col = _resolve_dest_column(col, existing_cols, into)
            if dest_col is not None:
                if dest_col["name"] in matched_dest_names:
                    raise WriteError(
                        "failed",
                        f"{step_name} maps more than one column to {dest_col['name']} on {into}",
                    )
                matched_dest_names.add(dest_col["name"])
            resolved_dest_cols.append(dest_col)

        lacking = [
            (col, ty)
            for (col, ty), dest_col in zip(source, resolved_dest_cols)
            if dest_col is None
        ]
        needed = [
            c["name"]
            for c in existing_cols
            if (not c["nullable"])
            and (not c["fills_itself"])
            and (c["name"] not in matched_dest_names)
        ]

        differs: list[str] = []
        if made_here:
            made_cols: list[tuple[str, str]] = [
                (str(c), str(t)) for c, t in (made.get("columns") or [])
            ]
            gone = [
                c for c, _ in made_cols if _resolve_source_column(c, source, step_name) is None
            ]
            if gone:
                differs.append(
                    f"{step_name} no longer has {_list_names(gone)}, which it had when it made {into}"
                )
            made_lower = {c.lower(): (c, t) for c, t in made_cols}
            lost = [
                c
                for c, _ in lacking
                if any(mc == c for mc, _ in made_cols) or c.lower() in made_lower
            ]
            if lost:
                differs.append(
                    f"{into} no longer has {_list_names(lost)}, which {step_name} put there"
                )
            for col, was in made_cols:
                now_pair = _resolve_source_column(col, source, step_name)
                if now_pair is not None and now_pair[1] != was:
                    differs.append(
                        f"{col} was {was} when {step_name} made {into}, and is now {now_pair[1]}"
                    )
        elif lacking:
            differs.append(
                f"{step_name} has {_list_names([c for c, _ in lacking])}, which {into} lacks"
            )

        if needed:
            differs.append(f"{into} needs {_list_names(needed)}, which {step_name} lacks")

        if differs:
            raise WriteError("failed", f"{into} does not match {step_name}: {'; '.join(differs)}")

        add_columns = lacking
        for (col, ty), existing_col in zip(source, resolved_dest_cols):
            if existing_col is not None:
                dest_cols_for_source.append(existing_col["name"])
                temp_col_types.append(existing_col["sf_type"])
            else:
                dest_cols_for_source.append(col)
                temp_col_types.append(duckdb_type_to_snowflake(ty))

    full_dest = sf_table(database, actual_schema, actual_name)
    nonce = f"{int(time.time())}_{os.getpid()}"
    temp_name = f"_arcform_tmp_{nonce}"
    stage_name = f"_arcform_stg_{nonce}"
    temp_full = sf_table(database, actual_schema, temp_name)
    stage_full = sf_table(database, actual_schema, stage_name)

    # 1. Stage rows into a session-scoped TEMPORARY TABLE before BEGIN, because Snowflake
    #    DDL implicitly commits any open transaction. Temp columns are nullable so any
    #    NOT NULL constraint on the destination triggers inside the transaction and rolls back.
    col_defs = ", ".join(
        f"{sf_ident(col)} {sf_ty}"
        for (col, _), sf_ty in zip(source, temp_col_types)
    )
    try:
        refresh_statement_timeout()
        cursor.execute(f"CREATE TEMPORARY TABLE {temp_full} ({col_defs})")

        if offered_rows > 0:
            cursor.execute(f"CREATE TEMPORARY STAGE {stage_full} FILE_FORMAT = (TYPE = PARQUET)")
            cursor.execute(
                f"PUT {sf_file_uri(parquet_path)} @{stage_full} AUTO_COMPRESS=FALSE OVERWRITE=TRUE"
            )
            refresh_statement_timeout()
            cursor.execute(
                f"COPY INTO {temp_full} FROM @{stage_full} "
                "FILE_FORMAT = (TYPE = PARQUET) "
                "MATCH_BY_COLUMN_NAME = CASE_SENSITIVE "
                "ON_ERROR = ABORT_STATEMENT"
            )

        # Map each key to its exact source column spelling and paired destination column spelling.
        dest_by_exact_src = {
            src_col: dst_col
            for (src_col, _), dst_col in zip(source, dest_cols_for_source)
        }
        src_keys: list[str] = []
        dst_keys: list[str] = []
        for k in keys:
            pair = _resolve_source_column(k, source, step_name)
            src_col = pair[0] if pair is not None else k
            src_keys.append(src_col)
            dst_keys.append(dest_by_exact_src.get(src_col, src_col))

        # 2. For `add_new` on an existing table, verify keys as Snowflake holds them in the
        #    temp table (catches coercion collisions such as 1.2 and 1.4 in a NUMBER(38,0) key).
        if mode == "add_new" and not create and offered_rows > 0:
            null_pred = " OR ".join(f"{sf_ident(k)} IS NULL" for k in src_keys)
            execute_bounded(f"SELECT COUNT(*) FROM {temp_full} WHERE {null_pred}")
            null_count = _affected_count(cursor, 0)
            if null_count > 0:
                raise WriteError(
                    "failed",
                    f"{null_count} rows of {step_name} have no {_list_names(keys)}",
                )
            group_cols = ", ".join(sf_ident(k) for k in src_keys)
            execute_bounded(
                f"SELECT COUNT(*) FROM (SELECT 1 FROM {temp_full} GROUP BY {group_cols} HAVING COUNT(*) > 1)"
            )
            dup_count = _affected_count(cursor, 0)
            if dup_count > 0:
                raise WriteError(
                    "failed",
                    f"{dup_count} values of {_list_names(keys)} appear more than once in {step_name}",
                )
    except WriteError:
        raise
    except Exception as exc:
        if is_step_deadline_timeout(exc):
            raise WriteError("timeout", "the step's time limit ran out") from exc
        raise

    # 3. Add new columns to a table this step made, BEFORE BEGIN (Snowflake DDL commits
    #    implicitly). Track columns already added so a later failure or timeout reports
    #    them accurately.
    altered_columns: list[list[str]] = []
    if not create and add_columns:
        for col, duck_ty in add_columns:
            refresh_statement_timeout(altered_columns)
            sf_ty = duckdb_type_to_snowflake(duck_ty)
            _emit_milestone(
                {"progress": "alter_starting", "column": col, "duck_type": duck_ty}
            )
            try:
                cursor.execute(f"ALTER TABLE {full_dest} ADD COLUMN {sf_ident(col)} {sf_ty}")
            except Exception as exc:
                if not _is_confirmed_snowflake_rejection(exc):
                    try:
                        now_cols = _show_columns(cursor, full_dest)
                        if any(c["name"].lower() == col.lower() for c in now_cols):
                            altered_columns.append([col, duck_ty])
                            _emit_milestone(
                                {
                                    "progress": "alter_committed",
                                    "column": col,
                                    "duck_type": duck_ty,
                                }
                            )
                    except Exception:
                        raise WriteError(
                            "unsure",
                            f"the write to {into} failed while adding column {col}: {exc}. "
                            f"The column may have been added, so look at {into} before running this again",
                            altered_columns,
                        ) from exc
                if altered_columns:
                    added_names = _list_names([c for c, _ in altered_columns])
                    raise WriteError(
                        "left",
                        f"the write to {into} failed and its rows were undone: {exc}. "
                        f"Added column(s) {added_names} stayed on {into}",
                        altered_columns,
                    ) from exc
                raise WriteError(
                    "failed",
                    f"the write to {into} failed and was undone, so it holds what it held before: {exc}",
                ) from exc
            altered_columns.append([col, duck_ty])
            _emit_milestone(
                {"progress": "alter_committed", "column": col, "duck_type": duck_ty}
            )

    # 4. Apply staged rows to the destination atomically.
    src_select = ", ".join(sf_ident(c) for c, _ in source)
    dst_insert_cols = ", ".join(sf_ident(c) for c in dest_cols_for_source)
    deleted = 0
    inserted = 0
    already_present = 0

    if create:
        refresh_statement_timeout()
        _emit_milestone({"progress": "creating"})
        try:
            cursor.execute(
                f"CREATE TABLE {full_dest} AS SELECT {src_select} FROM {temp_full}"
            )
            inserted = offered_rows
        except Exception as exc:
            if not _is_confirmed_snowflake_rejection(exc):
                raise WriteError(
                    "unsure",
                    f"the write to {into} failed while creating {into}: {exc}. "
                    f"The table may have been created, so look at {into} before running this again",
                ) from exc
            raise WriteError(
                "failed",
                f"the write to {into} failed and was undone, so it holds what it held before: {exc}",
            ) from exc
    elif mode == "add_new" and offered_rows == 0:
        inserted = 0
        already_present = 0
    else:
        refresh_statement_timeout(altered_columns)
        committing = False
        try:
            cursor.execute("BEGIN")
            if mode == "replace":
                execute_bounded(f"DELETE FROM {full_dest}", altered_columns)
                deleted = _affected_count(cursor, 0)
                if offered_rows > 0:
                    execute_bounded(
                        f"INSERT INTO {full_dest} ({dst_insert_cols}) "
                        f"SELECT {src_select} FROM {temp_full}",
                        altered_columns,
                    )
                    inserted = _affected_count(cursor, offered_rows)
                else:
                    inserted = 0
            else:
                on_clause = " AND ".join(
                    f"T.{sf_ident(dk)} = S.{sf_ident(sk)}"
                    for dk, sk in zip(dst_keys, src_keys)
                )
                src_vals = ", ".join(f"S.{sf_ident(c)}" for c, _ in source)
                execute_bounded(
                    f"MERGE INTO {full_dest} AS T "
                    f"USING {temp_full} AS S "
                    f"ON {on_clause} "
                    f"WHEN NOT MATCHED THEN INSERT ({dst_insert_cols}) VALUES ({src_vals})",
                    altered_columns,
                )
                inserted = _affected_count(cursor, 0)
                already_present = max(0, offered_rows - inserted)

            remaining_statement_timeout(altered_columns)
            committing = True
            _emit_milestone({"progress": "committing"})
            cursor.execute("COMMIT")
            committing = False
        except Exception as exc:
            try:
                cursor.execute("ROLLBACK")
            except Exception:
                pass
            if committing:
                raise WriteError(
                    "unsure",
                    f"the write to {into} was sent, and Snowflake did not confirm it kept it, "
                    f"so look at {into} before running this again: {exc}",
                    altered_columns,
                ) from exc
            if isinstance(exc, WriteError):
                raise
            if altered_columns:
                added_names = _list_names([c for c, _ in altered_columns])
                raise WriteError(
                    "left",
                    f"the write to {into} failed and its rows were undone: {exc}. "
                    f"Added column(s) {added_names} stayed on {into}",
                    altered_columns,
                ) from exc
            if is_step_deadline_timeout(exc):
                raise WriteError("timeout", "the step's time limit ran out") from exc
            raise WriteError(
                "failed",
                f"the write to {into} failed and was undone, so it holds what it held before: {exc}",
            ) from exc

    return {
        "database": database,
        "schema": actual_schema,
        "table": actual_name,
        "into": into,
        "created": create,
        "deleted": deleted,
        "inserted": inserted,
        "already_present": already_present,
        "added_columns": [col for col, _ in add_columns],
        "made_here": made_here,
    }


def _scrub(text: str, secrets: list[str]) -> str:
    out = text
    for secret in secrets:
        if secret:
            out = out.replace(secret, "[REDACTED]")
    return out


def _normalize_account(account: str) -> str:
    trimmed = account.strip()
    suffix = ".snowflakecomputing.com"
    if trimmed.lower().endswith(suffix):
        trimmed = trimmed[: -len(suffix)]
    return trimmed


def build_connect_params(
    auth: dict[str, Any],
    *,
    database: str | None,
    schema: str | None,
    timeout_seconds: int | None,
) -> tuple[dict[str, Any], list[str]]:
    """Build keyword arguments for `snowflake.connector.connect` and the secret scrub list.

    Always sets `client_store_temporary_credential=False` so the connector never writes
    credentials to the system Keychain.
    """
    if not isinstance(auth, dict):
        raise ValueError("--auth-file must contain a JSON object")
    raw_account = auth.get("account")
    if not isinstance(raw_account, str) or not raw_account.strip():
        raise ValueError("--auth-file requires a non-empty 'account'")

    auth_type = auth.get("auth_type")
    secrets: list[str] = []
    session_parameters: dict[str, Any] = {"TIMEZONE": "UTC"}
    if timeout_seconds is not None and timeout_seconds > 0:
        session_parameters["STATEMENT_TIMEOUT_IN_SECONDS"] = int(timeout_seconds)

    params: dict[str, Any] = {
        "account": _normalize_account(raw_account),
        "client_store_temporary_credential": False,
        "autocommit": True,
        "session_parameters": session_parameters,
    }
    if timeout_seconds is not None and timeout_seconds > 0:
        params["network_timeout"] = int(timeout_seconds)
        params["login_timeout"] = min(int(timeout_seconds), 60)

    if database and database.strip():
        params["database"] = database.strip()
    if schema and schema.strip():
        params["schema"] = schema.strip()
    if auth.get("warehouse"):
        params["warehouse"] = str(auth["warehouse"]).strip()
    if auth.get("role"):
        params["role"] = str(auth["role"]).strip()

    if auth_type == "oauth":
        token = auth.get("token")
        if not isinstance(token, str) or not token:
            raise ValueError("--auth-file oauth requires a non-empty 'token'")
        params["authenticator"] = "oauth"
        params["token"] = token
        secrets.append(token)
        if auth.get("user"):
            params["user"] = str(auth["user"])
    elif auth_type == "password":
        user = auth.get("user")
        password = auth.get("password")
        if not isinstance(user, str) or not user:
            raise ValueError("--auth-file password auth requires a non-empty 'user'")
        if not isinstance(password, str) or not password:
            raise ValueError("--auth-file password auth requires a non-empty 'password'")
        params["user"] = user
        params["password"] = password
        secrets.append(password)
    elif auth_type == "key_pair":
        user = auth.get("user")
        private_key = auth.get("private_key")
        if not isinstance(user, str) or not user:
            raise ValueError("--auth-file key_pair auth requires a non-empty 'user'")
        if not isinstance(private_key, str) or not private_key:
            raise ValueError("--auth-file key_pair auth requires a non-empty 'private_key'")
        params["user"] = user
        params["private_key_raw"] = private_key
        secrets.append(private_key)
        passphrase = auth.get("private_key_password")
        if isinstance(passphrase, str) and passphrase:
            params["private_key_passphrase"] = passphrase
            secrets.append(passphrase)
    else:
        raise ValueError("--auth-file 'auth_type' must be one of oauth, password, key_pair")

    return params, secrets


def _load_json_file(path: str, label: str) -> dict[str, Any]:
    try:
        with open(path, "r", encoding="utf-8") as fh:
            data = json.load(fh)
    except OSError as exc:
        raise ValueError(f"{label} could not be read: {exc.strerror or type(exc).__name__}")
    except json.JSONDecodeError:
        raise ValueError(f"{label} is not valid JSON")
    if not isinstance(data, dict):
        raise ValueError(f"{label} must contain a JSON object")
    return data


def open_connection(params: dict[str, Any]) -> Any:
    """Open a live Snowflake connection via `snowflake-connector-python`."""
    import snowflake.connector  # type: ignore[import-not-found]

    connect_kwargs = dict(params)
    raw_key = connect_kwargs.pop("private_key_raw", None)
    passphrase = connect_kwargs.pop("private_key_passphrase", None)
    if raw_key is not None:
        if "-----BEGIN" in raw_key or "\n" in raw_key:
            from cryptography.hazmat.primitives import serialization  # type: ignore[import-not-found]

            pwd = passphrase.encode("utf-8") if passphrase else None
            p_key = serialization.load_pem_private_key(raw_key.encode("utf-8"), password=pwd)
            connect_kwargs["private_key"] = p_key.private_bytes(
                encoding=serialization.Encoding.DER,
                format=serialization.PrivateFormat.PKCS8,
                encryption_algorithm=serialization.NoEncryption(),
            )
        else:
            connect_kwargs["private_key_file"] = raw_key
            if passphrase:
                connect_kwargs["private_key_file_pwd"] = passphrase

    return snowflake.connector.connect(**connect_kwargs)


def _emit_error(kind: str, message: str, added_columns: list[list[str]], secrets: list[str]) -> None:
    clean_msg = _scrub(message, secrets)
    sys.stderr.write(clean_msg + "\n")
    trailer = json.dumps(
        {
            "kind": kind,
            "message": clean_msg,
            "added_columns": added_columns,
        },
        separators=(",", ":"),
        ensure_ascii=True,
    )
    sys.stderr.write(f"{ERROR_TRAILER_PREFIX}{trailer}\n")
    sys.stderr.flush()


def run_cli(
    argv: list[str] | None = None,
    *,
    connector: Callable[[dict[str, Any]], Any] = open_connection,
) -> int:
    parser = argparse.ArgumentParser(description="Write a Parquet table to Snowflake.")
    parser.add_argument("--request-file", required=True, help="Path to request JSON.")
    parser.add_argument("--auth-file", required=True, help="Path to 0600 credentials JSON.")
    args = parser.parse_args(argv)

    secrets: list[str] = []
    conn = None
    cur = None
    req: dict[str, Any] = {}
    report: dict[str, Any] | None = None
    try:
        req = _load_json_file(args.request_file, "--request-file")
        auth = _load_json_file(args.auth_file, "--auth-file")
        connect_timeout = req.get("timeout_seconds")
        raw_deadline = req.get("deadline_epoch")
        if raw_deadline is not None:
            remaining = float(raw_deadline) - time.time()
            if remaining <= 0:
                raise WriteError("timeout", "the step's time limit ran out")
            connect_timeout = max(1, int(remaining))
        params, secrets = build_connect_params(
            auth,
            database=req.get("database"),
            schema=req.get("schema"),
            timeout_seconds=connect_timeout,
        )
        conn = connector(params)
        cur = conn.cursor()
        report = execute_write(cur, req)
    except WriteError as exc:
        _emit_error(exc.kind, exc.message, exc.added_columns, secrets)
        return 1
    except Exception as exc:
        _emit_error("failed", str(exc), [], secrets)
        return 1
    finally:
        if cur is not None:
            try:
                cur.close()
            except Exception:
                pass
        if conn is not None:
            try:
                conn.close()
            except Exception:
                pass

    # Once execute_write has returned, CREATE/COMMIT has already succeeded: any failure
    # serialising or flushing the report must be non-retryable `unsure`, never `failed`.
    try:
        sys.stdout.write(json.dumps(report, separators=(",", ":"), ensure_ascii=True) + "\n")
        sys.stdout.flush()
        return 0
    except Exception as exc:
        added_names = set(report.get("added_columns") or [])
        added_pairs = [
            [str(c), str(t)]
            for c, t in (req.get("columns") or [])
            if str(c) in added_names
        ]
        _emit_error(
            "unsure",
            f"the write to {report.get('into', 'Snowflake')} completed, "
            f"but reporting the result failed: {exc}",
            added_pairs,
            secrets,
        )
        return 1


if __name__ == "__main__":
    raise SystemExit(run_cli())
