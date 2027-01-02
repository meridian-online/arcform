"""Standard-library tests for operators/database_write/snowflake_write.py.

Runs with no third-party dependencies using a fake Snowflake cursor that records every
executed SQL statement and returns scripted SHOW / COUNT / MERGE answers.
"""
from __future__ import annotations

import io
import json
import os
import sys
import tempfile
import unittest
from contextlib import redirect_stderr, redirect_stdout
from pathlib import Path
from typing import Any

HERE = Path(__file__).resolve().parent
if str(HERE) not in sys.path:
    sys.path.insert(0, str(HERE))

import snowflake_write as sw  # noqa: E402


class FakeCursor:
    """In-memory Snowflake cursor recording SQL statements in execution order."""

    def __init__(
        self,
        *,
        databases: list[str] | None = None,
        schemas: list[str] | None = None,
        tables: list[tuple[str, str]] | None = None,
        views: list[tuple[str, str]] | None = None,
        columns: list[dict[str, Any]] | None = None,
        exported_keys: list[tuple[str, str, str, str, str, str, str, str]] | None = None,
        exported_keys_error: Exception | None = None,
        existing_rows: int = 0,
        merged_rows: int | None = None,
        temp_null_keys: int = 0,
        temp_dup_keys: int = 0,
        fail_on: dict[str, Exception] | None = None,
    ) -> None:
        self.statements: list[str] = []
        self.timeouts: list[tuple[str, float | None]] = []
        self.databases = list(databases if databases is not None else ["ARCFORM_TEST"])
        self.schemas = list(schemas if schemas is not None else ["PUBLIC"])
        self.tables = list(tables or [])
        self.views = list(views or [])
        self.columns = list(columns or [])
        self.exported_keys = list(exported_keys or [])
        self.exported_keys_error = exported_keys_error
        self.existing_rows = existing_rows
        self.merged_rows = merged_rows
        self.temp_null_keys = temp_null_keys
        self.temp_dup_keys = temp_dup_keys
        self.fail_on = dict(fail_on or {})
        self._rows: list[tuple[Any, ...]] = []
        self.description: list[tuple[str, ...]] = []
        self.rowcount: int = -1
        self.closed = False

    def execute(
        self, sql: str, params: Any = None, *, timeout: float | None = None
    ) -> "FakeCursor":
        self.statements.append(sql)
        self.timeouts.append((sql, timeout))
        upper = sql.strip().upper()
        for needle, exc in self.fail_on.items():
            if needle.upper() in upper:
                raise exc

        self._rows = []
        self.description = []
        self.rowcount = -1

        if upper.startswith("SHOW DATABASES"):
            self.description = [("created_on",), ("name",)]
            self._rows = [("2026-01-01", d) for d in self.databases]
        elif upper.startswith("SHOW SCHEMAS"):
            self.description = [("created_on",), ("name",)]
            self._rows = [("2026-01-01", s) for s in self.schemas]
        elif upper.startswith("SHOW TABLES"):
            # Snowflake SHOW TABLES columns include name (idx 1) and schema_name (idx 3)
            self.description = [
                ("created_on",),
                ("name",),
                ("database_name",),
                ("schema_name",),
                ("kind",),
                ("rows",),
            ]
            # Respect schema scope in `IN SCHEMA "DB"."<schema>"` when checking tables.
            scoped_schema = None
            marker = 'IN SCHEMA '
            if marker in upper:
                tail = sql[upper.index(marker) + len(marker) :].strip()
                parts = [p.strip().strip('"') for p in tail.split(".")]
                if parts:
                    scoped_schema = parts[-1]
            self._rows = [
                ("2026-01-01", name, "TEST_DB", schema, "TABLE", self.existing_rows)
                for schema, name in self.tables
                if scoped_schema is None or schema == scoped_schema
            ]
        elif upper.startswith("SHOW VIEWS"):
            self.description = [
                ("created_on",),
                ("name",),
                ("reserved",),
                ("database_name",),
                ("schema_name",),
            ]
            self._rows = [
                ("2026-01-01", name, "", "TEST_DB", schema)
                for schema, name in self.views
            ]
        elif upper.startswith("SHOW COLUMNS"):
            self.description = [
                ("table_name",),
                ("schema_name",),
                ("column_name",),
                ("data_type",),
                ("null?",),
                ("default",),
                ("kind",),
                ("expression",),
                ("comment",),
                ("database_name",),
                ("autoincrement",),
            ]
            self._rows = [
                (
                    "T",
                    "PUBLIC",
                    col["name"],
                    col["data_type"],
                    "NOT_NULL" if not col.get("nullable", True) else "NULL",
                    col.get("default", ""),
                    "COLUMN",
                    "",
                    "",
                    "TEST_DB",
                    col.get("autoincrement", ""),
                )
                for col in self.columns
            ]
        elif upper.startswith("SHOW EXPORTED KEYS"):
            if self.exported_keys_error is not None:
                raise self.exported_keys_error
            self.description = [
                ("created_on",),
                ("pk_database_name",),
                ("pk_schema_name",),
                ("pk_table_name",),
                ("pk_column_name",),
                ("fk_database_name",),
                ("fk_schema_name",),
                ("fk_table_name",),
                ("fk_column_name",),
                ("key_sequence",),
                ("update_rule",),
                ("delete_rule",),
                ("fk_name",),
            ]
            self._rows = [
                (
                    "2026-01-01",
                    "TEST_DB",
                    pk_s,
                    pk_t,
                    pk_c,
                    "TEST_DB",
                    fk_s,
                    fk_t,
                    fk_c,
                    1,
                    "NO ACTION",
                    "NO ACTION",
                    fk_name,
                )
                for (fk_name, fk_s, fk_t, fk_c, pk_s, pk_t, pk_c, _) in self.exported_keys
            ]
        elif upper.startswith("DELETE FROM"):
            self.rowcount = self.existing_rows
            self.description = [("number of rows deleted",)]
            self._rows = [(self.existing_rows,)]
        elif upper.startswith("INSERT INTO"):
            self.rowcount = 2
            self.description = [("number of rows inserted",)]
            self._rows = [(2,)]
        elif upper.startswith("MERGE INTO"):
            inserted = 1 if self.merged_rows is None else self.merged_rows
            self.rowcount = inserted
            self.description = [("number of rows inserted",)]
            self._rows = [(inserted,)]
        elif upper.startswith("SELECT COUNT(*)") and "IS NULL" in upper:
            self.description = [("N",)]
            self._rows = [(self.temp_null_keys,)]
        elif upper.startswith("SELECT COUNT(*)") and "GROUP BY" in upper:
            self.description = [("N",)]
            self._rows = [(self.temp_dup_keys,)]
        elif upper.startswith("SELECT COUNT(*)"):
            self.description = [("N",)]
            self._rows = [(self.existing_rows,)]
        return self

    def fetchall(self) -> list[tuple[Any, ...]]:
        return list(self._rows)

    def fetchone(self) -> tuple[Any, ...] | None:
        return self._rows[0] if self._rows else None

    def close(self) -> None:
        self.closed = True


class FakeConnection:
    def __init__(self, cursor: FakeCursor) -> None:
        self._cursor = cursor
        self.closed = False

    def cursor(self) -> FakeCursor:
        return self._cursor

    def close(self) -> None:
        self.closed = True


