# Bound reports: authoring, checking and writing

A Protocol's report (`report.md` by default, or the relative path set under `report:` in `arcform.yaml`) is a bound Markdown document whose numbers, dates, ranked names, tables, charts and qualitative claims are tied to the Protocol's latest green run, database, charts and checks. Write it when the user wants a document, and at the end of a project.

`report_write` (`arc report write`) validates your Markdown before writing and saves it verbatim: arc appends no `## How this was derived`, `## Charts` or `## Run` sections. Every replacement keeps the previous version in the file's local history. `report_check` (`arc report check`) re-validates the saved report on disk against the latest run, database and charts whenever the Protocol re-runs or charts and prose change.

| Step | CLI | MCP |
| --- | --- | --- |
| Validate and write the bound report from stdin, `--file`, or `--prose` | `arc report write --dir <dir> < report.md` (or `--file <path>`, `--prose "<text>"`, `--target <name>`) | `report_write` with `prose`, `dir`, `target` |
| Check the bound report on disk | `arc report check --dir <dir>` (optional `--target <name>`) | `report_check` with `dir`, `target` |
| List the report's recorded versions, to find the id to restore | `arc history list --json --file report.md --dir <dir>` | `history_list` with `file`, `dir` |
| Roll the report back | `arc history restore <id> --file report.md --dir <dir>` | `history_restore` with `id`, `file`, `dir` |

When `arcform.yaml` sets `report: reports/brief.md` (any relative path inside the Protocol folder), both report verbs read and write that file instead of `report.md`, and `--file` / `file` in history commands takes that relative path. Pass `--target <name>` (CLI) or `target` (MCP), or set `ARC_TARGET`, to validate against a specific target's newest run and database.

Writing or checking a report never runs the Protocol and executes no SQL from the report: it inspects the latest green run's contract and reads materialised tables read-only. A Protocol that has not run cleanly yet, or whose `arcform.yaml` or SQL step files changed after the latest run started, is refused with nothing written. Empty input is also refused.

## Frontmatter

Reports start with an optional YAML frontmatter block between `---` lines:

```yaml
---
title: Monthly sales by category
subtitle: Year-to-date spend across five retail categories
provenance: true
---
```

- `title` and `subtitle`: optional document strings.
- `provenance`: optional boolean, defaulting to `true`. Set `provenance: false` to omit the run provenance section when rendered.
- Unknown keys emit a warning without blocking `report_write` or failing `report_check`.

Because arc appends no headings of its own, organise the body with whatever Markdown headings (`#`, `##`, ...) fit the reader.

## Value bindings

Bind every figure, date and ranked label inside `{{ ... }}` rather than typing numbers into prose:

| Binding | Reads from | Rules |
| --- | --- | --- |
| `{{ measures.<step>.<col> }}` | A `measure:` step in `arcform.yaml` | `<step>` must be a `measure:` step recorded in the latest green run |
| `{{ tables.<table>.<col> }}` | A materialised base table with 1 row | Fails if the table has 0 or more than 1 row |
| `{{ tables.<table>[0].<col> }}` | Row 0 of a materialised base table | Zero-based; use `[-1]` for the last row. Put a deterministic `ORDER BY` in the SQL step |
| `{{ tables.<table>[key="val"].<col> }}` | Unique row matching `key` | Accepts `"..."`, `'...'`, integers (`42`), or `true`/`false`; matches `DATE`/`TIMESTAMP` columns too. Must match 1 row |
| `{{ run.id }}` | Latest green run id | String |
| `{{ run.finished_date }}` | Latest green run finish date | Defaults to human `date` format when no pipe is given |
| `{{ run.finished_at }}` | Latest green run finish timestamp | RFC 3339 timestamp string |
| `{{ run.outcome }}` | Latest green run outcome | `"success"` on a green run |

Bindings read materialised base tables, never views (`CREATE OR REPLACE TABLE ...`, not `CREATE VIEW ...`). Inline code spans and fenced code blocks protect their contents as literal Markdown, so examples in code fences are not parsed as bindings.

## Format pipes and SQL `NULL` fallbacks

Append formatting pipes and null fallbacks with `|`:

