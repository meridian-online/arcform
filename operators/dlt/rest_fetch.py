# /// script
# requires-python = ">=3.10"
# dependencies = ["dlt==1.32.0"]
# ///
"""dlt@1 — page one resource of a REST API and write its records as JSON Lines.

The Protocol step's `source` is dlt's own `rest_api` configuration: base URL, headers,
paginator, endpoint path, query parameters and data selector all come from there. This
script names no source, endpoint, field or header value; it adds only what a
reproducible file needs and dlt does not give:

  REFUSALS, before any request (exit 2, one line each). One resource; no key named `incremental`,
    `auth` or `processing_steps` anywhere except inside a request's own `params`,
    `headers`, `json` or `data`; no literal `Authorization` or `Cookie` header under `headers`;
    no parameter of `type: resolve` or `type: incremental`; no `write_disposition` other than
    `replace`. Credentials are supplied separately via `--auth-file` (resolved from `with.auth`
    environment variables), never inside `source` or argv, and are never sent across redirects
    or to origins other than `client.base_url`. Each refusal guards against hidden cross-run
    state, plaintext secrets in manifests, out-of-sight record reshaping, or multi-resource
    fan-out.

  CANONICAL OUTPUT. Each record serialised with sorted keys, no whitespace and UTF-8
    kept as UTF-8, one per line, lines sorted by their bytes. Page order from an API is
    often unstable; sorted lines make two runs over the same data byte-identical. No
    records writes an empty file.

  ATOMIC WRITE. Built in `<out>.part` and renamed only on success. A failed or short
    fetch leaves an earlier good `out` untouched and removes the `.part`, so a stale
    partial file is never mistaken for a fresh one.

  EXPECT_TOTAL. Optional dotted path into the FIRST response's JSON body where the API
    reports its record count. Fewer records than that count minus the tolerance is a
    paging failure that stopped early, and nothing is written (exit 1).

  SOURCE STATUS. When the API's own answer stopped the fetch, the last line on stderr is
    `arc-source-status: <code>`, which arc reads. A failure with no answer, such as a
    refused connection, a refusal by an OAuth2 token endpoint, and a 4xx client error
    (other than 429) after at least one 2xx page has already loaded print no such line.

  PAGING LOOPS. A GET page whose final URL, query included, was already read in this
    run is a next link that leads back to an earlier page; the fetch fails (exit
    1) and writes nothing. An empty page alone does not end the fetch: some cursor APIs
    return one partway through with a cursor to more records.

  PACING. `--page-delay-seconds` sleeps before each request after the first. dlt's REST
    client retries failed requests but has no pacing of its own.

  RETRIES are dlt's own: the session here is the one RESTClient would build for itself
    (dlt's retrying `Client`, without raise_for_status), so `RUNTIME__REQUEST_MAX_ATTEMPTS`
    and its siblings apply as they would to any dlt source. The session is built here
    only so the pacing can wrap it, outside the retries.

dlt is imported inside `fetch()`, so everything above the fetch is importable, and
tested, with the standard library alone.

Run standalone:
    uv run operators/dlt/rest_fetch.py --source-json "$(cat source.json)" --out out.jsonl
"""
from __future__ import annotations

import argparse
import copy
import json
import math
import os
import sys
import time
from urllib.parse import parse_qsl, quote, quote_plus, urlencode, urlsplit, urlunsplit

# Keys whose contents are what a request carries, not dlt configuration: a query
# parameter called `auth` is the API's business, not a credential block.
REQUEST_CONTENT = frozenset({"params", "headers", "json", "data"})
REFUSED_KEYS = {
    "incremental": "incremental loading keeps state between runs; dlt@1 fetches everything every run",
    "auth": "credentials do not belong in source; declare with.auth referencing environment variables instead",
    "processing_steps": "records are reshaped in a later SQL step, where the change is visible",
}


def _where(path: str, key: str) -> str:
    return f"{path}.{key}" if path else key


