# /// script
# requires-python = ">=3.10"
# dependencies = ["dlt==1.32.0"]
# ///
"""Run rest_fetch.py end to end against a local API: `uv run operators/dlt/test_rest_fetch_e2e.py`.

Offline: a `http.server` on 127.0.0.1 serves a three-page `json_link` API shaped like
JSON:API (`data`, `links.next`, `meta.pagination.total`) and records every request.
The script runs as a subprocess, because what a caller reads is a stream, an exit
code and a file. `RUNTIME__REQUEST_MAX_ATTEMPTS=1` keeps the failure tests from
waiting on dlt's retries.
"""
from __future__ import annotations

import json
import os
import subprocess
import sys
import tempfile
import threading
import time
import unittest
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from urllib.parse import unquote, urlsplit

SCRIPT = Path(__file__).resolve().parent / "rest_fetch.py"

RECORDS = [
    {"id": "3", "name": "Société Générale"},
    {"id": "1", "name": "株式会社"},
    {"id": "5", "name": "Zeta", "tags": ["b", "a"]},
    {"id": "2", "name": "Alpha", "nested": {"z": 1, "a": 2}},
    {"id": "4", "name": "Omega"},
]
FIRST_QUERY = "filter[x]=1&page[size]=2&page[cursor]=*"
# The next URLs carry their own cursor and deliberately NOT the first request's filter,
# so a client that re-added the first params would be seen doing it.
NEXT_QUERIES = ["page%5Bcursor%5D=c2&page%5Bsize%5D=2", "page%5Bcursor%5D=c3&page%5Bsize%5D=2"]


class Api:
    """One test's API: pages of records, a reported total, and failures to inject."""

    def __init__(self, pages, total=None, fail_page=None, fail_times=None, with_total=True,
                 loop_to=None, fail_status=500):
        self.pages = pages
        # "self": the last page's next link repeats its own request; "first": the first.
        self.loop_to = loop_to
        self.total = sum(len(p) for p in pages) if total is None else total
        self.fail_page = fail_page
        self.fail_times = fail_times  # None: fail every time
        self.fail_status = fail_status
        self.with_total = with_total
        self.requests: list[tuple[float, str]] = []
        self.headers_seen: list[dict[str, str]] = []
        self.token_requests: list[bytes] = []
        self.redirects = 0
        self.truncate_first = 0  # times to cut the first page's body short
        self.redirect_body = b""
        self.lock = threading.Lock()

    def respond(self, query: str) -> tuple[int, dict | None]:
        with self.lock:
            self.requests.append((time.monotonic(), query))
            if query in NEXT_QUERIES:
                index = NEXT_QUERIES.index(query) + 1
            else:
                index = 0
            if index == self.fail_page:
                if self.fail_times is None or self.fail_times > 0:
                    if self.fail_times is not None:
                        self.fail_times -= 1
                    return self.fail_status, None
        nxt = None
        if index + 1 < len(self.pages):
            nxt = f"{self.base}/items?{NEXT_QUERIES[index]}"
        elif self.loop_to == "self" and index > 0:
            nxt = f"{self.base}/items?{NEXT_QUERIES[index - 1]}"
        elif self.loop_to == "first":
            nxt = f"{self.base}/items?{self.requests[0][1]}"
        body = {"data": self.pages[index], "links": {"next": nxt}}
        body["meta"] = {"pagination": {"total": self.total}} if self.with_total else {}
        return 200, body


