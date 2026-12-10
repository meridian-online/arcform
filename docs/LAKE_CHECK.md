# The lake check

`arc lake check` reads a published lake as a reader holding its addresses reads it, and reports where the lake contradicts itself and where a repository disagrees with it. `arc lake row-counts` rewrites a README catalogue's row counts from the lake. Both need no credential.

```sh
arc lake check --catalog ducklake:https://lake.example/catalog/open.ducklake \
  --protocols datasets --readme README.md \
  --json lake-check.json --alert lake-alert.md --report lake-report.md
arc lake row-counts --catalog https://lake.example/catalog/open.ducklake --readme README.md --write
```

## What it reads

The catalogue's `meta.descriptors` names every table and its readable copy, and each snapshot's commit info names the run log of the run that published it, as `arc lake descriptor` reads them. Every table's readable copy is downloaded once, into a scratch folder removed when the check ends, as `<path>?v=<a nonce for this check>` (joined with `&` when the path already has a query string), following no redirect, so no cache in front of the lake can answer from an earlier request. The lake is then asked which publish accounts for a copy of the length read, so the plain address is never read. A copy the lake cannot place counts as unread. Every check of that table then reads the downloaded file, and a foreign key into a table whose copy was not read is a crash, not drift.

`--protocols DIR` (repeatable) ties each table to the Protocol whose `ducklake_write` step publishes it, and names the address a table not yet in the lake will be published at. `--readme` names the README whose Markdown tables with a `rows` column state each table's size.

## The checks

| check | what it holds | a finding is |
|---|---|---|
| `verify` | the copy's length and SHA-256 against the publish that served it; a copy no publish accounts for, or one not served | drift |
| `footer` | one `datapackage.json` entry in the footer, a JSON object with no `bytes` or `hash` of its own, equal to the stored descriptor apart from each resource's `bytes` and `hash` and the package's `created` (prose differences included) | drift |
| `data` | the stored descriptor against the rows: fields, types, constraints, primary key and foreign keys, by the rules `datapackage_describe` holds a descriptor to its data, a foreign key into another table read from that table's copy | drift |
| `engine` | the DuckDB version in the footer's `created_by` against the DuckDB the publishing run wrote with: a `stamp_descriptor` script's `duckdb==` pin, or, for a `parquet_export` that stamped a descriptor, the DuckDB the run log says arc links | drift; with no pin on record, held to the Protocol's `engine_version` at HEAD, named in the notes, and sorted by when its `arcform.yaml` changed |
| `row_counts` | each README row's stated count against the rows of the copy it links, read at the precision it is written to (`10,415` exactly, `3.38M` half-up to two places); a row linking no served copy; a published table no row links | sorted by git |

A check that could not be made for a table (an address unreachable or redirected, a download cut short, a footer DuckDB cannot read) is a finding with `crash: true`, sorted as drift, so nothing reads as a pass.

## How findings are sorted

- **Drift**: the lake contradicts itself, whatever the repository did since, or a check could not be made. A reader of the lake can see each one. Any drift fails the check (exit 1).
- **Main disagrees**: a finding against a repository file that has not changed in git since the table was published, such as a row count a republish moved past its rounding, or a finding about the repository alone (a README row naming an address nobody publishes). Fixed in the repository in a batch.
- **Awaiting publish**: the same comparison when the file changed in git after the table's publish, or the table is not published yet: the gap between a merge and its publish.

A finding is dated by its own lines where it has them: a README row by the last commit that touched that line (`git log -L`), and a published table with no row by the last commit whose changed lines name its object (`git log -G`), which is its row's removal. A README that differs from HEAD, or a line git cannot follow, is dated by the whole file. Dating needs a full git checkout; a shallow one is refused (exit 2).

## Outputs

- Standard output: a summary table of each check's status (0 clean, 1 findings, 2 a crash), the notes, and every finding by kind. It is also appended to `$GITHUB_STEP_SUMMARY` when that is set.
- `--json`: `{checks, drift, main_disagrees, awaiting_publish, notes}`, each finding `{check, detail, tables, inputs, crash, kind, published_at, last_change_at}`.
- `--alert`: the drift, as the body of an alert issue. `--report`: the other two kinds, as the body of a weekly report, quoting the `arc lake row-counts --write` command when a row count is in main disagrees. Each is cut to fit a GitHub issue.

Exit codes: 0 no drift, 1 drift, 2 the check could not run (a catalogue that cannot be read or stores nothing, no git history, a README with no `rows` table or a malformed row).

`arc lake row-counts` counts each README row as agreeing, stale, unreadable or linking no served copy (a table not published yet), and says each count. A stale or unreadable figure exits 1 without `--write`; with it, a stale figure is rewritten in the form it was written, every other byte kept, and an unreadable one still exits 1. A row linking no served copy is reported and does not fail. A table whose copy cannot be read exits 2, so no count is written from a lake it could not read whole.

## Not here yet

The checks a Protocol runs before it publishes (Frictionless, licence rules, label agreement, the code-list contract, declared joins, the constraint ratchet against committed overrides) are `check:` steps and operators in each Protocol. Running them against the served tables needs a rule for which of a Protocol's steps such a run keeps and how their findings sort; that is open work.