def _walk(node: object, path: str, problems: list[str]) -> None:
    if isinstance(node, dict):
        for key, value in node.items():
            here = _where(path, str(key))
            if key in REFUSED_KEYS:
                problems.append(f"source: {here} is refused: {REFUSED_KEYS[key]}")
                continue
            if key == "write_disposition":
                disposition = value.get("disposition") if isinstance(value, dict) else value
                if disposition != "replace":
                    problems.append(
                        f"source: {here} is {json.dumps(value)}; dlt@1 only replaces its file"
                    )
                continue
            if key == "params" and isinstance(value, dict):
                for name, param in value.items():
                    kind = param.get("type") if isinstance(param, dict) else None
                    if kind in ("resolve", "incremental"):
                        problems.append(
                            f"source: {here}.{name} is a {kind} parameter; dlt@1 fetches "
                            "one resource with no state"
                        )
                continue
            if key == "headers" and isinstance(value, dict):
                for hdr_name in value:
                    if isinstance(hdr_name, str) and hdr_name.lower() in ("authorization", "cookie"):
                        problems.append(
                            f"source: {here}.{hdr_name} is refused: literal credential headers do "
                            "not belong in source; declare with.auth referencing environment variables instead"
                        )
                continue
            if key in REQUEST_CONTENT:
                continue
            _walk(value, here, problems)
    elif isinstance(node, list):
        for i, value in enumerate(node):
            _walk(value, f"{path}[{i}]", problems)


def source_problems(source: object) -> list[str]:
    """One message per refusal; empty when the source can run."""
    if not isinstance(source, dict):
        return [f"source must be a mapping (dlt's rest_api configuration); found a {type(source).__name__}"]
    problems: list[str] = []
    client = source.get("client")
    base_url = client.get("base_url") if isinstance(client, dict) else None
    if not isinstance(base_url, str) or not base_url:
        problems.append("source has no client.base_url")
    resources = source.get("resources")
    if not isinstance(resources, list):
        found = "none" if resources is None else f"a {type(resources).__name__}"
        problems.append(f"source.resources must be a list of exactly one resource; found {found}")
    elif len(resources) != 1:
        problems.append(
            f"source.resources must be a list of exactly one resource; found {len(resources)}"
        )
    _walk(source, "", problems)
    return problems


def dotted_get(body: object, path: str) -> object:
    """Walk `a.b.c` through mappings; KeyError naming the path and the missing part."""
    node = body
    for part in path.split("."):
        if not isinstance(node, dict) or part not in node:
            raise KeyError(f"{path}: no {part!r} in the first response body")
        node = node[part]
    return node


def canonical_line(record: object) -> str:
    return json.dumps(record, sort_keys=True, separators=(",", ":"), ensure_ascii=False)


def write_records(records: list, out: str) -> None:
    """Sort the canonical lines by their UTF-8 bytes, write `<out>.part`, rename."""
    lines = sorted(canonical_line(r).encode("utf-8") for r in records)
    part = out + ".part"
    # A killed run can leave a stale .part. A symbolic link left at that name would carry
    # the write to the file it points to, so whatever is there goes and "x" makes it new.
    _remove(part)
    with open(part, "xb") as fh:
        for line in lines:
            fh.write(line)
            fh.write(b"\n")
    os.replace(part, out)


def _as_count(value: object, path: str) -> int:
    if isinstance(value, bool):
        raise ValueError(f"{path} is {value!r}, not a record count")
    if isinstance(value, int):
        return value
    if isinstance(value, float) and value.is_integer():
        return int(value)
    if isinstance(value, str) and value.strip().isdigit():
        return int(value)
    raise ValueError(f"{path} is {value!r}, not a record count")


def load_auth_file(path: str | None) -> dict | None:
    """Read and validate resolved auth JSON from a 0600 file without echoing secret values."""
    if path is None:
        return None
    try:
        with open(path, "r", encoding="utf-8") as fh:
            data = json.load(fh)
    except OSError as exc:
        raise ValueError(f"--auth-file could not be read: {exc.strerror or type(exc).__name__}")
    except json.JSONDecodeError:
        raise ValueError("--auth-file is not valid JSON")
    if not isinstance(data, dict):
        raise ValueError("--auth-file must contain a JSON object")
    kind = data.get("type")
    if kind == "bearer":
        if not isinstance(data.get("token"), str) or not data["token"]:
            raise ValueError("--auth-file bearer auth requires a non-empty 'token'")
    elif kind == "api_key":
        if not isinstance(data.get("api_key"), str) or not data["api_key"]:
            raise ValueError("--auth-file api_key auth requires a non-empty 'api_key'")
        if not isinstance(data.get("name"), str) or not data["name"]:
            raise ValueError("--auth-file api_key auth requires a non-empty 'name'")
        loc = data.get("location", "header")
        if loc not in ("header", "query"):
            raise ValueError("--auth-file api_key location must be 'header' or 'query'")
    elif kind == "http_basic":
        if not isinstance(data.get("username"), str) or not data["username"]:
            raise ValueError("--auth-file http_basic auth requires a non-empty 'username'")
        if not isinstance(data.get("password"), str) or not data["password"]:
            raise ValueError("--auth-file http_basic auth requires a non-empty 'password'")
    elif kind == "oauth2_client_credentials":
        for field in ("access_token_url", "client_id", "client_secret"):
            if not isinstance(data.get(field), str) or not data[field]:
                raise ValueError(f"--auth-file oauth2_client_credentials requires a non-empty '{field}'")
        scope = data.get("scope")
        if scope is not None and (not isinstance(scope, str) or not scope):
            raise ValueError("--auth-file oauth2_client_credentials 'scope' must be a non-empty string")
    else:
        raise ValueError(
            "--auth-file 'type' must be one of bearer, api_key, http_basic, oauth2_client_credentials"
        )
    return data