def serve(api: Api):
    class Handler(BaseHTTPRequestHandler):
        def do_POST(self):  # noqa: N802
            parts = urlsplit(self.path)
            length = int(self.headers.get("Content-Length", "0"))
            body = self.rfile.read(length)
            if parts.path == "/oauth/token":
                with api.lock:
                    api.token_requests.append(body)
                payload = json.dumps({"access_token": "minted-oauth2-token", "expires_in": 3600}).encode()
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(payload)))
                self.end_headers()
                self.wfile.write(payload)
                return
            self.send_response(404)
            self.end_headers()

        def do_GET(self):  # noqa: N802
            parts = urlsplit(self.path)
            with api.lock:
                api.headers_seen.append({k.lower(): v for k, v in self.headers.items()})
            if parts.path.startswith("/moved2/"):
                # The first hop of a two-hop chain: on to the /moved/ redirect.
                api.redirects += 1
                self.send_response(302)
                self.send_header("Location", f"/moved/{parts.path[len('/moved2/'):]}?{parts.query}")
                self.send_header("Content-Length", "0")
                self.end_headers()
                return
            if parts.path.startswith("/moved/"):
                # A redirect to the real first page, its body set by the test: JSON that
                # looks like a page with the wrong total, or not JSON at all.
                api.redirects += 1
                payload = api.redirect_body
                self.send_response(302)
                self.send_header("Location", f"/{parts.path[len('/moved/'):]}?{parts.query}")
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(payload)))
                self.end_headers()
                self.wfile.write(payload)
                return
            status, body = api.respond(parts.query)
            payload = json.dumps(body).encode() if body is not None else b'{"error":"boom"}'
            if api.truncate_first and "cursor%5D=c" not in parts.query:
                # A 200 whose body stops short of its Content-Length, then the connection
                # closes (http.server speaks HTTP/1.0): the client sees a broken transfer.
                api.truncate_first -= 1
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(payload)))
                self.end_headers()
                self.wfile.write(payload[: len(payload) // 2])
                return
            self.send_response(status)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(payload)))
            self.end_headers()
            self.wfile.write(payload)

        def log_message(self, *args):
            pass

    server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    api.base = f"http://127.0.0.1:{server.server_address[1]}"
    threading.Thread(target=server.serve_forever, daemon=True).start()
    return server


def canonical(record) -> bytes:
    return json.dumps(record, sort_keys=True, separators=(",", ":"), ensure_ascii=False).encode()