def _base_request(**overrides: Any) -> dict[str, Any]:
    req: dict[str, Any] = {
        "connection_name": "wh",
        "step_name": "send",
        "database": "ARCFORM_TEST",
        "schema": "PUBLIC",
        "table": "region_summary",
        "mode": "replace",
        "key": [],
        "existing": True,
        "made": None,
        "columns": [
            ["region", "VARCHAR"],
            ["amount", "DECIMAL(18,4)"],
        ],
        "offered_rows": 2,
        "parquet_path": "/tmp/rows.parquet",
        "timeout_seconds": None,
    }
    req.update(overrides)
    return req


def _existing_columns() -> list[dict[str, Any]]:
    return [
        {
            "name": "REGION",
            "data_type": json.dumps({"type": "TEXT", "length": 16777216, "fixed": False}),
            "nullable": False,
        },
        {
            "name": "AMOUNT",
            "data_type": json.dumps({"type": "FIXED", "precision": 18, "scale": 4}),
            "nullable": True,
        },
    ]


class SnowflakeWriteTests(unittest.TestCase):
    def test_replace_deletes_and_inserts_in_one_transaction(self) -> None:
        cur = FakeCursor(
            tables=[("PUBLIC", "region_summary")],
            columns=_existing_columns(),
            existing_rows=5,
        )
        report = sw.execute_write(cur, _base_request(mode="replace", existing=True))

        self.assertEqual(report["created"], False)
        self.assertEqual(report["deleted"], 5)
        self.assertEqual(report["inserted"], 2)
        self.assertEqual(report["already_present"], 0)
        self.assertEqual(report["added_columns"], [])
        self.assertEqual(report["into"], "PUBLIC.region_summary")

        stmts = [s.strip().upper() for s in cur.statements]
        begin_i = stmts.index("BEGIN")
        commit_i = stmts.index("COMMIT")
        self.assertLess(begin_i, commit_i)

        # Staging (temp stage, PUT, temp table, COPY INTO) must happen BEFORE BEGIN
        # because Snowflake DDL auto-commits any active transaction.
        stage_i = next(i for i, s in enumerate(stmts) if s.startswith("CREATE TEMPORARY STAGE"))
        put_i = next(i for i, s in enumerate(stmts) if s.startswith("PUT "))
        temp_i = next(i for i, s in enumerate(stmts) if s.startswith("CREATE TEMPORARY TABLE"))
        copy_i = next(i for i, s in enumerate(stmts) if s.startswith("COPY INTO"))
        for idx in (stage_i, put_i, temp_i, copy_i):
            self.assertLess(idx, begin_i, f"statement {stmts[idx]} must precede BEGIN")

        # DELETE and INSERT must sit inside BEGIN ... COMMIT.
        del_i = next(i for i, s in enumerate(stmts) if s.startswith("DELETE FROM"))
        ins_i = next(i for i, s in enumerate(stmts) if s.startswith("INSERT INTO"))
        self.assertGreater(del_i, begin_i)
        self.assertGreater(ins_i, del_i)
        self.assertLess(ins_i, commit_i)
        self.assertNotIn("ROLLBACK", stmts)

        # Destination column spellings ("REGION", "AMOUNT") are used on INSERT.
        ins_sql = cur.statements[ins_i]
        self.assertIn('"REGION", "AMOUNT"', ins_sql)

    def test_an_error_rolls_back(self) -> None:
        cur = FakeCursor(
            tables=[("PUBLIC", "region_summary")],
            columns=_existing_columns(),
            existing_rows=3,
            fail_on={"INSERT INTO": RuntimeError("NULL result in a non-nullable column")},
        )
        with self.assertRaises(sw.WriteError) as ctx:
            sw.execute_write(cur, _base_request(mode="replace", existing=True))

        self.assertEqual(ctx.exception.kind, "failed")
        self.assertIn("failed and was undone", ctx.exception.message)
        self.assertIn("NULL result in a non-nullable column", ctx.exception.message)

        stmts = [s.strip().upper() for s in cur.statements]
        begin_i = stmts.index("BEGIN")
        del_i = next(i for i, s in enumerate(stmts) if s.startswith("DELETE FROM"))
        ins_i = next(i for i, s in enumerate(stmts) if s.startswith("INSERT INTO"))
        rb_i = stmts.index("ROLLBACK")
        self.assertLess(begin_i, del_i)
        self.assertLess(del_i, ins_i)
        self.assertLess(ins_i, rb_i)
        self.assertNotIn("COMMIT", stmts)

    def test_add_new_merges_only_new_keys(self) -> None:
        cur = FakeCursor(
            tables=[("PUBLIC", "region_summary")],
            columns=_existing_columns(),
            existing_rows=3,
            merged_rows=1,
        )
        report = sw.execute_write(
            cur,
            _base_request(
                mode="add_new",
                key=["region"],
                existing=True,
                offered_rows=2,
            ),
        )
        self.assertEqual(report["created"], False)
        self.assertEqual(report["deleted"], 0)
        self.assertEqual(report["inserted"], 1)
        self.assertEqual(report["already_present"], 1)

        stmts = [s.strip().upper() for s in cur.statements]
        begin_i = stmts.index("BEGIN")
        commit_i = stmts.index("COMMIT")
        merge_i = next(i for i, s in enumerate(stmts) if s.startswith("MERGE INTO"))
        self.assertGreater(merge_i, begin_i)
        self.assertLess(merge_i, commit_i)

        merge_sql = cur.statements[merge_i]
        self.assertIn("WHEN NOT MATCHED THEN INSERT", merge_sql.upper())
        self.assertNotIn("WHEN MATCHED", merge_sql.upper())
        self.assertIn('T."REGION" = S."region"', merge_sql)

    def test_the_report_is_the_last_line_as_json(self) -> None:
        cur = FakeCursor(
            tables=[("PUBLIC", "region_summary")],
            columns=_existing_columns(),
            existing_rows=4,
        )
        conn = FakeConnection(cur)
        captured_connect_kwargs: dict[str, Any] = {}

        def fake_connect(params: dict[str, Any]) -> FakeConnection:
            captured_connect_kwargs.update(params)
            # Simulate stray chatter on stdout before the final report line.
            print("connector notice")
            return conn

        with tempfile.TemporaryDirectory() as td:
            req_path = Path(td) / "request.json"
            auth_path = Path(td) / "auth.json"
            req_path.write_text(json.dumps(_base_request()), encoding="utf-8")
            auth_path.write_text(
                json.dumps(
                    {
                        "account": "org-acct",
                        "auth_type": "oauth",
                        "token": "super-secret-oauth-token",
                        "warehouse": "TEST_WH",
                        "role": "TEST_ROLE",
                    }
                ),
                encoding="utf-8",
            )
            os.chmod(auth_path, 0o600)

            out_buf = io.StringIO()
            err_buf = io.StringIO()
            with redirect_stdout(out_buf), redirect_stderr(err_buf):
                code = sw.run_cli(
                    ["--request-file", str(req_path), "--auth-file", str(auth_path)],
                    connector=fake_connect,
                )

        self.assertEqual(code, 0, err_buf.getvalue())
        self.assertTrue(conn.closed)
        self.assertTrue(cur.closed)
        self.assertIs(captured_connect_kwargs["client_store_temporary_credential"], False)

        lines = [ln for ln in out_buf.getvalue().splitlines() if ln.strip()]
        self.assertGreaterEqual(len(lines), 1)
        last = json.loads(lines[-1])
        self.assertEqual(last["created"], False)
        self.assertEqual(last["deleted"], 4)
        self.assertEqual(last["inserted"], 2)
        self.assertEqual(last["already_present"], 0)
        self.assertEqual(last["into"], "PUBLIC.region_summary")
        self.assertNotIn("super-secret-oauth-token", out_buf.getvalue())
        self.assertNotIn("super-secret-oauth-token", err_buf.getvalue())

    def test_create_new_table_from_temp(self) -> None:
        cur = FakeCursor(tables=[], views=[])
        report = sw.execute_write(
            cur,
            _base_request(mode="replace", existing=False, offered_rows=2),
        )
        self.assertEqual(report["created"], True)
        self.assertEqual(report["deleted"], 0)
        self.assertEqual(report["inserted"], 2)
        self.assertEqual(report["into"], "PUBLIC.region_summary")

        create_stmts = [s for s in cur.statements if s.strip().upper().startswith("CREATE TABLE ")]
        self.assertEqual(len(create_stmts), 1)
        self.assertIn('"ARCFORM_TEST"."PUBLIC"."region_summary"', create_stmts[0])
        self.assertIn("AS SELECT", create_stmts[0].upper())

    def test_refuses_existing_table_not_made_here(self) -> None:
        cur = FakeCursor(
            tables=[("PUBLIC", "region_summary")],
            columns=_existing_columns(),
        )
        with self.assertRaises(sw.WriteError) as ctx:
            sw.execute_write(cur, _base_request(existing=False, made=None))
        self.assertEqual(ctx.exception.kind, "failed")
        self.assertIn("and this Protocol did not make it", ctx.exception.message)
        self.assertIn("add existing: true to step 'send'", ctx.exception.message)
        self.assertFalse(any("DELETE" in s.upper() or "INSERT" in s.upper() for s in cur.statements))

    def test_refuses_view_destination(self) -> None:
        cur = FakeCursor(views=[("PUBLIC", "region_summary")])
        with self.assertRaises(sw.WriteError) as ctx:
            sw.execute_write(cur, _base_request(existing=True))
        self.assertIn("is a view in wh", ctx.exception.message)

    def test_refuses_replace_when_referenced_by_foreign_key(self) -> None:
        cur = FakeCursor(
            tables=[("PUBLIC", "region_summary")],
            columns=_existing_columns(),
            exported_keys=[
                ("FK_CHILD", "PUBLIC", "child_tbl", "region_id", "PUBLIC", "region_summary", "region", ""),
            ],
        )
        with self.assertRaises(sw.WriteError) as ctx:
            sw.execute_write(cur, _base_request(mode="replace", existing=True))
        self.assertIn("PUBLIC.region_summary cannot be replaced: PUBLIC.child_tbl point to its rows", ctx.exception.message)

    def test_allows_self_referencing_foreign_key_on_replace(self) -> None:
        cur = FakeCursor(
            tables=[("PUBLIC", "region_summary")],
            columns=_existing_columns(),
            exported_keys=[
                ("FK_SELF", "PUBLIC", "region_summary", "region", "PUBLIC", "region_summary", "region", ""),
            ],
            existing_rows=1,
        )
        report = sw.execute_write(cur, _base_request(mode="replace", existing=True))
        self.assertEqual(report["deleted"], 1)

    def test_refuses_replace_when_exported_keys_unreadable(self) -> None:
        cur = FakeCursor(
            tables=[("PUBLIC", "region_summary")],
            columns=_existing_columns(),
            exported_keys_error=RuntimeError("Insufficient privileges to operate on table"),
        )
        with self.assertRaises(sw.WriteError) as ctx:
            sw.execute_write(cur, _base_request(mode="replace", existing=True))
        self.assertIn("could not read the table's foreign-key constraints", ctx.exception.message)

    def test_allows_adding_columns_to_made_table_and_reports_left_on_later_failure(self) -> None:
        cur = FakeCursor(
            tables=[("PUBLIC", "region_summary")],
            columns=_existing_columns(),
            existing_rows=1,
        )
        req = _base_request(
            existing=False,
            made={
                "table": "PUBLIC.region_summary",
                "columns": [["region", "VARCHAR"], ["amount", "DECIMAL(18,4)"]],
            },
            columns=[
                ["region", "VARCHAR"],
                ["amount", "DECIMAL(18,4)"],
                ["extra", "BIGINT"],
            ],
        )
        report = sw.execute_write(cur, req)
        self.assertEqual(report["added_columns"], ["extra"])
        stmts = [s.strip().upper() for s in cur.statements]
        alter_i = next(i for i, s in enumerate(stmts) if s.startswith("ALTER TABLE "))
        begin_i = stmts.index("BEGIN")
        self.assertLess(alter_i, begin_i)

        # If INSERT fails after ALTER TABLE ADD COLUMN committed, report kind="left" with added_columns.
        cur_fail = FakeCursor(
            tables=[("PUBLIC", "region_summary")],
            columns=_existing_columns(),
            existing_rows=1,
            fail_on={"INSERT INTO": RuntimeError("insert boom")},
        )
        with self.assertRaises(sw.WriteError) as ctx:
            sw.execute_write(cur_fail, req)
        self.assertEqual(ctx.exception.kind, "left")
        self.assertEqual(ctx.exception.added_columns, [["extra", "BIGINT"]])
        self.assertIn("ROLLBACK", [s.strip().upper() for s in cur_fail.statements])

    def test_refuses_schema_mismatch_and_allows_server_filled_columns(self) -> None:
        cols = _existing_columns() + [
            {
                "name": "ID",
                "data_type": json.dumps({"type": "FIXED", "precision": 38, "scale": 0}),
                "nullable": False,
                "autoincrement": "IDENTITY START 1 INCREMENT 1 ORDER",
            },
            {
                "name": "SOURCE",
                "data_type": json.dumps({"type": "TEXT", "length": 20, "fixed": False}),
                "nullable": False,
                "default": "'app'",
            },
        ]
        # Omitting ID (autoincrement) and SOURCE (default) is allowed.
        cur_ok = FakeCursor(tables=[("PUBLIC", "region_summary")], columns=cols, existing_rows=1)
        report = sw.execute_write(cur_ok, _base_request(existing=True))
        self.assertEqual(report["inserted"], 2)

        # Omitting NOT NULL REGION (no default) is refused.
        cur_missing = FakeCursor(tables=[("PUBLIC", "region_summary")], columns=cols)
        with self.assertRaises(sw.WriteError) as ctx:
            sw.execute_write(
                cur_missing,
                _base_request(existing=True, columns=[["amount", "DECIMAL(18,4)"]]),
            )
        self.assertIn("PUBLIC.region_summary needs REGION, which send lacks", ctx.exception.message)

    def test_commit_failure_reports_unsure(self) -> None:
        cur = FakeCursor(
            tables=[("PUBLIC", "region_summary")],
            columns=_existing_columns(),
            existing_rows=2,
            fail_on={"COMMIT": RuntimeError("network dropped during commit")},
        )
        with self.assertRaises(sw.WriteError) as ctx:
            sw.execute_write(cur, _base_request(mode="replace", existing=True))
        self.assertEqual(ctx.exception.kind, "unsure")
        self.assertIn("did not confirm", ctx.exception.message)

    def test_add_new_refuses_duplicate_keys_in_temp_table(self) -> None:
        cur = FakeCursor(
            tables=[("PUBLIC", "region_summary")],
            columns=_existing_columns(),
            existing_rows=1,
            temp_dup_keys=1,
        )
        with self.assertRaises(sw.WriteError) as ctx:
            sw.execute_write(
                cur,
                _base_request(mode="add_new", key=["region"], existing=True, offered_rows=2),
            )
        self.assertEqual(ctx.exception.kind, "failed")
        self.assertIn("appear more than once", ctx.exception.message)
        self.assertFalse(any("MERGE INTO" in s.upper() for s in cur.statements))

    def test_empty_replace_skips_put_and_copy(self) -> None:
        cur = FakeCursor(
            tables=[("PUBLIC", "region_summary")],
            columns=_existing_columns(),
            existing_rows=3,
        )
        report = sw.execute_write(
            cur,
            _base_request(mode="replace", existing=True, offered_rows=0),
        )
        self.assertEqual(report["deleted"], 3)
        self.assertEqual(report["inserted"], 0)
        stmts = [s.strip().upper() for s in cur.statements]
        self.assertFalse(any(s.startswith("PUT ") for s in stmts))
        self.assertFalse(any(s.startswith("COPY INTO") for s in stmts))
        self.assertIn("BEGIN", stmts)
        self.assertIn("COMMIT", stmts)

    def test_connect_params_disables_temp_credential_store_and_scrubs_secrets(self) -> None:
        oauth_params, oauth_secrets = sw.build_connect_params(
            {
                "account": "org-acct",
                "auth_type": "oauth",
                "token": "tok-secret-123",
                "warehouse": "WH",
                "role": "ROLE_A",
            },
            database="DB",
            schema="PUBLIC",
            timeout_seconds=30,
        )
        self.assertIs(oauth_params["client_store_temporary_credential"], False)
        self.assertEqual(oauth_params["authenticator"], "oauth")
        self.assertEqual(oauth_params["token"], "tok-secret-123")
        self.assertIn("tok-secret-123", oauth_secrets)
        self.assertEqual(oauth_params["session_parameters"]["TIMEZONE"], "UTC")
        self.assertEqual(oauth_params["session_parameters"]["STATEMENT_TIMEOUT_IN_SECONDS"], 30)

        pw_params, pw_secrets = sw.build_connect_params(
            {
                "account": "org-acct",
                "auth_type": "password",
                "user": "alice",
                "password": "pw-secret-456",
            },
            database="DB",
            schema="PUBLIC",
            timeout_seconds=None,
        )
        self.assertIs(pw_params["client_store_temporary_credential"], False)
        self.assertEqual(pw_params["user"], "alice")
        self.assertEqual(pw_params["password"], "pw-secret-456")
        self.assertIn("pw-secret-456", pw_secrets)

        # Secrets in exceptions are scrubbed before reaching stderr.
        cur = FakeCursor(
            tables=[("PUBLIC", "region_summary")],
            columns=_existing_columns(),
            fail_on={"INSERT INTO": RuntimeError("failed with tok-secret-123 in trace")},
        )
        with tempfile.TemporaryDirectory() as td:
            req_path = Path(td) / "req.json"
            auth_path = Path(td) / "auth.json"
            req_path.write_text(json.dumps(_base_request()), encoding="utf-8")
            auth_path.write_text(
                json.dumps({"account": "org-acct", "auth_type": "oauth", "token": "tok-secret-123"}),
                encoding="utf-8",
            )
            out_buf = io.StringIO()
            err_buf = io.StringIO()
            with redirect_stdout(out_buf), redirect_stderr(err_buf):
                code = sw.run_cli(
                    ["--request-file", str(req_path), "--auth-file", str(auth_path)],
                    connector=lambda _p: FakeConnection(cur),
                )
        self.assertEqual(code, 1)
        self.assertNotIn("tok-secret-123", err_buf.getvalue())
        self.assertNotIn("tok-secret-123", out_buf.getvalue())

    def test_duckdb_type_mapping_and_quoting(self) -> None:
        self.assertEqual(sw.sf_ident('a"b'), '"a""b"')
        self.assertEqual(sw.sf_literal("it's \\ ok"), "'it''s \\\\ ok'")
        self.assertEqual(sw.duckdb_type_to_snowflake("DECIMAL(18,4)"), "NUMBER(18,4)")
        self.assertEqual(sw.duckdb_type_to_snowflake("TIMESTAMP WITH TIME ZONE"), "TIMESTAMP_TZ")
        self.assertEqual(sw.duckdb_type_to_snowflake("TIMESTAMPTZ"), "TIMESTAMP_TZ")
        self.assertEqual(sw.duckdb_type_to_snowflake("TIMESTAMP"), "TIMESTAMP_NTZ")
        self.assertEqual(sw.duckdb_type_to_snowflake("BIGINT"), "NUMBER(38,0)")
        self.assertEqual(sw.duckdb_type_to_snowflake("DOUBLE"), "FLOAT")
        self.assertEqual(sw.duckdb_type_to_snowflake("BOOLEAN"), "BOOLEAN")
        self.assertEqual(sw.duckdb_type_to_snowflake("BLOB"), "BINARY")
        self.assertEqual(sw.duckdb_type_to_snowflake("VARCHAR"), "VARCHAR")
        self.assertEqual(sw.duckdb_type_to_snowflake("INTEGER[]"), "ARRAY")
        self.assertEqual(sw.duckdb_type_to_snowflake("STRUCT(a INT)"), "VARIANT")

    def test_quoted_table_name_and_structured_made_matching(self) -> None:
        cur = FakeCursor(
            tables=[("PUBLIC", "Order Items")],
            columns=_existing_columns(),
            existing_rows=2,
        )
        req = _base_request(
            table="Order Items",
            existing=False,
            made={
                "schema": "PUBLIC",
                "table": "Order Items",
                "columns": [["region", "VARCHAR"], ["amount", "DECIMAL(18,4)"]],
            },
        )
        report = sw.execute_write(cur, req)
        self.assertEqual(report["schema"], "PUBLIC")
        self.assertEqual(report["table"], "Order Items")
        self.assertEqual(report["made_here"], True)
        self.assertTrue(any('"Order Items"' in s for s in cur.statements))

    def test_mixed_case_existing_schema_finds_existing_table(self) -> None:
        cur = FakeCursor(
            schemas=["MySchema"],
            tables=[("MySchema", "orders")],
            columns=_existing_columns(),
            existing_rows=3,
        )
        # Without existing: true, an existing table in a mixed-case schema must be refused
        # rather than missed and routed into CREATE TABLE.
        with self.assertRaises(sw.WriteError) as ctx:
            sw.execute_write(
                cur,
                _base_request(schema="myschema", table="orders", existing=False, made=None),
            )
        self.assertIn("MySchema.orders already exists", ctx.exception.message)
        self.assertFalse(any("CREATE TABLE " in s.upper() for s in cur.statements))

        # With existing: true, it replaces the existing table in MySchema.
        cur2 = FakeCursor(
            schemas=["MySchema"],
            tables=[("MySchema", "orders")],
            columns=_existing_columns(),
            existing_rows=3,
        )
        report = sw.execute_write(
            cur2,
            _base_request(schema="myschema", table="orders", existing=True),
        )
        self.assertEqual(report["created"], False)
        self.assertEqual(report["schema"], "MySchema")
        self.assertEqual(report["table"], "orders")
        self.assertEqual(report["deleted"], 3)

    def test_rejection_classification_fails_closed_on_transport_errors(self) -> None:
        class ProgrammingError(Exception):
            def __init__(self, msg: str, *, errno: int, sqlstate: str) -> None:
                super().__init__(msg)
                self.errno = errno
                self.sqlstate = sqlstate

        # Confirmed Snowflake SQL compilation/object error -> kind="failed".
        confirmed_exc = ProgrammingError(
            "SQL compilation error: Object 'T' already exists",
            errno=2002,
            sqlstate="42S01",
        )
        self.assertTrue(sw._is_confirmed_snowflake_rejection(confirmed_exc))
        cur_confirmed = FakeCursor(
            tables=[],
            views=[],
            fail_on={"CREATE TABLE ": confirmed_exc},
        )
        with self.assertRaises(sw.WriteError) as ctx:
            sw.execute_write(cur_confirmed, _base_request(existing=False))
        self.assertEqual(ctx.exception.kind, "failed")

        # Snowflake query-cancelled ProgrammingError (errno 604 / SQLSTATE 57014) -> unconfirmed.
        cancel_exc = ProgrammingError("SQL execution canceled", errno=604, sqlstate="57014")
        self.assertFalse(sw._is_confirmed_snowflake_rejection(cancel_exc))

        # Transient HTTP/transport/SSL errors without timeout words -> unconfirmed -> kind="unsure".
        for raw_err in (
            RuntimeError("502 Bad Gateway"),
            RuntimeError("503 Service Unavailable"),
            RuntimeError("RemoteDisconnected: Remote end closed connection without response"),
            RuntimeError("SSLEOFError: EOF occurred in violation of protocol"),
            RuntimeError("MaxRetryError: HTTPSConnectionPool"),
            RuntimeError("Connection closed"),
        ):
            self.assertFalse(
                sw._is_confirmed_snowflake_rejection(raw_err),
                f"must fail closed for {raw_err}",
            )
            cur_unconfirmed = FakeCursor(
                tables=[],
                views=[],
                fail_on={"CREATE TABLE ": raw_err},
            )
            with self.assertRaises(sw.WriteError) as ctx:
                sw.execute_write(cur_unconfirmed, _base_request(existing=False))
            self.assertEqual(ctx.exception.kind, "unsure", f"expected unsure for {raw_err}")

    def test_progress_milestones_emitted_before_mutating_ddl_and_commit(self) -> None:
        cur = FakeCursor(
            tables=[("PUBLIC", "region_summary")],
            columns=_existing_columns(),
            existing_rows=2,
        )
        req = _base_request(
            existing=False,
            made={
                "schema": "PUBLIC",
                "table": "region_summary",
                "columns": [["region", "VARCHAR"], ["amount", "DECIMAL(18,4)"]],
            },
            columns=[
                ["region", "VARCHAR"],
                ["amount", "DECIMAL(18,4)"],
                ["extra", "BIGINT"],
            ],
        )
        out_buf = io.StringIO()
        with redirect_stdout(out_buf):
            report = sw.execute_write(cur, req)
        self.assertEqual(report["added_columns"], ["extra"])
        events = [json.loads(line) for line in out_buf.getvalue().splitlines() if line.strip()]
        self.assertEqual(
            [e["progress"] for e in events],
            ["alter_starting", "alter_committed", "committing"],
        )
        self.assertEqual(events[1]["column"], "extra")
        self.assertEqual(events[1]["duck_type"], "BIGINT")

    def test_statement_timeout_refreshes_from_remaining_budget_before_dml(self) -> None:
        # Simulate 10 seconds elapsed during setup (SHOW + staging) out of a 60s budget.
        now = [100.0]

        class AdvancingCursor(FakeCursor):
            def execute(
                self, sql: str, params: Any = None, **kwargs: Any
            ) -> "AdvancingCursor":
                if sql.strip().upper().startswith("COPY INTO"):
                    now[0] += 10.0
                return super().execute(sql, params, **kwargs)

        cur = AdvancingCursor(
            tables=[("PUBLIC", "region_summary")],
            columns=_existing_columns(),
            existing_rows=2,
        )
        sw.execute_write(
            cur,
            _base_request(mode="replace", existing=True, timeout_seconds=60),
            clock=lambda: now[0],
        )
        timeout_stmts = [
            s for s in cur.statements if "STATEMENT_TIMEOUT_IN_SECONDS" in s.upper()
        ]
        # Refreshed before staging (58s), before COPY INTO (58s), and before BEGIN (48s).
        self.assertEqual(len(timeout_stmts), 3, cur.statements)
        self.assertIn("= 58", timeout_stmts[0])
        self.assertIn("= 48", timeout_stmts[-1])
        alter_i = cur.statements.index(timeout_stmts[-1])
        begin_i = [s.strip().upper() for s in cur.statements].index("BEGIN")
        self.assertLess(alter_i, begin_i)

    def test_expired_deadline_emits_timeout_before_ddl_and_left_after_alter(self) -> None:
        # Expired before any mutating DDL -> kind="timeout".
        now = [100.0]

        class SlowSetupCursor(FakeCursor):
            def execute(
                self, sql: str, params: Any = None, **kwargs: Any
            ) -> "SlowSetupCursor":
                if sql.strip().upper().startswith("COPY INTO"):
                    now[0] += 70.0
                return super().execute(sql, params, **kwargs)

        cur = SlowSetupCursor(
            tables=[("PUBLIC", "region_summary")],
            columns=_existing_columns(),
            existing_rows=2,
        )
        with self.assertRaises(sw.WriteError) as ctx:
            sw.execute_write(
                cur,
                _base_request(mode="replace", existing=True, timeout_seconds=60),
                clock=lambda: now[0],
            )
        self.assertEqual(ctx.exception.kind, "timeout")
        self.assertEqual(ctx.exception.added_columns, [])

        # Expired after one ALTER TABLE ADD COLUMN committed -> kind="left" naming the column.
        now2 = [100.0]

        class SlowAlterCursor(FakeCursor):
            def execute(
                self, sql: str, params: Any = None, **kwargs: Any
            ) -> "SlowAlterCursor":
                res = super().execute(sql, params, **kwargs)
                if sql.strip().upper().startswith("ALTER TABLE "):
                    now2[0] += 70.0
                return res

        cur2 = SlowAlterCursor(
            tables=[("PUBLIC", "region_summary")],
            columns=_existing_columns(),
            existing_rows=2,
        )
        req2 = _base_request(
            existing=False,
            timeout_seconds=60,
            made={
                "schema": "PUBLIC",
                "table": "region_summary",
                "columns": [["region", "VARCHAR"], ["amount", "DECIMAL(18,4)"]],
            },
            columns=[
                ["region", "VARCHAR"],
                ["amount", "DECIMAL(18,4)"],
                ["extra", "BIGINT"],
            ],
        )
        with self.assertRaises(sw.WriteError) as ctx2:
            sw.execute_write(cur2, req2, clock=lambda: now2[0])
        self.assertEqual(ctx2.exception.kind, "left")
        self.assertEqual(ctx2.exception.added_columns, [["extra", "BIGINT"]])
        self.assertIn("extra", ctx2.exception.message)

    def test_absolute_deadline_epoch_deducts_startup_and_distinguishes_warehouse_timeout(
        self,
    ) -> None:
        class StatementTimeoutError(Exception):
            errno = 604
            sqlstate = "57014"

        # 1. `deadline_epoch` deducts 20s spent in uv/login before staging, AND time spent in
        #    DELETE (15s) reduces INSERT's per-execute timeout from 38s to 23s without emitting
        #    ALTER SESSION inside the open transaction.
        now = [1020.0]

        class SlowDeleteCursor(FakeCursor):
            def execute(
                self, sql: str, params: Any = None, **kwargs: Any
            ) -> "SlowDeleteCursor":
                res = super().execute(sql, params, **kwargs)
                if sql.strip().upper().startswith("DELETE FROM"):
                    now[0] += 15.0
                return res

        cur = SlowDeleteCursor(
            tables=[("PUBLIC", "region_summary")],
            columns=_existing_columns(),
            existing_rows=2,
        )
        sw.execute_write(
            cur,
            _base_request(mode="replace", existing=True, deadline_epoch=1060.0),
            clock=lambda: now[0],
        )
        timeout_stmts = [
            s for s in cur.statements if "STATEMENT_TIMEOUT_IN_SECONDS" in s.upper()
        ]
        self.assertGreaterEqual(len(timeout_stmts), 3)
        self.assertIn("= 38", timeout_stmts[0])
        upper_stmts = [s.strip().upper() for s in cur.statements]
        begin_i = upper_stmts.index("BEGIN")
        commit_i = upper_stmts.index("COMMIT")
        in_tx = upper_stmts[begin_i + 1 : commit_i]
        self.assertFalse(
            any("ALTER SESSION" in s for s in in_tx),
            f"must not run ALTER SESSION inside open transaction: {in_tx}",
        )
        delete_to = [t for s, t in cur.timeouts if s.strip().upper().startswith("DELETE FROM")]
        insert_to = [t for s, t in cur.timeouts if s.strip().upper().startswith("INSERT INTO")]
        self.assertEqual(delete_to, [38])
        self.assertEqual(insert_to, [23])

        # 2. Warehouse/account timeout far before step deadline (e.g. 60s warehouse limit on a
        #    3600s step) rolls back and reports kind="failed" preserving Snowflake's message.
        cur_wh = FakeCursor(
            tables=[("PUBLIC", "region_summary")],
            columns=_existing_columns(),
            existing_rows=2,
            fail_on={
                "INSERT INTO": StatementTimeoutError(
                    "000604 (57014): Statement reached its statement or warehouse timeout of 60 second(s) and was canceled."
                )
            },
        )
        with self.assertRaises(sw.WriteError) as ctx_wh:
            sw.execute_write(
                cur_wh,
                _base_request(mode="replace", existing=True, deadline_epoch=4600.0),
                clock=lambda: 1060.0,
            )
        self.assertEqual(ctx_wh.exception.kind, "failed")
        self.assertIn("timeout of 60 second(s)", ctx_wh.exception.message)
        self.assertIn("ROLLBACK", [s.strip().upper() for s in cur_wh.statements])

        # 3. Statement timeout near step deadline rolls back and emits kind="timeout" so
        #    retry.on: [timeout] fires.
        now_to = [1020.0]

        class StepTimeoutCursor(FakeCursor):
            def execute(
                self, sql: str, params: Any = None, **kwargs: Any
            ) -> "StepTimeoutCursor":
                if sql.strip().upper().startswith("INSERT INTO"):
                    now_to[0] = 1058.0
                return super().execute(sql, params, **kwargs)

        cur_to = StepTimeoutCursor(
            tables=[("PUBLIC", "region_summary")],
            columns=_existing_columns(),
            existing_rows=2,
            fail_on={
                "INSERT INTO": StatementTimeoutError(
                    "000604 (57014): Statement reached its statement or warehouse timeout of 38 second(s) and was canceled."
                )
            },
        )
        with self.assertRaises(sw.WriteError) as ctx_to:
            sw.execute_write(
                cur_to,
                _base_request(mode="replace", existing=True, deadline_epoch=1060.0),
                clock=lambda: now_to[0],
            )
        self.assertEqual(ctx_to.exception.kind, "timeout")
        self.assertIn("ROLLBACK", [s.strip().upper() for s in cur_to.statements])
        self.assertNotIn("COMMIT", [s.strip().upper() for s in cur_to.statements])

        # 4. Deadline expiring during DELETE rolls back before sending INSERT and reports timeout.
        now_exp = [1020.0]

        class ExhaustedAfterDeleteCursor(FakeCursor):
            def execute(
                self, sql: str, params: Any = None, **kwargs: Any
            ) -> "ExhaustedAfterDeleteCursor":
                res = super().execute(sql, params, **kwargs)
                if sql.strip().upper().startswith("DELETE FROM"):
                    now_exp[0] = 1061.0
                return res

        cur_exp = ExhaustedAfterDeleteCursor(
            tables=[("PUBLIC", "region_summary")],
            columns=_existing_columns(),
            existing_rows=2,
        )
        with self.assertRaises(sw.WriteError) as ctx_exp:
            sw.execute_write(
                cur_exp,
                _base_request(mode="replace", existing=True, deadline_epoch=1060.0),
                clock=lambda: now_exp[0],
            )
        self.assertEqual(ctx_exp.exception.kind, "timeout")
        exp_upper = [s.strip().upper() for s in cur_exp.statements]
        self.assertIn("ROLLBACK", exp_upper)
        self.assertFalse(any(s.startswith("INSERT INTO") for s in exp_upper))

    def test_add_new_key_checks_use_remaining_deadline_after_copy(self) -> None:
        now = [1000.0]

        class SlowCopyCursor(FakeCursor):
            def execute(
                self, sql: str, params: Any = None, **kwargs: Any
            ) -> "SlowCopyCursor":
                res = super().execute(sql, params, **kwargs)
                if sql.strip().upper().startswith("COPY INTO"):
                    now[0] += 40.0
                return res

        cur = SlowCopyCursor(
            tables=[("PUBLIC", "region_summary")],
            columns=_existing_columns(),
            existing_rows=2,
            merged_rows=1,
        )
        sw.execute_write(
            cur,
            _base_request(
                mode="add_new",
                existing=True,
                key=["region"],
                deadline_epoch=1060.0,
            ),
            clock=lambda: now[0],
        )
        select_timeouts = [
            t for s, t in cur.timeouts if s.strip().upper().startswith("SELECT COUNT(*)")
        ]
        # 60s budget - 40s COPY INTO - 2s headroom = 18s on both key-check SELECTs.
        self.assertEqual(select_timeouts, [18, 18])

    def test_run_cli_enforces_deadline_epoch_before_connect_and_bounds_connect_timeouts(
        self,
    ) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            req_path = Path(tmp) / "req.json"
            auth_path = Path(tmp) / "auth.json"
            auth_path.write_text(
                json.dumps(
                    {
                        "account": "xy12345.ap-southeast-2",
                        "auth_type": "oauth",
                        "token": "tok-deadline",
                    }
                ),
                encoding="utf-8",
            )

            # 1. Past deadline_epoch refuses with kind="timeout" without calling connector.
            req_path.write_text(
                json.dumps(
                    _base_request(
                        mode="replace",
                        existing=True,
                        timeout_seconds=120,
                        deadline_epoch=1.0,
                    )
                ),
                encoding="utf-8",
            )
            called: list[dict[str, Any]] = []
            out_buf = io.StringIO()
            err_buf = io.StringIO()
            with redirect_stdout(out_buf), redirect_stderr(err_buf):
                rc = sw.run_cli(
                    ["--request-file", str(req_path), "--auth-file", str(auth_path)],
                    connector=lambda p: called.append(p) or FakeConnection(FakeCursor()),
                )
            self.assertEqual(rc, 1)
            self.assertEqual(called, [])
            trailer_lines = [
                line[len(sw.ERROR_TRAILER_PREFIX) :]
                for line in err_buf.getvalue().splitlines()
                if line.startswith(sw.ERROR_TRAILER_PREFIX)
            ]
            self.assertEqual(len(trailer_lines), 1)
            self.assertEqual(json.loads(trailer_lines[0])["kind"], "timeout")

            # 2. Near future deadline_epoch bounds connect timeouts below larger timeout_seconds.
            import time as _time

            near_deadline = _time.time() + 12.0
            req_path.write_text(
                json.dumps(
                    _base_request(
                        mode="replace",
                        existing=True,
                        timeout_seconds=300,
                        deadline_epoch=near_deadline,
                    )
                ),
                encoding="utf-8",
            )
            seen_params: list[dict[str, Any]] = []

            def fake_connector(params: dict[str, Any]) -> FakeConnection:
                seen_params.append(params)
                return FakeConnection(
                    FakeCursor(
                        tables=[("PUBLIC", "region_summary")],
                        columns=_existing_columns(),
                        existing_rows=2,
                    )
                )

            out_buf2 = io.StringIO()
            err_buf2 = io.StringIO()
            with redirect_stdout(out_buf2), redirect_stderr(err_buf2):
                rc2 = sw.run_cli(
                    ["--request-file", str(req_path), "--auth-file", str(auth_path)],
                    connector=fake_connector,
                )
            self.assertEqual(rc2, 0, err_buf2.getvalue())
            self.assertEqual(len(seen_params), 1)
            self.assertLessEqual(seen_params[0]["network_timeout"], 12)
            self.assertLessEqual(seen_params[0]["login_timeout"], 12)
            self.assertLessEqual(
                seen_params[0]["session_parameters"]["STATEMENT_TIMEOUT_IN_SECONDS"],
                12,
            )

    def test_case_distinct_databases_and_ambiguous_database_are_handled_safely(self) -> None:
        # 1. Two distinct databases "Sales" and "SALES": a table made in "Sales" does NOT
        #    grant ownership over an existing table of the same name in "SALES".
        cur = FakeCursor(
            databases=["Sales", "SALES"],
            schemas=["PUBLIC"],
            tables=[("PUBLIC", "orders")],
            columns=_existing_columns(),
            existing_rows=2,
        )
        req = _base_request(
            database="SALES",
            table="orders",
            mode="replace",
            existing=False,
            made={
                "database": "Sales",
                "schema": "PUBLIC",
                "table": "orders",
                "columns": [["region", "VARCHAR"], ["amount", "DECIMAL(18,4)"]],
            },
        )
        with self.assertRaises(sw.WriteError) as ctx:
            sw.execute_write(cur, req)
        self.assertEqual(ctx.exception.kind, "failed")
        self.assertIn("this Protocol did not make it", ctx.exception.message)

        # 2. Ambiguous case-insensitive database ("sales" when both "Sales" and "SALES" exist)
        #    is refused rather than silently picking one.
        cur_amb = FakeCursor(databases=["Sales", "SALES"], schemas=["PUBLIC"])
        with self.assertRaises(sw.WriteError) as ctx_amb:
            sw.execute_write(cur_amb, _base_request(database="sales", table="orders"))
        self.assertEqual(ctx_amb.exception.kind, "failed")
        self.assertIn("ambiguous", ctx_amb.exception.message)

        # 3. Omitting `database` (database=None) must NEVER match a database-scoped ownership
        #    record, so a table in the session's default database is refused without existing=True.
        cur_none = FakeCursor(
            schemas=["PUBLIC"],
            tables=[("PUBLIC", "orders")],
            columns=_existing_columns(),
            existing_rows=3,
        )
        req_none = _base_request(
            database=None,
            table="orders",
            mode="replace",
            existing=False,
            made={
                "database": "DEV_DB",
                "schema": "PUBLIC",
                "table": "orders",
                "columns": [["region", "VARCHAR"], ["amount", "DECIMAL(18,4)"]],
            },
        )
        with self.assertRaises(sw.WriteError) as ctx_none:
            sw.execute_write(cur_none, req_none)
        self.assertEqual(ctx_none.exception.kind, "failed")
        self.assertIn("this Protocol did not make it", ctx_none.exception.message)
        self.assertFalse(any(s.upper().startswith("DELETE ") for s in cur_none.statements))

    def test_schema_lookup_never_falls_back_to_uppercase_sibling_and_refuses_ambiguous(
        self,
    ) -> None:
        # Both "Sales" and "SALES" exist; only "SALES" has "orders". Writing to "Sales"."orders"
        # with existing=True must CREATE in "Sales", never touch "SALES"."orders".
        cur = FakeCursor(
            schemas=["Sales", "SALES"],
            tables=[("SALES", "orders")],
            columns=_existing_columns(),
            existing_rows=5,
        )
        report = sw.execute_write(
            cur,
            _base_request(schema="Sales", table="orders", mode="replace", existing=True),
        )
        self.assertTrue(report["created"])
        self.assertEqual(report["schema"], "Sales")
        self.assertTrue(
            any('CREATE TABLE "ARCFORM_TEST"."Sales"."orders"' in s for s in cur.statements),
            cur.statements,
        )
        self.assertFalse(
            any('DELETE FROM "ARCFORM_TEST"."SALES"."orders"' in s for s in cur.statements),
            cur.statements,
        )

        # Ambiguous schema ("sales" matching both "Sales" and "SALES") is refused.
        cur_amb = FakeCursor(schemas=["Sales", "SALES"])
        with self.assertRaises(sw.WriteError) as ctx_amb:
            sw.execute_write(cur_amb, _base_request(schema="sales", table="orders"))
        self.assertEqual(ctx_amb.exception.kind, "failed")
        self.assertIn("ambiguous", ctx_amb.exception.message)

    def test_exact_view_beats_case_insensitive_table_and_ambiguous_relation_refused(
        self,
    ) -> None:
        # Schema contains view "Orders" and table "ORDERS". Requesting "Orders" must match
        # the exact view and refuse, never replacing "ORDERS".
        cur = FakeCursor(
            schemas=["PUBLIC"],
            tables=[("PUBLIC", "ORDERS")],
            views=[("PUBLIC", "Orders")],
            columns=_existing_columns(),
        )
        with self.assertRaises(sw.WriteError) as ctx:
            sw.execute_write(
                cur,
                _base_request(schema="PUBLIC", table="Orders", mode="replace", existing=True),
            )
        self.assertEqual(ctx.exception.kind, "failed")
        self.assertIn("is a view", ctx.exception.message)
        self.assertFalse(any(s.upper().startswith("DELETE ") for s in cur.statements))

        # Requesting "orders" (matches neither exact) is refused as ambiguous.
        cur_amb = FakeCursor(
            schemas=["PUBLIC"],
            tables=[("PUBLIC", "ORDERS")],
            views=[("PUBLIC", "Orders")],
        )
        with self.assertRaises(sw.WriteError) as ctx_amb:
            sw.execute_write(
                cur_amb,
                _base_request(schema="PUBLIC", table="orders", mode="replace", existing=True),
            )
        self.assertEqual(ctx_amb.exception.kind, "failed")
        self.assertIn("ambiguous", ctx_amb.exception.message)

    def test_exact_column_match_and_ambiguous_case_insensitive_column_refusal(self) -> None:
        # Table has both nullable "id" and "ID". Source column "id" must target exact "id",
        # both in INSERT and in MERGE ON clause.
        dup_case_cols = [
            {
                "name": "id",
                "data_type": json.dumps({"type": "FIXED", "precision": 38, "scale": 0}),
                "null": "Y",
                "default": "",
            },
            {
                "name": "ID",
                "data_type": json.dumps({"type": "FIXED", "precision": 38, "scale": 0}),
                "null": "Y",
                "default": "",
            },
            {
                "name": "amount",
                "data_type": json.dumps({"type": "FIXED", "precision": 18, "scale": 4}),
                "null": "Y",
                "default": "",
            },
        ]
        cur = FakeCursor(
            tables=[("PUBLIC", "items")],
            columns=dup_case_cols,
            existing_rows=1,
            merged_rows=1,
        )
        sw.execute_write(
            cur,
            _base_request(
                table="items",
                mode="add_new",
                key=["id"],
                existing=True,
                columns=[["id", "BIGINT"], ["amount", "DECIMAL(18,4)"]],
            ),
        )
        merge_sql = [s for s in cur.statements if s.upper().startswith("MERGE INTO")][0]
        self.assertIn('T."id" = S."id"', merge_sql)
        self.assertIn('INSERT ("id", "amount")', merge_sql)

        # Source column "Id" matches neither exact and is ambiguous across "id" and "ID".
        cur_amb = FakeCursor(tables=[("PUBLIC", "items")], columns=dup_case_cols)
        with self.assertRaises(sw.WriteError) as ctx_amb:
            sw.execute_write(
                cur_amb,
                _base_request(
                    table="items",
                    mode="replace",
                    existing=True,
                    columns=[["Id", "BIGINT"], ["amount", "DECIMAL(18,4)"]],
                ),
            )
        self.assertEqual(ctx_amb.exception.kind, "failed")
        self.assertIn("more than one column matching Id", ctx_amb.exception.message)

    def test_deadline_expiring_during_final_dml_rolls_back_before_commit(self) -> None:
        now = [1020.0]

        class ExhaustedAfterInsertCursor(FakeCursor):
            def execute(
                self, sql: str, params: Any = None, **kwargs: Any
            ) -> "ExhaustedAfterInsertCursor":
                res = super().execute(sql, params, **kwargs)
                if sql.strip().upper().startswith("INSERT INTO"):
                    now[0] = 1061.0
                return res

        cur = ExhaustedAfterInsertCursor(
            tables=[("PUBLIC", "region_summary")],
            columns=_existing_columns(),
            existing_rows=2,
        )
        out_buf = io.StringIO()
        with redirect_stdout(out_buf), self.assertRaises(sw.WriteError) as ctx:
            sw.execute_write(
                cur,
                _base_request(mode="replace", existing=True, deadline_epoch=1060.0),
                clock=lambda: now[0],
            )
        self.assertEqual(ctx.exception.kind, "timeout")
        upper = [s.strip().upper() for s in cur.statements]
        self.assertIn("ROLLBACK", upper)
        self.assertNotIn("COMMIT", upper)
        self.assertNotIn("committing", out_buf.getvalue())

    def test_run_cli_report_emit_failure_after_commit_is_unsure_and_ascii_safe(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            req_path = Path(tmp) / "req.json"
            auth_path = Path(tmp) / "auth.json"
            auth_path.write_text(
                json.dumps(
                    {
                        "account": "xy12345.ap-southeast-2",
                        "auth_type": "oauth",
                        "token": "tok-ascii",
                    }
                ),
                encoding="utf-8",
            )

            # 1. Non-ASCII destination name serialises as pure ASCII (ensure_ascii=True),
            #    so ASCII-only stdout streams never raise UnicodeEncodeError.
            req_path.write_text(
                json.dumps(
                    _base_request(table="résumé_🦆", mode="replace", existing=False)
                ),
                encoding="utf-8",
            )
            raw_buf = io.BytesIO()
            ascii_out = io.TextIOWrapper(raw_buf, encoding="ascii")
            err_buf = io.StringIO()
            with redirect_stdout(ascii_out), redirect_stderr(err_buf):
                rc = sw.run_cli(
                    ["--request-file", str(req_path), "--auth-file", str(auth_path)],
                    connector=lambda _p: FakeConnection(FakeCursor()),
                )
                ascii_out.flush()
            self.assertEqual(rc, 0, err_buf.getvalue())
            report_line = raw_buf.getvalue().decode("ascii").strip().splitlines()[-1]
            self.assertEqual(json.loads(report_line)["table"], "résumé_🦆")

            # 2. If writing the final report raises after execute_write committed, run_cli
            #    emits kind="unsure" (never retryable kind="failed") with added_columns intact.
            req_path.write_text(
                json.dumps(
                    _base_request(
                        mode="replace",
                        existing=False,
                        made={
                            "database": "ARCFORM_TEST",
                            "schema": "PUBLIC",
                            "table": "region_summary",
                            "columns": [["region", "VARCHAR"], ["amount", "DECIMAL(18,4)"]],
                        },
                        columns=[
                            ["region", "VARCHAR"],
                            ["amount", "DECIMAL(18,4)"],
                            ["extra", "BIGINT"],
                        ],
                    )
                ),
                encoding="utf-8",
            )

            class BrokenReportStdout:
                def write(self, data: str) -> int:
                    if '"made_here"' in data:
                        raise OSError("broken stdout pipe")
                    return len(data)

                def flush(self) -> None:
                    pass

            err_buf2 = io.StringIO()
            with redirect_stdout(BrokenReportStdout()), redirect_stderr(err_buf2):  # type: ignore[arg-type]
                rc2 = sw.run_cli(
                    ["--request-file", str(req_path), "--auth-file", str(auth_path)],
                    connector=lambda _p: FakeConnection(
                        FakeCursor(
                            tables=[("PUBLIC", "region_summary")],
                            columns=_existing_columns(),
                            existing_rows=2,
                        )
                    ),
                )
            self.assertEqual(rc2, 1)
            trailers = [
                line[len(sw.ERROR_TRAILER_PREFIX) :]
                for line in err_buf2.getvalue().splitlines()
                if line.startswith(sw.ERROR_TRAILER_PREFIX)
            ]
            self.assertEqual(len(trailers), 1)
            parsed = json.loads(trailers[0])
            self.assertEqual(parsed["kind"], "unsure")
            self.assertEqual(parsed["added_columns"], [["extra", "BIGINT"]])


if __name__ == "__main__":
    unittest.main()