def _build_dlt_auth(auth_cfg: dict) -> object:
    from dlt.sources.helpers.rest_client.auth import (
        APIKeyAuth,
        BearerTokenAuth,
        HttpBasicAuth,
        OAuth2ClientCredentials,
    )

    kind = auth_cfg["type"]
    if kind == "bearer":
        return BearerTokenAuth(token=auth_cfg["token"])
    if kind == "api_key":
        return APIKeyAuth(
            name=auth_cfg["name"],
            api_key=auth_cfg["api_key"],
            location=auth_cfg.get("location", "header"),
        )
    if kind == "http_basic":
        return HttpBasicAuth(
            username=auth_cfg["username"],
            password=auth_cfg["password"],
        )
    if kind == "oauth2_client_credentials":
        from dlt.sources.helpers.requests.retry import Client

        token_session = Client(raise_for_status=False).session
        orig_token_send = token_session.send

        def no_redirect_token_send(request, **kwargs):
            kwargs["allow_redirects"] = False
            resp = orig_token_send(request, **kwargs)
            resp.from_token_endpoint = True  # see source_status
            if resp.is_redirect:
                raise ValueError(
                    "OAuth2 token endpoint returned a redirect; refusing to follow redirect carrying client credentials"
                )
            return resp

        token_session.send = no_redirect_token_send
        req_data = {"scope": auth_cfg["scope"]} if auth_cfg.get("scope") else None
        return OAuth2ClientCredentials(
            access_token_url=auth_cfg["access_token_url"],
            client_id=auth_cfg["client_id"],
            client_secret=auth_cfg["client_secret"],
            access_token_request_data=req_data,
            session=token_session,
        )
    raise ValueError(f"unsupported auth type: {kind}")


def _url_origin(url: str) -> tuple[str, str, int | None]:
    parts = urlsplit(url)
    scheme = parts.scheme.lower()
    host = (parts.hostname or "").lower()
    port = parts.port
    if port is None:
        if scheme == "http":
            port = 80
        elif scheme == "https":
            port = 443
    return (scheme, host, port)


def _strip_request_credentials(prepared_request, auth_config: dict) -> None:
    """Remove credential headers (and query api_key if configured) from a prepared request."""
    for hdr in list(prepared_request.headers):
        if hdr.lower() in ("authorization", "cookie"):
            prepared_request.headers.pop(hdr, None)
    if auth_config.get("type") == "api_key":
        loc = auth_config.get("location", "header")
        if loc == "header":
            key_name = auth_config["name"].lower()
            for hdr in list(prepared_request.headers):
                if hdr.lower() == key_name:
                    prepared_request.headers.pop(hdr, None)
        elif loc == "query" and getattr(prepared_request, "url", None):
            parts = urlsplit(prepared_request.url)
            kept = [
                (k, v)
                for k, v in parse_qsl(parts.query, keep_blank_values=True)
                if k != auth_config["name"]
            ]
            prepared_request.url = urlunsplit(
                (parts.scheme, parts.netloc, parts.path, urlencode(kept, doseq=True), parts.fragment)
            )


def _redact_url(url: str, auth_config: dict | None) -> str:
    """Replace any query-string api_key parameter in `url` with `[redacted]`."""
    if not auth_config or auth_config.get("type") != "api_key" or auth_config.get("location") != "query":
        return url
    key_name = auth_config["name"]
    parts = urlsplit(url)
    if not parts.query:
        return url
    redacted = [
        (k, "[redacted]" if k == key_name else v)
        for k, v in parse_qsl(parts.query, keep_blank_values=True)
    ]
    return urlunsplit(
        (parts.scheme, parts.netloc, parts.path, urlencode(redacted, doseq=True), parts.fragment)
    )


