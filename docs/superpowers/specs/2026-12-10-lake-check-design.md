# arc checks a published lake against itself

## Goal

A lake's owner checks what their lake serves with arc alone, in place of a weekly script that reads the lake as a reader would. `arc lake check` reads a DuckLake catalogue, downloads every table's readable copy once, holds each to what the lake says of it, and sorts every finding into three kinds:

- **drift**: the lake contradicts itself, which fails the check (exit 1);
- **main disagrees**: a finding against a repository input that has not changed in git since the table was published;
- **awaiting publish**: the same comparison with the input changed in git after the table's publish, or a table not published yet.

`arc lake row-counts` rewrites a README catalogue's row counts from the counted rows, the fix the report quotes for a row count that main disagrees on.

## The checks this branch builds

For each table the catalogue stores a descriptor for, one download of its readable copy (read as `<path>?v=<first 16 hex of the declared hash>`, so a CDN's cached copy is passed by), then:

1. **verify**: the downloaded bytes' length and SHA-256 against the `bytes` and `hash` the lake's publication declares (as `arc lake descriptor` completes them). A copy no publication accounts for, or one not served, is drift too.
2. **footer**: the copy's footer carries exactly one `datapackage.json` entry, a JSON object, equal to the stored descriptor apart from each resource's `bytes` and `hash` and the package's `created`. Any other difference is drift.
3. **data**: the stored descriptor held to the downloaded rows by the same rules the describe step holds a descriptor to its data (fields, types, constraints, primary key, foreign keys), a foreign key into another table read from that table's downloaded copy. Each disagreement is drift.
4. **engine**: the footer's `created_by` DuckDB version against the DuckDB the Run that published it wrote with, read from that Run's published run log: the `duckdb==` pin of a step that ran a `stamp_descriptor` script, or, for a `parquet_export` that stamped a descriptor, the DuckDB the record says arc links. A mismatch is drift. A table whose run log is missing, unreadable or names no pin is held to its Protocol's `engine_version` at HEAD instead, sorted by when that `arcform.yaml` last changed, and named in the notes.
5. **row counts** (with `--readme`): each row of every Markdown table in the README with a `rows` column links a readable copy; the stated figure is held to the copy's row count at the precision it is written to (`10,415` exactly, `3.38M` rounded half-up to two places). A figure arc cannot read is a finding. A row linking a copy no table serves is awaiting publish when a Protocol publishes that address, else main disagrees. A published table no row links is a finding. Each is dated by the README line it is about (`git log -L`), and a missing row by the last commit whose changed lines name its object (`git log -G`).

Protocols are found under `--protocols DIR`: each `arcform.yaml` whose `ducklake_write@1` steps publish a table names that table's Protocol folder and its readable copy's address. A finding with no table (a README row naming nothing anyone publishes) is main disagrees, as no publish can close it.

## Outputs

- `--json FILE`: `{checks, drift, main_disagrees, awaiting_publish, notes}`, each finding `{check, detail, tables, inputs, published_at, last_change_at, kind, crash}`. The three list names and `crash` match what open-analytics' workflow reads today, so its issue wiring keeps working.
- `--alert FILE` and `--report FILE`: the alert issue body (drift) and the weekly report body (the other two kinds, with the `arc lake row-counts` fix quoted when a row count is in main disagrees), each capped to fit a GitHub issue.
- A summary on standard output, appended to `$GITHUB_STEP_SUMMARY` when set.
- Exit 0 with no drift, 1 with drift, 2 when the check cannot run (no catalogue, no git history, a shallow checkout, a README with no `rows` table).

A check that could not be made for a table (a download cut short, an unreachable address) is recorded as a finding with `crash: true`, sorted as drift, so nothing reads as a pass.

## Non-goals, and what follows in a child issue

- **The Protocols' own pre-publish checks against the served tables** (Frictionless through its operator, the licence rules, label agreement, the code-list contract, declared joins, the constraint ratchet against committed overrides). Those are `check:` steps and operators in each Protocol, so arc reaches them by running a Protocol's check steps over the served tables. Which steps such a run keeps, and how each of their findings is sorted, is a rule for Hugh to settle; it is entered as a child issue of this one, flagged for him, and this branch leaves it out.
- Retiring open-analytics' scripts and rewiring its workflow: the open-analytics issue that waits on this one.
- Checking the hosting (range reads, headers, cache lifetimes): infra's monitor.

## Calls made on Hugh's behalf

- **Size stepped up** from a small change to a project: the script this replaces is about 1,000 lines over seven checks and git-dated sorting.
- **The split above.** This branch builds the checks only a published lake has, the sorting and the row-count rewrite; the Protocol-check replay follows in the child issue, since its rule changes what gets built.
- **Command names**: `arc lake check` and `arc lake row-counts` (not `catalogue`, which in `arc lake` already names the DuckLake catalogue).
- **Edge bypass always on**: every object is read as `<path>?v=<hash16>`; a lake check wants the origin, and a query string is harmless where no cache sits in front.
- **Prose-only footer differences are drift**, as the script being replaced sorts them, rather than a fourth "pending" kind.
- **The data check reuses the describe step's descriptor rules.** The ruling asks an auditor to keep a code path apart from the writer's; here the writer is `parquet_export` and `ducklake_write`, and the rules are the same rules a Protocol holds before publish, which the ruling asks the lake check to run against the served tables.
