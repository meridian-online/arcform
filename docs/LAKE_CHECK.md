# The lake check

`arc lake check` reads a published lake as a reader holding its addresses reads it, and reports where the lake contradicts itself and where a repository disagrees with it. `arc lake row-counts` rewrites a README catalogue's row counts from the lake. `arc lake edge-check` confirms after a live publish that the edge cache hands over to origin's bytes and that origin sends a short `Cache-Control` `max-age` on stable addresses. None needs a credential.

```sh
arc lake check --catalog ducklake:https://lake.example/catalog/open.ducklake \
  --protocols datasets --readme README.md \
  --json lake-check.json --alert lake-alert.md --report lake-report.md
arc lake row-counts --catalog https://lake.example/catalog/open.ducklake --readme README.md --write
arc lake edge-check --lake https://lake.example/ --reference-index fda/ndc
```

## What it reads

The catalogue's `meta.descriptors` names every table and its readable copy, and each snapshot's commit info names the run log of the run that published it, as `arc lake descriptor` reads them.

Every table's readable copy is downloaded once into a scratch folder removed when the check ends, as `<path>?v=<nonce>` (joined with `&` when the path already has a query string), following no redirect so no cache in front of the lake can answer from an earlier request. The lake is then asked which publish accounts for a copy of the length read, so the plain address is never read. A copy the lake cannot place counts as unread. Every check of that table then reads the downloaded file, and a foreign key into a table whose copy was not read is a crash, not drift.

`--protocols DIR` (repeatable) ties each table to the Protocol whose `ducklake_write` step publishes it, and names the address a table not yet in the lake will be published at. `--readme` names the README whose Markdown tables with a `rows` column state each table's size.

## The checks

| check | what it holds | a finding is |
|---|---|---|
| `verify` | the copy's length and SHA-256 against the publish that served it; a copy no publish accounts for, or one not served | drift |
| `footer` | one `datapackage.json` entry in the footer, a JSON object with no `bytes` or `hash` of its own, equal to the stored descriptor apart from each resource's `bytes` and `hash` and the package's `created` (prose differences included) | drift |
| `data` | the stored descriptor against the rows: fields, types, constraints, primary key and foreign keys, by the rules `datapackage_describe` holds a descriptor to its data, a foreign key into another table read from that table's copy | drift |
| `engine` | the DuckDB version in the footer's `created_by` against the DuckDB the publishing run wrote with: a `stamp_descriptor` script's `duckdb==` pin, or, for a `parquet_export` that stamped a descriptor, the DuckDB the run log says arc links | drift; with no pin on record, held to the Protocol's `engine_version` at HEAD, named in the notes, and sorted by when its `arcform.yaml` changed |
| `row_counts` | each README row's stated count against the rows of the copy it links, read at the precision it is written to (`10,415` exactly, `3.38M` half-up to two places); a row linking no served copy; a published table no row links | sorted by git |
| `protocol_checks` | with `--protocols`, the checks each Protocol runs before it publishes, run again on the tables served (see below) | sorted by git; drift when it reads only served tables and its own folder |

A check that could not be made for a table (an address unreachable or redirected, a download cut short, a footer DuckDB cannot read) is a finding with `crash: true`, sorted as drift, so nothing reads as a pass.

## A Protocol's own checks

A Protocol checks what it publishes before it publishes it: `check:` steps, `frictionless_validate` and the rest. With `--protocols`, the lake check runs those steps again on what the lake serves. arc carries none of their rules.

Each Protocol that publishes a table the lake serves runs once, as `arc run` in a hidden copy beside its folder that is removed afterwards, as `arc test` runs one. In the copy:

- **Placed**: each served copy at the `from:` its `ducklake_write` step reads, and the lake's full descriptor at the `descriptor:`. A file a `lake_descriptor` step would write is placed too, from the lake being checked. So is the file an `http_fetch` step would write, when its `url` is the readable copy of another table of that lake (with or without a query string such as `?v=<hash>`): the copy already downloaded goes at the step's `out`. A fetch of a table the Protocol itself publishes is not placed, because the copy served before the publish is gone, and neither is one whose `sha256` pin the served copy does not match.
- **Left out**: the steps that wrote those files, every publishing step, and every step after the last one. Nothing is fetched or published, and no `notify:`, `on_success`, `on_failure` or `on_exit` runs. `on_init` does.
- **Run**: every step downstream of a placed file, with the steps those need. A step reading only another table's copy is not downstream of what this Protocol publishes. A step whose needs lead back to any other fetch does not run. Neither does one needing a remote connection, a `command:`, `uv`, `bun` or `uvr` step that reads no served file (it may be the fetch), a `run_protocol` step whose child runs such a script, a file under `build/` that no step before the publish makes, `measure_history`, which a copy has none of, or `measures` without naming one taken there (`<step>.<column>`, or `table:<table>.row_count` of a table made there). A step whose SQL makes something arc does not follow, such as a macro, always runs unless it needs a fetch.

A check runs only if it reads the published file. One that reads a staged export, such as `build/stage/<table>.parquet`, leads back to the fetch: point it at the file the publishing step reads and the lake check runs it. A Protocol's parameters take the values its publishing run's log records. The notes name, for each Protocol, how many steps ran and every check that did not, with why, so a check that did not run is not taken for a pass.