def _redact_text(text: str, auth_config: dict | None) -> str:
    """Scrub raw and URL-encoded query api_key values (plus other auth secrets) from error text."""
    if not auth_config:
        return text
    secrets: list[str] = []
    for field in ("token", "api_key", "password", "client_secret"):
        val = auth_config.get(field)
        if isinstance(val, str) and val:
            secrets.append(val)
            secrets.append(quote(val, safe=""))
            secrets.append(quote_plus(val))
    for secret in sorted(set(secrets), key=len, reverse=True):
        text = text.replace(secret, "[redacted]")
    return text


class PagingLoop(Exception):
    """The API's next page is a request this run has already made."""


def fetch(
    source: dict,
    expect_total_path: str | None,
    page_delay_seconds: float,
    auth_config: dict | None = None,
) -> tuple[list, int | None]:
    """Page the source's one resource; return its records and the first response's total."""
    from dlt.common import jsonpath
    from dlt.sources.helpers.requests.retry import Client
    from dlt.sources.rest_api import rest_api_resources

    source = copy.deepcopy(source)
    defaults = (source.get("resource_defaults") or {}).get("endpoint") or {}
    if isinstance(defaults, str):
        defaults = {}

    resource = source["resources"][0]
    if isinstance(resource, str):
        resource = {"name": resource, "endpoint": {"path": resource}}
    endpoint = resource.get("endpoint")
    if endpoint is None:
        endpoint = {"path": resource.get("name")}
    elif isinstance(endpoint, str):
        endpoint = {"path": endpoint}
    resource["endpoint"] = endpoint
    source["resources"][0] = resource
    selector = endpoint.get("data_selector", defaults.get("data_selector"))

    state: dict = {"first": True, "total": None}
    pages_read: set[str] = set()

    def on_response(response, *args, **kwargs):
        # A requests response hook: runs on every attempt, before dlt's fallback
        # raise_for_status, so an error response is left for that to raise. requests
        # also runs it on a 3xx before following it (`ok` is true below 400), so a
        # redirect is left alone too and the page it leads to is judged instead.
        if not response.ok or response.is_redirect:
            return response
        # A GET page whose final URL was already read in this run is a next link that
        # leads back, which no paginator would stop on. Only a final 2xx reaches here,
        # but one whose body breaks off is retried by dlt, so the URL is recorded only
        # at the end, once the body has been read and every check has passed.
        is_get = response.request.method == "GET"
        if is_get and response.url in pages_read:
            safe_url = _redact_url(response.url, auth_config)
            raise PagingLoop(
                f"the API's next page repeats an earlier request ({safe_url}); "
                "refusing to page in a loop"
            )
        body = response.json()
        if selector and not jsonpath.find_values(selector, body):
            safe_url = _redact_url(response.url, auth_config)
            raise ValueError(f"data_selector {selector!r} matches nothing in the response from {safe_url}")
        if state["first"]:
            if expect_total_path:
                state["total"] = _as_count(dotted_get(body, expect_total_path), expect_total_path)
            state["first"] = False
        if is_get:
            pages_read.add(response.url)
        return response

    # An endpoint's response_actions replace the defaults' rather than adding to them.
    actions = endpoint.get("response_actions") or defaults.get("response_actions") or []
    endpoint["response_actions"] = list(actions) + [on_response]

    session = Client(raise_for_status=False).session  # what RESTClient builds by default
    send = session.send  # already wrapped in dlt's retries; pacing sits outside them
    sent = [0]
    base_origin = _url_origin(source["client"]["base_url"])

    def paced_send(request, **kwargs):
        if sent[0] and page_delay_seconds:
            time.sleep(page_delay_seconds)
        sent[0] += 1
        if auth_config is not None and _url_origin(request.url) != base_origin:
            # Never send credentials to a host other than `client.base_url` (for example via
            # a paginator next-page link pointing at a foreign origin).
            _strip_request_credentials(request, auth_config)
        return send(request, **kwargs)

    session.send = paced_send
    if auth_config is not None:
        orig_rebuild_auth = session.rebuild_auth

        def strip_credentials_on_redirect(prepared_request, response):
            orig_rebuild_auth(prepared_request, response)
            # Never carry credentials across any HTTP redirect (same-host or cross-host).
            _strip_request_credentials(prepared_request, auth_config)

        session.rebuild_auth = strip_credentials_on_redirect
        source["client"]["auth"] = _build_dlt_auth(auth_config)
    source["client"]["session"] = session

    (only,) = rest_api_resources(source)
    try:
        records = list(only)
    except Exception as exc:
        if not state["first"]:
            setattr(exc, "_arc_after_first_page", True)
        raise
    return records, state["total"]


