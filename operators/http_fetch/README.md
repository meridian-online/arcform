# http_fetch

Downloads one file over HTTP or HTTPS into the Protocol directory. Or sends a request with a body, such as a `POST` or a SOAP call, and keeps the reply. Pin a download's SHA-256 and a run takes it from arc's shared fetch cache without asking the origin again. Its code lives in arc itself (`src/operator/http_fetch.rs`).

<!-- arc:reference:start -->

## Reference

<!-- Generated from arc's operator catalogue (src/operator.rs). Edit it there, then run `ARC_UPDATE_READMES=1 cargo test --lib operator::reference`. -->

Downloads the file at one HTTP or HTTPS address, or sends a request with a body and keeps the reply.

### What it wraps

- [ureq](https://github.com/algesten/ureq): The HTTP client that makes the request; arc writes the body atomically and, with `sha256` set, checks it against the pin.

### Reads

| Key | Names | Required | Description |
|---|---|---|---|
| `body_file` | file | no | The file sent as the request body, relative to the protocol directory. |

### Writes

| Key | Names | Required | Description |
|---|---|---|---|
| `out` | file | yes | The file the download is written to, relative to the protocol directory and inside it. |

### Parameters

| Key | Type | Required | Default | Description |
|---|---|---|---|---|
| `body` | string | no | none | The request body, sent as written: a JSON document, a form, or a SOAP or XML-RPC envelope. Say what it is with a `Content-Type` in `headers`. It is part of the Protocol, so keep secrets out of it; send them with `headers_env`. Not with `GET` or `body_file`. |
| `headers` | mapping | no | none | Extra non-secret request headers (a default User-Agent is set unless overridden). Literal Authorization and Cookie headers are refused; use `headers_env` instead. |
| `headers_env` | mapping | no | none | Secret-backed request headers. Each value is an environment-variable name (`[A-Za-z_][A-Za-z0-9_]*`) or `{ env, prefix?, suffix? }`. Resolved values bypass the shared fetch cache and are stripped on HTTP redirects. |
| `method` | one of `GET`, `POST`, `PUT`, `PATCH` | no | `GET` | The request method. Any but `GET` sends the body, keeps the reply in `out` without the shared fetch cache, and fails if it is redirected. |
| `sha256` | string | no | none | Pin the artifact's SHA-256. Pinned bytes are taken from the shared fetch cache without asking the origin, and a transfer that does not match is refused. The reply to any other method is checked against it too, but the request is always sent. |
| `url` | string | yes | none | Source URL (http/https). |

### Example step

```yaml
- name: fetch_tickers
  op: http_fetch@1
  with:
    url: https://openlake.meridian.online/sec/company_tickers_exchange.parquet
    out: raw/company_tickers_exchange.parquet
```

<!-- arc:reference:end -->