Every check runs whatever the others find. A check returning rows is a finding quoting its `risk:` and its first rows; a `severity: warn` check's rows are a note. `frictionless_validate` and `finetype_validate` refusing a table are findings. Any other step that fails, or a check whose query does not run, is a crash: the steps depending on it are left out, and the rest run again without it. A constraint curated in an overrides file is held by the describe step, which reads the staged export, so the lake check does not hold it.

## How findings are sorted

- **Drift**: the lake contradicts itself, whatever the repository did since, or a check could not be made. A reader of the lake can see each one. Any drift fails the check (exit 1).
- **Main disagrees**: a finding against a repository file that has not changed in git since the table was published, such as a row count a republish moved past its rounding, or a finding about the repository alone (a README row naming an address nobody publishes). Fixed in the repository in a batch.
- **Awaiting publish**: the same comparison when the file changed in git after the table's publish, or the table is not published yet: the gap between a merge and its publish.

A Protocol's check that finds something is awaiting publish when a repository file it reads (itself or through the steps before it) changed in git after the publish. The SQL, the `script:` of a `uv`, `bun` or `uvr` step, or the child Protocol of the check and of those steps counts (a script a `command:` runs counts only when the step's `depends_on:` names it), as do the lines of `arcform.yaml` that define them, but not the rest of that file. A step whose SQL makes a macro, a schema or the like counts for every check after it, since arc cannot tell which use it.

Otherwise the finding is drift when it reads only tables the lake serves (its Protocol's own tables and other tables' readable copies) and files in its Protocol's folder, and main disagrees when it reads a shared input: a file outside that folder, such as a list of reasons, rejections or notices, or the descriptors of other tables. A contract's SQL outside the folder dates a finding and is not a shared input.

A finding is dated by its own lines where it has them: a README row by the last commit that touched that line (`git log -L`), and a published table with no row by the last commit whose changed lines name its object (`git log -G`), which is its row's removal. A README that differs from HEAD, or a line git cannot follow, is dated by the whole file. Dating needs a full git checkout; a shallow one is refused (exit 2).

## Outputs

| Output | What it writes |
|---|---|
| Standard output | Summary table of each check's status (`0` clean, `1` findings, `2` crash), the notes, and every finding by kind. Also appended to `$GITHUB_STEP_SUMMARY` when set. |
| `--json <file>` | `{checks, drift, main_disagrees, awaiting_publish, notes}`, each finding `{check, detail, tables, inputs, crash, kind, published_at, last_change_at}`. |
| `--alert <file>` | Drift findings formatted as the body of an alert issue, truncated to fit a GitHub issue. |
| `--report <file>` | `main_disagrees` and `awaiting_publish` findings formatted as a weekly report, quoting `arc lake row-counts --write` when a row count is in `main_disagrees`, truncated to fit a GitHub issue. |

### Exit codes

| Code | `arc lake check` | `arc lake row-counts` |
|---|---|---|
| `0` | No drift found. | All linked rows agree (or stale figures were rewritten with `--write`), and every linked copy was readable. Rows linking no served copy do not fail. |
| `1` | One or more drift findings. | One or more stale figures (without `--write`), or an unreadable figure (even with `--write`). |
| `2` | The check could not run (unreadable or empty catalogue, no git history, or a README that cannot be read, has no `rows` table or has a malformed row). | The command could not run (unreadable or empty catalogue, a README that cannot be read, has no `rows` table or has a malformed row, or a table's readable copy could not be read, so no count is written from an incomplete lake). |

`arc lake row-counts` counts each README row as agreeing, stale, unreadable or linking no served copy (a table not published yet), and prints each count. With `--write`, each stale figure is rewritten in the form it was written with every other byte kept.

## Edge cache handover

`arc lake edge-check` checks after a publish that the edge cache serves origin's ETag at each stable address (readable Parquet copies, `catalog/open.ducklake`, and with `--reference-index`, `catalog/reference-index.json.gz`), and refuses any stable address whose origin sends no `Cache-Control` `max-age`, a `max-age` above `--max-age` (default 60 s), or an `s-maxage` above `--max-age`.

For each address it sends two ranged GETs (`Range: bytes=0-1023`), following no redirect: one with a one-off `edge-check=<hex>` query parameter to reach origin, and one at the plain address. It polls in parallel until every edge ETag matches origin's or `--within` seconds pass (default 120 s, polled every `--interval` 10 s, `--timeout` 30 s per request). Content-addressed objects whose file stem ends with at least 16 lowercase hex digits (alone or after `-`) are never overwritten in place and are exempt from the `max-age` rule.

Positional arguments accept `<namespace>/<name>` dataset addresses (resolved under `--lake` to `<namespace>/<name>.parquet` alongside the catalogue, with no DuckDB dependency) or `http(s)` URLs (checked on their own). With no positional arguments it downloads origin's copy of the catalogue (`--catalog`, or `<lake>/catalog/open.ducklake`, with a cache-busting query parameter and following no redirect), reads every table's readable-copy URL from its `meta.descriptors`, and checks them alongside the catalogue. Exits 0 when every address hands over and passes `Cache-Control`, 1 when an address stays behind or fails `Cache-Control`, and 2 on a request, redirect, catalogue or argument error.