def _innermost(exc: BaseException) -> BaseException:
    seen = set()
    while id(exc) not in seen:
        seen.add(id(exc))
        nxt = exc.__cause__ or exc.__context__
        if nxt is None:
            break
        exc = nxt
    return exc


def source_status(exc: BaseException) -> int | None:
    """The status, 400 or over, with which the API stopped the fetch; None for any other
    failure. A token endpoint's refusal says nothing of the resource, so it is left out.
    A 4xx client error (other than 429) after at least one 2xx page has loaded means a
    broken pagination link on a resource that exists rather than a missing item, so it
    also prints no status."""
    after_first_page = bool(getattr(exc, "_arc_after_first_page", False))
    seen = set()
    node: BaseException | None = exc
    while node is not None and id(node) not in seen:
        seen.add(id(node))
        if getattr(node, "_arc_after_first_page", False):
            after_first_page = True
        response = getattr(node, "response", None)
        status = getattr(response, "status_code", None)
        if isinstance(status, int) and status >= 400:
            if getattr(response, "from_token_endpoint", False):
                return None
            if after_first_page and 400 <= status < 500 and status != 429:
                return None
            return status
        node = node.__cause__ or node.__context__
    return None


def _one_line(exc: BaseException) -> str:
    root = _innermost(exc)
    text = str(root).strip().splitlines()
    return f"{type(root).__name__}: {text[0] if text else ''}".rstrip(": ")


def _refuse(lines: list[str]) -> None:
    for line in lines:
        print(f"error: {line}", file=sys.stderr)
    sys.exit(2)


def _remove(path: str) -> None:
    try:
        os.remove(path)
    except FileNotFoundError:
        pass


def main() -> None:
    ap = argparse.ArgumentParser(description="Page one REST resource through dlt to sorted JSON Lines.")
    ap.add_argument("--source-json", required=True, help="dlt rest_api configuration, as JSON")
    ap.add_argument("--out", required=True, help="output JSON Lines path (written atomically)")
    ap.add_argument("--expect-total-path", default=None)
    ap.add_argument("--expect-total-tolerance", type=int, default=None)
    ap.add_argument("--page-delay-seconds", type=float, default=0.0)
    ap.add_argument("--auth-file", default=None, help="JSON file holding resolved auth config")
    args = ap.parse_args()

    try:
        source = json.loads(args.source_json)
    except json.JSONDecodeError as exc:
        _refuse([f"--source-json is not JSON: {exc}"])

    problems = source_problems(source)
    if args.expect_total_tolerance is not None and args.expect_total_path is None:
        problems.append("expect_total has a tolerance but no path")
    if args.expect_total_path is not None and not args.expect_total_path:
        problems.append("expect_total.path is empty")
    tolerance = args.expect_total_tolerance or 0
    if tolerance < 0:
        problems.append(f"expect_total.tolerance is {tolerance}; it must be 0 or more")
    delay = args.page_delay_seconds
    if not math.isfinite(delay) or delay < 0:
        problems.append(f"page_delay_seconds is {delay}; it must be a finite number, 0 or more")
    auth_config: dict | None = None
    try:
        auth_config = load_auth_file(args.auth_file)
    except ValueError as exc:
        problems.append(str(exc))
    if problems:
        _refuse(problems)

    part = args.out + ".part"
    try:
        records, total = fetch(source, args.expect_total_path, delay, auth_config=auth_config)
    except Exception as exc:  # one line, not dlt's nested traceback
        _remove(part)
        root = _innermost(exc)
        if isinstance(root, PagingLoop):
            print(f"error: {_redact_text(str(root), auth_config)}", file=sys.stderr)
        else:
            print(f"error: fetch failed: {_redact_text(_one_line(exc), auth_config)}", file=sys.stderr)
            status = source_status(exc)
            if status is not None:
                print(f"arc-source-status: {status}", file=sys.stderr)
        sys.exit(1)

    if args.expect_total_path is not None:
        if total is None:
            _remove(part)
            print(f"error: expect_total.path {args.expect_total_path} was not read: no response", file=sys.stderr)
            sys.exit(1)
        if len(records) < total - tolerance:
            _remove(part)
            print(
                f"error: fetched {len(records)} of {total} records; refusing to write a partial file",
                file=sys.stderr,
            )
            sys.exit(1)

    try:
        write_records(records, args.out)
    except Exception as exc:
        _remove(part)
        print(f"error: writing {args.out} failed: {_one_line(exc)}", file=sys.stderr)
        sys.exit(1)
    print(f"wrote {len(records)} records to {args.out}", file=sys.stderr)


if __name__ == "__main__":
    main()
