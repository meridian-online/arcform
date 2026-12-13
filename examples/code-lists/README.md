# code-lists

A complete, runnable ArcForm pipeline that publishes two **public-domain
reference code lists** — **NAICS 2022** (industry classification, US Census) and
**ICD-10-CM FY2025** (diagnosis codes, CMS) — as normalised, well-sized Parquet
in a [DuckLake](https://ducklake.select) catalogue.

Where [`brewtrend`](../brewtrend) is the *Practical* reference (small data, fast
iteration), `code-lists` is the *Governed* reference: every stage is gated. A
GREEN-list **licence gate** proves the sources are redistributable before any
data is transformed, a **finetype** quality gate proves the output columns before
anything is published, and a **self-validation** gate blocks publication on any
regression.

Every step is one of arc's own: operators, SQL and a check, with no shell
command. It exercises the governance-shaped parts of ArcForm end to end:

| Capability | Where |
|---|---|
| Fetch and unzip (`http_fetch`, `archive_extract`) | `fetch_naics`, `fetch_icd10cm`, `extract_icd10cm` |
| Preconditions (`modified_after`) | each fetch is cached 24h |
| Execution resilience (retry + backoff) | `defaults.retry` |
| Runtime parameter | `as_of`, read in the transforms via `getenv()` |
| **Check step that blocks before any load** | `licence_gate` (default-RED green-list) |
| SQL load → transform | `load` → `transform_*` |
| Parquet export (`parquet_export`) | `export_naics`, `export_icd10cm` |
| **Column quality gate (`finetype_validate`)** | `finetype_naics`, `finetype_icd10cm` |
| **Self-validation, block on regression** | `validate` (row deltas, RI, golden rows) |
| Per-table descriptors from one package | `describe` |
| **Lake publish (`ducklake_write`), live or local** | `publish` |
| Frictionless descriptor (SPDX + attribution + as_of) | `datapackage.json` |

## Run it

```sh
cd examples/code-lists
arc run
```

This fetches the two sources into `data/`, clears the licence gate, loads and
normalises each list, exports `dist/naics.parquet` + `dist/icd10cm.parquet`,
validates their columns with finetype, self-validates, and publishes both tables
into a DuckLake catalogue (see *Publishing* below).

Stamp a different snapshot vintage onto the `as_of` column:

```sh
arc run --param as_of=2026-01-01
```

Fetches are cached for 24h, and a step whose inputs have not changed is skipped,
so re-running soon after runs little more than the licence check and the publish,
which commits nothing. Force a full re-run with `arc run --force`.

## The normalised shape

Both lists are flattened to one shared contract — one row per code:

| column | type | meaning |
|---|---|---|
| `code` | string | the code (NAICS `31-33`; ICD-10-CM `S020XXA`) |
| `title` | string | official title / description |
| `level` | integer | 1 = top of the hierarchy … 5 = most specific |
| `parent` | string | parent `code`, or null for a root |
| `as_of` | date | snapshot date (the `as_of` param) |

`parent` always points at a real `code` (referential integrity is enforced by
construction and re-checked in `validate`), so each list is a self-contained tree.

## The gates

1. **Licence gate (`models/licence_gate.sql`)** is a `check:` step that runs
   *before any data is loaded*. It returns each source in `datapackage.json`
   whose `x-spdx-license` or `x-redistribution` is not on the green-list
   (`x-meridian-license-gate.green`), and any row it returns fails the run. The
   policy is **default-RED**: a missing value is returned too. Flip a
   `sources[].x-redistribution` to `"deny"` and re-run to watch it block, naming
   the source, before a single row is read.

2. **finetype quality gate (`finetype_validate`)** checks the columns of each
   Parquet against `schema/*.schema.json` with finetype's DuckDB extension. A
   column that breaks the contract fails the step and stops the pipeline before
   anything is published.

3. **Self-validation (`models/validate.sql`)** computes row-count deltas against
   a committed baseline, checks referential integrity and diffs a set of golden
   rows. Any regression calls DuckDB's `error()` and blocks the run.

## Publishing

The lake stores one descriptor per table, so `describe` (`models/describe.sql`)
writes `dist/naics.datapackage.json` and `dist/icd10cm.datapackage.json` from
`datapackage.json`, each with that table's resource alone. `publish`
(`ducklake_write`) then writes both tables, with their descriptors, into a
DuckLake catalogue as one snapshot. Each table is upserted on its primary key
(`code`), so an unchanged rebuild commits nothing.

Out of the box no credential is set, so the step publishes into a local lake at
`dist/lake/open.ducklake` and the run stays green. Query it directly:

```sh
duckdb -c "INSTALL ducklake; LOAD ducklake;
           ATTACH 'ducklake:dist/lake/open.ducklake' AS open (READ_ONLY);
           SELECT * FROM open.code_lists.naics WHERE level = 1 ORDER BY code;"
```

To publish to a bucket of your own, set `public_base` and `credential.bucket` in
`arcform.yaml` to it and export `CODE_LISTS_R2_ACCESS_KEY_ID`,
`CODE_LISTS_R2_SECRET_ACCESS_KEY` and `CODE_LISTS_R2_ACCOUNT_ID`. `arc run
--publish` makes a missing credential fail the run instead of publishing locally.

## Output

- `dist/naics.parquet`, `dist/icd10cm.parquet`: the normalised code lists (zstd,
  ~123k-row groups).
- `dist/naics.datapackage.json`, `dist/icd10cm.datapackage.json`: each table's
  descriptor, as the lake stores it.
- `dist/lake/`: the local lake, when no credential is set.
- `datapackage.json`: the [Frictionless Data Package](https://datapackage.org)
  descriptor: SPDX, attribution, and `as_of` per source, plus the green-list policy
  the licence gate reads. This descriptor *describes* the data; it is **not**
  the runnable artifact (`arc run` executes `arcform.yaml`).

## Requirements

- The `duckdb` CLI on your `PATH` (with the `excel` extension, autoloaded on first
  run, which needs network once).
- finetype's DuckDB extension, which `finetype_validate` installs from DuckDB's
  community repository on first use.
> **Building `arc` on macOS:** if the build fails with `ld: library 'duckdb' not
> found`, point the linker at Homebrew's copy:
> `LIBRARY_PATH=/opt/homebrew/lib cargo build`.
