# brewtrend

A complete, runnable ArcForm pipeline that ranks **trending Homebrew packages** —
the everyday "what are people installing lately?" signal. It's the reference
example for the **Practical** pillar: small data, fast iteration, local-first.

It exercises most of ArcForm in one realistic workflow:

| Capability | Where |
|---|---|
| Operator steps | the six `fetch_*` steps (`http_fetch`) |
| Preconditions (`modified_after`) | each fetch is cached 24h |
| Step descriptions | every step says what it does and why |
| Execution resilience (retry + backoff) | `defaults.retry` |
| Runtime parameters | `trend_threshold`, read in `trending.sql` via `getenv()` |
| SQL steps + dependencies | `load` → `trending` → `rank` |
| Asset lineage | each fetch writes its file; `load` declares `depends_on` on all six |
| Export | `rank` writes `data/ranking.parquet` |

## Run it

```sh
cd examples/brewtrend
arc run
```

This fetches Homebrew's catalogue + analytics into `data/`, loads them into DuckDB
(`trends.db`), computes the trend ranking and exports `data/ranking.parquet`.
Every step is one of arc's own: `http_fetch` operators and SQL, with no shell
command. Look at the top 20 with:

```sh
duckdb trends.db -markdown -c "SELECT rank, category, name, installs_30d, ROUND(trend_index, 3) AS trend FROM ranking ORDER BY rank LIMIT 20"
```

Each package installed at least `trend_threshold` times (default 300) in the
last 30 days, and in the 60 days before them, gets a trend index: its mean daily installs over those 30 days
divided by its mean daily installs over the 60 days before them. Above 1 means
installs are rising, below 1 falling. The ranking favours packages that are both
rising and installed often. Raise the bar for what counts as "trending":

```sh
arc run --param trend_threshold=1000
```

Fetches are cached for 24h — re-running soon after skips the downloads and just
recomputes. Force everything to re-run with `arc run --force`.

## Output

- `data/ranking.parquet` — the ranked table, the pipeline's portable artifact.
- `datapackage.json` — a [Frictionless Data Package](https://datapackage.org)
  descriptor for that output: field names, types, and provenance. Per decision
  0017, this *describes* the data; it is **not** the runnable artifact (`arc run`
  executes `arcform.yaml`).

## Schedule it (local-then-schedule)

The same manifest that runs locally can run on a cron — e.g. refresh the ranking
every morning:

```cron
0 7 * * *  cd /path/to/examples/brewtrend && arc run >> brewtrend.log 2>&1
```

## `trending.sql`'s lineage

`trending.sql` opens with `SET VARIABLE trend_threshold = CAST(getenv(…) AS
INTEGER);` and later pivots `install_counts` on `days`. ArcForm reads a
DuckDB step from DuckDB's own parse, which takes both forms, so a run
prints no `could not parse` warning for this file, and `categories`,
`installs`, `measures` and `all_packages` show up in the asset graph with
their real `produces`/`depends_on` wiring — not as one opaque step.

## Requirements

- The `duckdb` CLI on your `PATH` (the SQL engine; ArcForm delegates to it).
- Network access for the fetch steps, which download with arc's own `http_fetch` operator (no `curl` needed).

> **Building `arc` on macOS:** if the build fails with `ld: library 'duckdb' not
> found`, point the linker at Homebrew's copy:
> `LIBRARY_PATH=/opt/homebrew/lib cargo build`.
