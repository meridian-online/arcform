# reconcile

Looks up each value of a column in a reference service, over the [Reconciliation Service API](https://www.w3.org/community/reports/reconciliation/CG-FINAL-specs-0.2-20230410/), and writes the best match beside every row. Its code lives in arc itself (`src/operator/reconcile.rs`).

**The column's values are sent to the service.** Leave out a column whose values must not go there.

## What it writes

`output` holds every column of `input`, then:

| Column | Holds |
|---|---|
| `match_status` | `matched`, `review` or `none`; NULL for a NULL or blank value, which is not sent |
| `match_id`, `match_name`, `match_score` | The best candidate, whatever its status |

A value is `matched` when its best candidate scores `threshold` or more and no other candidate ties with it. The one exception to the tie rule is when the service itself marks exactly one of the tied candidates as the match: that candidate is then the best, and the value is `matched` if it scores `threshold` or more. Any other value with candidates is for `review`. With `candidates`, a second table holds the best `limit` candidates for each value, ranked, for that review.

## How it asks

- Each distinct value is sent once, `batch_size` to a request.
- A busy service (429 or a server error) is asked again up to three more times, waiting as long as it says to. Any other refusal fails the step and leaves the last run's tables in place.
- A redirect fails the step and names the address it points to. Put that address in `service` if it is the one you want.

<!-- arc:reference:start -->

## Reference

<!-- Generated from arc's operator catalogue (src/operator.rs). Edit it there, then run `ARC_UPDATE_READMES=1 cargo test --lib operator::reference`. -->

Matches a column's values to entities held by a reference service, keeping the best match, its score and whether it needs review.

### What it wraps

- [Reconciliation Service API](https://www.w3.org/community/reports/reconciliation/CG-FINAL-specs-0.2-20230410/): The interface each batch of values is sent to, which OpenRefine, Wikidata and other services share.
- [DuckDB](https://duckdb.org): Reads the source table and writes it with the new columns inside a single transaction.

### Reads

| Key | Names | Required | Description |
|---|---|---|---|
| `input` | table | yes | The table or view in the pipeline's database holding the values to match. |
| `column` | column of `input` | yes | The column of `input` whose values are matched. |

### Writes

| Key | Names | Required | Description |
|---|---|---|---|
| `output` | table | yes | The table written in the pipeline's database: every column of `input`, then the best match's id, name and score, and its status: `matched`, `review` or `none`. |
| `candidates` | table | no | The table the best `limit` candidates for each value are written to, ranked. |

### Parameters

| Key | Type | Required | Default | Description |
|---|---|---|---|---|
| `batch_size` | integer | no | `10` | Values sent in one request. Lower it for a service that refuses large batches. |
| `headers` | mapping | no | none | Extra non-secret request headers (a default User-Agent is set unless overridden). Literal Authorization and Cookie headers are refused; use `headers_env` instead. |
| `headers_env` | mapping | no | none | Secret-backed request headers, for a service that needs a key. Each value is an environment-variable name (`[A-Za-z_][A-Za-z0-9_]*`) or `{ env, prefix?, suffix? }`. |
| `limit` | integer | no | `5` | Most candidates kept for each value. At least two are asked for, so that a tie for the best is seen. |
| `prefix` | string | no | `match_` | Text put before the columns `status`, `id`, `name` and `score`. A name already in `input` is refused. |
| `service` | string | yes | none | Address of a service that answers the reconciliation API, such as `https://wikidata-reconciliation.wmcloud.org/en/api`. It receives the column's values. A redirect is refused, not followed. |
| `threshold` | number | yes | none | Lowest score at which the best candidate counts as `matched`. Each service sets its own scale, often 0 to 100, so this has no default. |
| `type` | string | no | none | Optional id of the entity type to limit candidates to, as the service names it (`Q43229` is an organisation in Wikidata). |

### Example step

```yaml
- name: match_banks
  op: reconcile@1
  with:
    input: banks
    output: banks_matched
    candidates: bank_candidates
    column: bank_name
    service: https://wikidata-reconciliation.wmcloud.org/en/api
    type: Q43229
    threshold: 90
```

<!-- arc:reference:end -->