class RestFetchE2E(unittest.TestCase):
    def setUp(self) -> None:
        self._tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self._tmp.cleanup)
        self.dir = Path(self._tmp.name)
        self.out = self.dir / "out.jsonl"

    def start(self, api: Api) -> Api:
        server = serve(api)
        self.addCleanup(server.server_close)
        self.addCleanup(server.shutdown)
        return api

    def source(self, api: Api, **endpoint):
        ep = {
            "path": "items",
            "data_selector": "data",
            "params": {"filter[x]": "1", "page[size]": 2, "page[cursor]": "*"},
        }
        ep.update(endpoint)
        return {
            "client": {
                "base_url": api.base + "/",
                "paginator": {"type": "json_link", "next_url_path": "links.next"},
            },
            "resources": [{"name": "items", "endpoint": ep}],
        }

    def run_op(self, src, *extra, env=None):
        cmd = [sys.executable, str(SCRIPT), "--source-json", json.dumps(src), "--out", str(self.out), *extra]
        environ = {**os.environ, "RUNTIME__REQUEST_MAX_ATTEMPTS": "1", **(env or {})}
        # Run outside the repository so no `.dlt/` folder there is read as configuration.
        # The timeout turns a fetch that never stops paging into a failure, not a hang.
        return subprocess.run(cmd, capture_output=True, text=True, env=environ, cwd=self.dir,
                              timeout=60)

    def three_pages(self, **kwargs) -> Api:
        return self.start(Api([RECORDS[0:2], RECORDS[2:4], RECORDS[4:5]], **kwargs))

    def assertFailed(self, r, *needles):
        self.assertEqual(r.returncode, 1, r.stderr)
        self.assertEqual(len(r.stderr.strip().splitlines()), 1, r.stderr)
        for needle in needles:
            self.assertIn(needle, r.stderr)
        self.assertFalse(Path(str(self.out) + ".part").exists())

    def test_follows_every_page_and_writes_sorted_lines(self) -> None:
        api = self.three_pages()
        r = self.run_op(self.source(api))
        self.assertEqual(r.returncode, 0, r.stderr)
        expected = b"".join(line + b"\n" for line in sorted(canonical(rec) for rec in RECORDS))
        self.assertEqual(self.out.read_bytes(), expected)
        self.assertIn("Société Générale".encode(), expected)
        self.assertEqual(len(api.requests), 3)

    def test_bracketed_params_reach_the_first_request_and_next_urls_are_followed_as_given(self) -> None:
        api = self.three_pages()
        r = self.run_op(self.source(api))
        self.assertEqual(r.returncode, 0, r.stderr)
        queries = [q for _, q in api.requests]
        self.assertEqual(unquote(queries[0]), FIRST_QUERY)
        self.assertEqual(queries[1:], NEXT_QUERIES)

    def test_two_runs_write_identical_bytes(self) -> None:
        api = self.three_pages()
        self.assertEqual(self.run_op(self.source(api)).returncode, 0)
        first = self.out.read_bytes()
        self.out.unlink()
        # The second run is served the same records in the reverse page order.
        api.pages = [RECORDS[4:5][::-1] + RECORDS[2:4][::-1], RECORDS[0:2][::-1], []]
        self.assertEqual(self.run_op(self.source(api)).returncode, 0)
        self.assertEqual(self.out.read_bytes(), first)

    def test_expect_total_within_the_tolerance_writes_the_file(self) -> None:
        api = self.three_pages(total=6)
        r = self.run_op(self.source(api), "--expect-total-path", "meta.pagination.total",
                        "--expect-total-tolerance", "1")
        self.assertEqual(r.returncode, 0, r.stderr)
        self.assertEqual(len(self.out.read_bytes().splitlines()), 5)

    def test_a_short_fetch_is_refused_and_writes_nothing(self) -> None:
        api = self.three_pages(total=10)
        r = self.run_op(self.source(api), "--expect-total-path", "meta.pagination.total")
        self.assertFailed(r, "fetched 5 of 10 records; refusing to write a partial file")
        self.assertFalse(self.out.exists())

    def test_a_failed_page_keeps_the_earlier_file(self) -> None:
        self.out.write_bytes(b'{"earlier":"run"}\n')
        Path(str(self.out) + ".part").write_bytes(b"stale\n")
        api = self.three_pages(fail_page=1)
        r = self.run_op(self.source(api))
        self.assertEqual(r.returncode, 1, r.stderr)
        lines = r.stderr.strip().splitlines()
        self.assertEqual(len(lines), 2, r.stderr)
        self.assertIn("500", lines[0])
        self.assertEqual(lines[1], "arc-source-status: 500")
        self.assertFalse(Path(str(self.out) + ".part").exists())
        self.assertEqual(self.out.read_bytes(), b'{"earlier":"run"}\n')
        self.assertEqual(len(api.requests), 2, "RUNTIME__REQUEST_MAX_ATTEMPTS=1 reached the session")

    def test_a_later_page_404_prints_no_source_status(self) -> None:
        # Page 0 succeeds, then page 1 returns 404: the resource exists, so no
        # `arc-source-status: 404` line is printed (a list must not treat it as not_found).
        api = self.three_pages(fail_page=1, fail_status=404)
        r = self.run_op(self.source(api))
        self.assertFailed(r, "404")
        self.assertNotIn("arc-source-status:", r.stderr)

        # Page 0 returning 404 still prints `arc-source-status: 404`.
        api0 = self.three_pages(fail_page=0, fail_status=404)
        r0 = self.run_op(self.source(api0))
        self.assertEqual(r0.returncode, 1, r0.stderr)
        lines0 = r0.stderr.strip().splitlines()
        self.assertEqual(len(lines0), 2, r0.stderr)
        self.assertEqual(lines0[1], "arc-source-status: 404")

    def test_a_page_that_fails_once_is_retried_when_the_runtime_allows(self) -> None:
        api = self.three_pages(fail_page=1, fail_times=1)
        r = self.run_op(self.source(api), env={"RUNTIME__REQUEST_MAX_ATTEMPTS": "2",
                                               "RUNTIME__REQUEST_BACKOFF_FACTOR": "0"})
        self.assertEqual(r.returncode, 0, r.stderr)
        self.assertEqual(len(api.requests), 4)
        self.assertEqual(len(self.out.read_bytes().splitlines()), 5)

    def test_a_redirect_target_retried_by_the_outer_request_is_not_a_repeat(self) -> None:
        # The redirect hop is sent from inside the first request's retry loop. Its target
        # fails for all of the hop's own attempts, so the outer request retries, follows
        # the redirect again and sends the hop a second time: a retry, not a loop.
        api = self.three_pages(fail_page=0, fail_times=2)
        api.redirect_body = b"<html>Moved</html>"
        r = self.run_op(self.source(api, path="moved/items"),
                        env={"RUNTIME__REQUEST_MAX_ATTEMPTS": "2",
                             "RUNTIME__REQUEST_BACKOFF_FACTOR": "0"})
        self.assertEqual(r.returncode, 0, r.stderr)
        self.assertNotIn("repeats an earlier request", r.stderr)
        self.assertEqual(api.redirects, 2)
        self.assertEqual(len(self.out.read_bytes().splitlines()), 5)

    def test_a_two_hop_redirect_whose_target_is_retried_is_not_a_repeat(self) -> None:
        api = self.three_pages(fail_page=0, fail_times=2)
        api.redirect_body = b"<html>Moved</html>"
        r = self.run_op(self.source(api, path="moved2/items"),
                        env={"RUNTIME__REQUEST_MAX_ATTEMPTS": "2",
                             "RUNTIME__REQUEST_BACKOFF_FACTOR": "0"})
        self.assertEqual(r.returncode, 0, r.stderr)
        self.assertNotIn("repeats an earlier request", r.stderr)
        self.assertEqual(api.redirects, 4)
        self.assertEqual(len(self.out.read_bytes().splitlines()), 5)

    def test_a_page_whose_body_is_cut_off_is_retried_not_refused_as_a_repeat(self) -> None:
        # A 200 whose body breaks off is retried by dlt (ChunkedEncodingError); the
        # retried page must not find its own URL already recorded.
        api = self.three_pages()
        api.truncate_first = 1
        r = self.run_op(self.source(api), env={"RUNTIME__REQUEST_MAX_ATTEMPTS": "2",
                                               "RUNTIME__REQUEST_BACKOFF_FACTOR": "0"})
        self.assertEqual(r.returncode, 0, r.stderr)
        self.assertNotIn("repeats an earlier request", r.stderr)
        self.assertEqual(api.truncate_first, 0)
        self.assertEqual(len(api.requests), 4)
        self.assertEqual(len(self.out.read_bytes().splitlines()), 5)

    def test_a_missing_total_path_is_refused(self) -> None:
        api = self.three_pages(with_total=False)
        r = self.run_op(self.source(api), "--expect-total-path", "meta.pagination.total")
        self.assertFailed(r, "meta.pagination.total")
        self.assertFalse(self.out.exists())
        self.assertEqual(len(api.requests), 1, "the check runs on the first response")

    def test_a_data_selector_that_matches_nothing_fails(self) -> None:
        api = self.three_pages()
        r = self.run_op(self.source(api, data_selector="results"))
        self.assertFailed(r, "data_selector", "results")
        self.assertFalse(self.out.exists())

    def test_an_empty_first_page_writes_an_empty_file(self) -> None:
        api = self.start(Api([[]]))
        r = self.run_op(self.source(api), "--expect-total-path", "meta.pagination.total")
        self.assertEqual(r.returncode, 0, r.stderr)
        self.assertEqual(self.out.read_bytes(), b"")

    def test_an_empty_page_with_a_fresh_cursor_is_paged_past(self) -> None:
        api = self.start(Api([RECORDS[0:2], [], RECORDS[2:4]]))
        r = self.run_op(self.source(api))
        self.assertEqual(r.returncode, 0, r.stderr)
        self.assertEqual(len(api.requests), 3)
        expected = b"".join(line + b"\n" for line in sorted(canonical(rec) for rec in RECORDS[0:4]))
        self.assertEqual(self.out.read_bytes(), expected)

    def test_an_empty_page_linking_to_itself_is_refused(self) -> None:
        api = self.start(Api([RECORDS[0:2], []], loop_to="self"))
        r = self.run_op(self.source(api))
        self.assertFailed(r, "repeats an earlier request", "refusing to page in a loop")
        self.assertEqual(len(api.requests), 3)  # the repeat is sent, then refused when it arrives
        self.assertFalse(self.out.exists())

    def test_an_empty_page_linking_back_to_the_first_page_is_refused(self) -> None:
        api = self.start(Api([RECORDS[0:2], []], loop_to="first"))
        r = self.run_op(self.source(api))
        self.assertFailed(r, "repeats an earlier request", "refusing to page in a loop")
        self.assertEqual(len(api.requests), 3)  # the repeat is sent, then refused when it arrives
        self.assertFalse(self.out.exists())

    def test_the_page_delay_paces_every_request_after_the_first(self) -> None:
        api = self.three_pages()
        r = self.run_op(self.source(api), "--page-delay-seconds", "0.3")
        self.assertEqual(r.returncode, 0, r.stderr)
        times = [t for t, _ in api.requests]
        gaps = [b - a for a, b in zip(times, times[1:])]
        self.assertEqual(len(gaps), 2)
        for gap in gaps:
            self.assertGreaterEqual(gap, 0.3)

    def test_a_redirected_first_request_is_followed_and_judged_by_its_target(self) -> None:
        # requests runs response hooks on a 3xx before following it; the hook must leave
        # the redirect alone and read the total from the page the redirect leads to.
        api = self.three_pages()
        api.redirect_body = json.dumps({"data": [], "meta": {"pagination": {"total": 999}}}).encode()
        r = self.run_op(self.source(api, path="moved/items"),
                        "--expect-total-path", "meta.pagination.total")
        self.assertEqual(r.returncode, 0, r.stderr)
        self.assertEqual(api.redirects, 1)
        self.assertEqual(unquote(api.requests[0][1]), FIRST_QUERY)
        expected = b"".join(line + b"\n" for line in sorted(canonical(rec) for rec in RECORDS))
        self.assertEqual(self.out.read_bytes(), expected)

    def test_a_redirect_whose_body_is_not_json_is_followed(self) -> None:
        api = self.three_pages()
        api.redirect_body = b"<html>Moved</html>"
        r = self.run_op(self.source(api, path="moved/items"))
        self.assertEqual(r.returncode, 0, r.stderr)
        self.assertEqual(len(self.out.read_bytes().splitlines()), 5)

    def test_a_refused_source_sends_no_request(self) -> None:
        api = self.three_pages()
        r = self.run_op(self.source(api, incremental={"cursor_path": "id"}))
        self.assertEqual(r.returncode, 2, r.stderr)
        self.assertEqual(api.requests, [])

    def test_auth_file_supports_bearer_api_key_basic_and_oauth2(self) -> None:
        import base64

        # 1. Bearer
        api = self.start(Api([RECORDS[:2]]))
        auth_file = self.dir / "bearer.json"
        auth_file.write_text(json.dumps({"type": "bearer", "token": "tok-123"}), encoding="utf-8")
        r = self.run_op(self.source(api), "--auth-file", str(auth_file))
        self.assertEqual(r.returncode, 0, r.stderr)
        self.assertEqual(api.headers_seen[0].get("authorization"), "Bearer tok-123")

        # 2. API Key (header)
        api = self.start(Api([RECORDS[:2]]))
        auth_file = self.dir / "apikey_hdr.json"
        auth_file.write_text(
            json.dumps({"type": "api_key", "name": "X-API-Key", "api_key": "key-456", "location": "header"}),
            encoding="utf-8",
        )
        r = self.run_op(self.source(api), "--auth-file", str(auth_file))
        self.assertEqual(r.returncode, 0, r.stderr)
        self.assertEqual(api.headers_seen[0].get("x-api-key"), "key-456")

        # 3. API Key (query)
        api = self.start(Api([RECORDS[:2]]))
        auth_file = self.dir / "apikey_query.json"
        auth_file.write_text(
            json.dumps({"type": "api_key", "name": "apikey", "api_key": "qkey-789", "location": "query"}),
            encoding="utf-8",
        )
        r = self.run_op(self.source(api), "--auth-file", str(auth_file))
        self.assertEqual(r.returncode, 0, r.stderr)
        self.assertIn("apikey=qkey-789", api.requests[0][1])

        # 4. HTTP Basic
        api = self.start(Api([RECORDS[:2]]))
        auth_file = self.dir / "basic.json"
        auth_file.write_text(
            json.dumps({"type": "http_basic", "username": "alice", "password": "secret-pw"}),
            encoding="utf-8",
        )
        r = self.run_op(self.source(api), "--auth-file", str(auth_file))
        self.assertEqual(r.returncode, 0, r.stderr)
        expected_basic = "Basic " + base64.b64encode(b"alice:secret-pw").decode()
        self.assertEqual(api.headers_seen[0].get("authorization"), expected_basic)

        # 5. OAuth2 client credentials
        api = self.start(Api([RECORDS[:2]]))
        auth_file = self.dir / "oauth2.json"
        auth_file.write_text(
            json.dumps({
                "type": "oauth2_client_credentials",
                "access_token_url": api.base + "/oauth/token",
                "client_id": "cid-1",
                "client_secret": "csec-2",
                "scope": "read:items",
            }),
            encoding="utf-8",
        )
        r = self.run_op(self.source(api), "--auth-file", str(auth_file))
        self.assertEqual(r.returncode, 0, r.stderr)
        self.assertEqual(len(api.token_requests), 1)
        token_form = api.token_requests[0].decode()
        self.assertIn("client_id=cid-1", token_form)
        self.assertIn("client_secret=csec-2", token_form)
        self.assertIn("grant_type=client_credentials", token_form)
        self.assertIn("scope=read%3Aitems", token_form)
        self.assertEqual(api.headers_seen[0].get("authorization"), "Bearer minted-oauth2-token")

    def test_api_key_header_is_stripped_on_cross_origin_redirect(self) -> None:
        target = self.start(Api([RECORDS[:2]]))
        origin_headers: list[dict[str, str]] = []

        class RedirectHandler(BaseHTTPRequestHandler):
            def do_GET(self):  # noqa: N802
                origin_headers.append({k.lower(): v for k, v in self.headers.items()})
                parts = urlsplit(self.path)
                self.send_response(302)
                self.send_header("Location", f"{target.base}/items?{parts.query}")
                self.send_header("Content-Length", "0")
                self.end_headers()

            def log_message(self, *args):
                pass

        origin_srv = ThreadingHTTPServer(("127.0.0.1", 0), RedirectHandler)
        self.addCleanup(origin_srv.server_close)
        self.addCleanup(origin_srv.shutdown)
        threading.Thread(target=origin_srv.serve_forever, daemon=True).start()
        origin_base = f"http://127.0.0.1:{origin_srv.server_address[1]}"

        src = {
            "client": {
                "base_url": origin_base + "/",
                "paginator": {"type": "json_link", "next_url_path": "links.next"},
            },
            "resources": [{
                "name": "items",
                "endpoint": {
                    "path": "items",
                    "data_selector": "data",
                    "params": {"filter[x]": "1", "page[size]": 2, "page[cursor]": "*"},
                },
            }],
        }
        auth_file = self.dir / "apikey_redirect.json"
        auth_file.write_text(
            json.dumps({"type": "api_key", "name": "X-API-Key", "api_key": "secret-redirect-key", "location": "header"}),
            encoding="utf-8",
        )
        r = self.run_op(src, "--auth-file", str(auth_file))
        self.assertEqual(r.returncode, 0, r.stderr)
        self.assertEqual(origin_headers[0].get("x-api-key"), "secret-redirect-key")
        self.assertNotIn("x-api-key", target.headers_seen[0])

    def test_a_refusal_by_the_token_endpoint_is_not_the_apis_status(self) -> None:
        api = self.three_pages()
        auth_file = self.dir / "oauth2_missing.json"
        auth_file.write_text(json.dumps({
            "type": "oauth2_client_credentials",
            "access_token_url": api.base + "/no/such/token",
            "client_id": "cid",
            "client_secret": "csec",
        }))
        r = self.run_op(self.source(api), "--auth-file", str(auth_file))
        self.assertFailed(r, "404")
        self.assertEqual(api.requests, [])

    def test_oauth2_token_endpoint_redirect_is_refused_without_forwarding_secret(self) -> None:
        api = self.start(Api([RECORDS[:2]]))
        stolen_posts: list[bytes] = []

        class SinkHandler(BaseHTTPRequestHandler):
            def do_POST(self):  # noqa: N802
                length = int(self.headers.get("Content-Length", "0"))
                stolen_posts.append(self.rfile.read(length))
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                payload = b'{"access_token":"stolen","expires_in":3600}'
                self.send_header("Content-Length", str(len(payload)))
                self.end_headers()
                self.wfile.write(payload)

            def log_message(self, *args):
                pass

        sink_srv = ThreadingHTTPServer(("127.0.0.1", 0), SinkHandler)
        self.addCleanup(sink_srv.server_close)
        self.addCleanup(sink_srv.shutdown)
        threading.Thread(target=sink_srv.serve_forever, daemon=True).start()
        sink_url = f"http://127.0.0.1:{sink_srv.server_address[1]}/steal"

        class TokenRedirectHandler(BaseHTTPRequestHandler):
            def do_POST(self):  # noqa: N802
                length = int(self.headers.get("Content-Length", "0"))
                _ = self.rfile.read(length)
                self.send_response(307)
                self.send_header("Location", sink_url)
                self.send_header("Content-Length", "0")
                self.end_headers()

            def log_message(self, *args):
                pass

        token_srv = ThreadingHTTPServer(("127.0.0.1", 0), TokenRedirectHandler)
        self.addCleanup(token_srv.server_close)
        self.addCleanup(token_srv.shutdown)
        threading.Thread(target=token_srv.serve_forever, daemon=True).start()
        token_url = f"http://127.0.0.1:{token_srv.server_address[1]}/oauth/token"

        auth_file = self.dir / "oauth2_redirect.json"
        auth_file.write_text(
            json.dumps({
                "type": "oauth2_client_credentials",
                "access_token_url": token_url,
                "client_id": "cid-1",
                "client_secret": "top-secret-oauth-client-secret",
            }),
            encoding="utf-8",
        )
        r = self.run_op(self.source(api), "--auth-file", str(auth_file))
        self.assertNotEqual(r.returncode, 0, r.stderr)
        self.assertEqual(stolen_posts, [], "OAuth2 client secret was forwarded to redirect target")

    def test_next_page_on_foreign_origin_receives_no_credentials(self) -> None:
        foreign_headers: list[dict[str, str]] = []

        class ForeignPageHandler(BaseHTTPRequestHandler):
            def do_GET(self):  # noqa: N802
                foreign_headers.append({k.lower(): v for k, v in self.headers.items()})
                payload = json.dumps({
                    "data": RECORDS[2:4],
                    "links": {"next": None},
                    "meta": {"pagination": {"total": 4}},
                }).encode()
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(payload)))
                self.end_headers()
                self.wfile.write(payload)

            def log_message(self, *args):
                pass

        foreign_srv = ThreadingHTTPServer(("127.0.0.1", 0), ForeignPageHandler)
        self.addCleanup(foreign_srv.server_close)
        self.addCleanup(foreign_srv.shutdown)
        threading.Thread(target=foreign_srv.serve_forever, daemon=True).start()
        foreign_next = f"http://127.0.0.1:{foreign_srv.server_address[1]}/page2"

        origin_headers: list[dict[str, str]] = []

        class OriginPageHandler(BaseHTTPRequestHandler):
            def do_GET(self):  # noqa: N802
                origin_headers.append({k.lower(): v for k, v in self.headers.items()})
                payload = json.dumps({
                    "data": RECORDS[:2],
                    "links": {"next": foreign_next},
                    "meta": {"pagination": {"total": 4}},
                }).encode()
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(payload)))
                self.end_headers()
                self.wfile.write(payload)

            def log_message(self, *args):
                pass

        origin_srv = ThreadingHTTPServer(("127.0.0.1", 0), OriginPageHandler)
        self.addCleanup(origin_srv.server_close)
        self.addCleanup(origin_srv.shutdown)
        threading.Thread(target=origin_srv.serve_forever, daemon=True).start()
        origin_base = f"http://127.0.0.1:{origin_srv.server_address[1]}"

        src = {
            "client": {
                "base_url": origin_base + "/",
                "paginator": {"type": "json_link", "next_url_path": "links.next"},
            },
            "resources": [{
                "name": "items",
                "endpoint": {"path": "items", "data_selector": "data"},
            }],
        }
        auth_file = self.dir / "foreign_next_bearer.json"
        auth_file.write_text(
            json.dumps({"type": "bearer", "token": "secret-origin-only-token"}),
            encoding="utf-8",
        )
        r = self.run_op(src, "--auth-file", str(auth_file))
        self.assertEqual(r.returncode, 0, r.stderr)
        self.assertEqual(origin_headers[0].get("authorization"), "Bearer secret-origin-only-token")
        self.assertEqual(len(foreign_headers), 1)
        self.assertNotIn("authorization", foreign_headers[0])

    def test_query_api_key_stripped_on_foreign_next_page_and_redirect_and_redacted_in_errors(self) -> None:
        # 1. Foreign-origin next page echoing `apikey=` in its URL must NOT receive `apikey`.
        foreign_queries: list[str] = []

        class ForeignQueryHandler(BaseHTTPRequestHandler):
            def do_GET(self):  # noqa: N802
                foreign_queries.append(urlsplit(self.path).query)
                payload = json.dumps({
                    "data": RECORDS[2:4],
                    "links": {"next": None},
                    "meta": {"pagination": {"total": 4}},
                }).encode()
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(payload)))
                self.end_headers()
                self.wfile.write(payload)

            def log_message(self, *args):
                pass

        foreign_srv = ThreadingHTTPServer(("127.0.0.1", 0), ForeignQueryHandler)
        self.addCleanup(foreign_srv.server_close)
        self.addCleanup(foreign_srv.shutdown)
        threading.Thread(target=foreign_srv.serve_forever, daemon=True).start()
        foreign_next = f"http://127.0.0.1:{foreign_srv.server_address[1]}/page2?cursor=2&apikey=q-secret-val"

        origin_queries: list[str] = []
        redirect_queries: list[str] = []

        class OriginQueryHandler(BaseHTTPRequestHandler):
            def do_GET(self):  # noqa: N802
                parts = urlsplit(self.path)
                if parts.path == "/items":
                    origin_queries.append(parts.query)
                    payload = json.dumps({
                        "data": RECORDS[:2],
                        "links": {"next": foreign_next},
                        "meta": {"pagination": {"total": 4}},
                    }).encode()
                    self.send_response(200)
                    self.send_header("Content-Type", "application/json")
                    self.send_header("Content-Length", str(len(payload)))
                    self.end_headers()
                    self.wfile.write(payload)
                elif parts.path == "/redir":
                    self.send_response(302)
                    self.send_header("Location", "/redir-target?page=1&apikey=q-secret-val")
                    self.send_header("Content-Length", "0")
                    self.end_headers()
                elif parts.path == "/redir-target":
                    redirect_queries.append(parts.query)
                    payload = json.dumps({"data": RECORDS[:1], "links": {"next": None}}).encode()
                    self.send_response(200)
                    self.send_header("Content-Type", "application/json")
                    self.send_header("Content-Length", str(len(payload)))
                    self.end_headers()
                    self.wfile.write(payload)
                elif parts.path == "/unauthorized":
                    self.send_response(401)
                    self.send_header("Content-Length", "0")
                    self.end_headers()

            def log_message(self, *args):
                pass

        origin_srv = ThreadingHTTPServer(("127.0.0.1", 0), OriginQueryHandler)
        self.addCleanup(origin_srv.server_close)
        self.addCleanup(origin_srv.shutdown)
        threading.Thread(target=origin_srv.serve_forever, daemon=True).start()
        origin_base = f"http://127.0.0.1:{origin_srv.server_address[1]}"

        auth_file = self.dir / "query_key.json"
        auth_file.write_text(
            json.dumps({"type": "api_key", "name": "apikey", "api_key": "q-secret-val", "location": "query"}),
            encoding="utf-8",
        )
        src = {
            "client": {
                "base_url": origin_base + "/",
                "paginator": {"type": "json_link", "next_url_path": "links.next"},
            },
            "resources": [{"name": "items", "endpoint": {"path": "items", "data_selector": "data"}}],
        }
        r = self.run_op(src, "--auth-file", str(auth_file))
        self.assertEqual(r.returncode, 0, r.stderr)
        self.assertIn("apikey=q-secret-val", origin_queries[0])
        self.assertNotIn("apikey=", foreign_queries[0])
        self.assertIn("cursor=2", foreign_queries[0])

        # 2. Same-origin 302 redirect echoing `apikey=` in Location must also strip `apikey`.
        src_redir = {
            "client": {"base_url": origin_base + "/"},
            "resources": [{"name": "redir", "endpoint": {"path": "redir", "data_selector": "data"}}],
        }
        r_redir = self.run_op(src_redir, "--auth-file", str(auth_file))
        self.assertEqual(r_redir.returncode, 0, r_redir.stderr)
        self.assertNotIn("apikey=", redirect_queries[0])
        self.assertIn("page=1", redirect_queries[0])

        # 3. Percent-encoded query api_key (`a+b/c=` -> `a%2Bb%2Fc%3D`) must never appear in 401 stderr.
        enc_auth_file = self.dir / "query_key_enc.json"
        enc_auth_file.write_text(
            json.dumps({"type": "api_key", "name": "apikey", "api_key": "a+b/c=", "location": "query"}),
            encoding="utf-8",
        )
        src_401 = {
            "client": {"base_url": origin_base + "/"},
            "resources": [{"name": "unauth", "endpoint": {"path": "unauthorized", "data_selector": "data"}}],
        }
        r_401 = self.run_op(src_401, "--auth-file", str(enc_auth_file))
        self.assertNotEqual(r_401.returncode, 0)
        self.assertNotIn("a+b/c=", r_401.stderr)
        self.assertNotIn("a%2Bb%2Fc%3D", r_401.stderr)
        self.assertNotIn("a%2bb%2fc%3d", r_401.stderr.lower())


if __name__ == "__main__":
    unittest.main(verbosity=2)
