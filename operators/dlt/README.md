# dlt

Pages one resource of a REST API with [dlt](https://dlthub.com) and writes its records to a JSON Lines file. The step's `source` is dlt's own `rest_api` source configuration (base URL, headers, paginator, endpoint, query parameters, and data selector); arc passes it to dlt as JSON and names no API of its own.

## Behaviour and limits

- **Deterministic output:** records are written as the API returns them after the data selector, with keys sorted and lines sorted by their bytes so two runs over the same data produce the same file. Renaming, flattening and typing belong in the Protocol's SQL steps after this one, where the change can be seen and tested.
- **Pagination:** paging ends when the paginator runs out of pages. A next link that leads to a page already read in the run fails the step and writes nothing, preventing infinite loops, while an empty page partway through is paged past when it carries a fresh cursor.
- **Authentication and refusals:** the step refuses `auth` inside `source`, literal `Authorization` or `Cookie` headers in `source`, incremental loading, and more than one resource before sending any request. Declare environment-variable names under `with.auth` instead (passed to the script via a mode-0600 `--auth-file`, never in argv, and never forwarded across redirects or to foreign origins).
- **One resource per step, full fetch each run:** incremental loading keeps state between runs, whereas this step fetches everything on every run so its file depends on the API alone. One resource per step keeps one step to one file, so fetch multiple resources in separate steps.
- **Runtime:** its script is `rest_fetch.py` beside this README, named so it cannot shadow the `dlt` package it imports; arc runs it with `uv`, pinning `dlt` to one release.

<!-- arc:reference:start -->

## Reference

<!-- Generated from arc's operator catalogue (src/operator.rs). Edit it there, then run `ARC_UPDATE_READMES=1 cargo test --lib operator::reference`. -->

Pages one resource of a REST API with dlt and writes its records to a sorted JSON Lines file.

### What it wraps

- [dlt](https://dlthub.com): Pages a REST API from a `rest_api` source configuration and yields its records.

### Writes

| Key | Names | Required | Description |
|---|---|---|---|
| `out` | file | yes | The JSON Lines file the records are written to, relative to the protocol directory, replaced only by a fetch that succeeds in full. |

### Parameters

| Key | Type | Required | Default | Description |
|---|---|---|---|---|
| `auth` | mapping | no | none | Optional authentication configuration (`bearer`, `api_key`, `http_basic`, or `oauth2_client_credentials`). Secret fields name environment variables (`[A-Za-z_][A-Za-z0-9_]*`), never literal values; resolved credentials are passed to dlt via a mode-0600 temporary file (`--auth-file`), never in argv. |
| `expect_total` | mapping | no | none | Optional guard against a fetch that stops early. `path` is a dotted path into the first response's JSON body where the API reports its record count; the fetch is refused, and nothing written, when it returns fewer records than that count minus `tolerance` (an integer, 0 or more, default 0). |
| `page_delay_seconds` | number | no | `0.0` | Seconds to pause before each request after the first, for an API that throttles. dlt retries failed requests but has no pacing of its own. |
| `source` | mapping | yes | none | dlt's own `rest_api` source configuration, as dlt's documentation describes it: the client's base URL, headers and paginator, and exactly one resource with its endpoint, query parameters and data selector. Passed to dlt as JSON, so a bracketed query key stays as written and an integer stays an integer. Refused, before any request: no `client.base_url`; other than one resource; a key named `incremental`, `auth` or `processing_steps` anywhere except inside a request's own `params`, `headers`, `json` or `data`, where such a name is the API's business; a literal `Authorization` or `Cookie` header under `headers:` (declare credentials under `with.auth:` instead); a parameter of `type: resolve` or `type: incremental`; a `write_disposition` other than `replace`. |

### Example step

```yaml
- name: fetch_gleif_sec_registrations
  op: dlt@1
  with:
    source:                                  # dlt's rest_api configuration
      client:
        base_url: https://api.gleif.org/api/v1/
        headers:
          User-Agent: "Meridian Protocol (open-analytics; research@meridian.online)"
        paginator: { type: json_link, next_url_path: links.next }
      resources:
        - name: lei_records
          endpoint:
            path: lei-records
            data_selector: data
            params:
              "filter[entity.registeredAt]": RA000665
              "page[size]": 200
              "page[cursor]": "*"
    expect_total: { path: meta.pagination.total, tolerance: 200 }   # optional
    page_delay_seconds: 0.3                                          # optional, default 0
    out: build/gleif_ra_sec.jsonl
```

<!-- arc:reference:end -->