- **Fixed decimals:** `| .1f`, `| ,.2f` (thousands commas), `| +.1f` (explicit `+` on non-zero values), `| +,.2f`.
- **Percentages:** `| .1%` or `| +.1%` multiplies a ratio by 100 and appends `%` (`0.382` renders as `38.2%`).
- **Percentage points:** `| .1pp` or `| +.1pp` formats a value already in percentage-point units and appends `%` (`2.4` with `| +.1pp` renders as `+2.4%`).
- **Integers:** `| int` formats whole numbers with thousands commas (`12,345`).
- **Dates and timestamps:** `| date` (`14 January 2026`), `| iso` (`2026-01-14`), `| year` (`2026`, from dates, timestamps, or integer/text years).
- **Null fallback:** `| default("...")` (or single quotes `'...'`) supplies text when a measure, table cell, or `run.finished_at` / `run.finished_date` is SQL `NULL` or unset. Without `| default("...")`, resolving SQL `NULL` fails validation. You may combine a format pipe and `default(...)` in either order, for example `{{ measures.summary.margin | +.1% | default("n/a") }}`.

## Inline tables

Embed a table slice with `{{ table(...) }}` on its own standalone paragraph (with blank lines around it):

```markdown
{{ table("spend_by_category", cols="category,total", limit=10) }}
```

- `cols`: optional comma-separated list of column names to project in order (defaults to all columns).
- `limit`: optional maximum rows (defaults to `50`; must be at least `1`).
- Putting `{{ table(...) }}` inline inside a sentence is refused as a parse error.

## Inline chart embeds

Place charts and dashboards directly where the prose discusses them using standard Markdown image syntax:

```markdown
![Dining led category spend in 2026](charts/spend_by_category.yaml)
```

- Paths must stay relative inside the Protocol folder under `charts/`, `dashboards/`, or legacy `panels/`, and end in `.yaml`.
- When alt text is omitted (`![](charts/spend_by_category.yaml)`), the report falls back to the chart or dashboard YAML's top-level `title:` (then the file stem) as its caption.
- `report_write` and `report_check` run `chart_check` on every embedded file against the chosen target's database; missing files or invalid table/column/chart references fail validation.

## Narrative guards

Wrap qualitative claims, assumptions or caveats that depend on a data-quality check in paired `<!-- guard: <check> -->` and `<!-- /guard -->` comments:

```markdown
<!-- guard: no_missing_dates, complete_months -->
Every month in the period contains complete order counts with no missing dates.
<!-- /guard -->
```

- Each name after `guard:` must be a `check:` step in `arcform.yaml` (separate multiple checks with commas). Guards may nest.
- Prefer `severity: warn` on checks backing report guards. A `severity: error` check stops the run before a report can resolve and draws a warning on the guard itself.
- If a `severity: warn` guard check returned rows (or did not run in the latest run), `report_write` still writes the file and returns warnings alongside `failed_guards`, while `arc report check` exits non-zero (`report_check` returns `ok: false`) so stale or unsupported prose is flagged.

## What goes in the prose

Keep the prose concise, in the user's words, and put no unbacked number in prose that could be bound to a `measure:` step or table:

1. **The answer**, in the opening sentence, with its bound figure and unit: `"{{ tables.spend_by_category[0].category }} led spend at {{ tables.spend_by_category[0].total | ,.2f }} across {{ measures.headline.order_count | int }} orders."`
2. **The caveats from profiling and guards** that bear on the answer: rows dropped and how many, validation failures, partial period coverage, or guarded data-quality conditions, stating what each does to the answer.
3. **What else was found**, briefly: secondary findings supported by bound tables or inline charts.
4. **Next steps**: the question the answer raises, data that would settle a caveat, or the next step to add.

## The PDF

Brightfield renders the bound report into a document and PDF with its embedded charts drawn from the Protocol's tables (`brightfield export-pdf <dir>` shipped in Brightfield v0.1.7; bound-report rendering with `charts/` and `dashboards/` embeds, `--allow-failed-guards` and *Export report as PDF* on the Publish tab require a Brightfield release newer than v0.1.9). Open the Protocol folder in Brightfield and choose *Export report as PDF* on the Publish tab, or run `brightfield export-pdf <dir>` from a shell (pass `--out <file>` to choose the output path). Headless `brightfield export-pdf` runs offline on the machine's GPU and exits non-zero when the latest run failed, steps changed after the latest run, a binding fails to resolve, or any guarded `check:` failed or did not run unless `--allow-failed-guards` is passed (which writes a PDF flagged with a page-1 warning notice and inline callouts). Do not make a PDF another way: a chart drawn by a separate tool is not the chart the Protocol holds.
