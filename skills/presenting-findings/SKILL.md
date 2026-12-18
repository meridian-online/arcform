---
name: presenting-findings
description: "Use once a run is clean and every table holds the rows you expect, to hand the user the answer: whenever they want a chart, a summary, a write-up or a report of an analysis done in a Protocol. Writes each chart as a Mosaic spec holding one plot, in a YAML file under charts/ in the Protocol folder, reading a table the Protocol makes, in a chart kind Brightfield draws, and acts on any warning the chart check returns. States the answer, the quality caveats from profiling and the next steps; guides the user to open the Protocol folder in Brightfield to see the charts and how the answer was derived; writes a bound report (report.md) with live bindings, charts and narrative guards when they want a document, and checks it with report_check. Do not use it to draw a chart with another tool, or to present a number no measure or table in the Protocol holds."
metadata:
  arc_version: "0.3.0"
---

# Presenting findings

If no Protocol has been scoped, profiled and built yet for this question, load `using-arcform` and `scoping-an-analysis` first rather than starting here or writing an ad-hoc script outside the Protocol.

Present hands the user three things: the answer, how it was derived, and what else was found. The charts go into the Protocol as chart files Brightfield opens, the answer goes in the chat (and in `report.md`, or the path `report:` in `arcform.yaml` names, when they want a document), and the Protocol folder itself is the deliverable.

Every number you present comes from a `measure:` step or table the Protocol makes, and every chart reads a table it makes. If the answer needs a figure no step holds, go back and record the step that makes it; do not work it out in the chat.

Load `references/charts.md` before writing a chart: the chart kinds Brightfield draws, one example of each, and where Brightfield departs from Mosaic. Load `references/report.md` when the user wants a report.

## 1. Chart from the tables the Protocol makes

arc draws no chart. You write each one as a Mosaic spec holding one plot, and arc saves it to `charts/<name>.yaml`, keeps it in history, and checks the names in it. To show several charts together, write a dashboard to `dashboards/<name>.yaml` that names them (`references/charts.md`, "Charts on a dashboard").

| Step | CLI | MCP |
| --- | --- | --- |
| See a table's columns and types before charting it | `arc table describe <table> --dir <dir>` | `table_describe` with `table`, `dir` |
| Write a chart | `arc protocol write-file charts/<name>.yaml --dir <dir> < chart.yaml` | `protocol_write_file` with `path`, `content`, `dir` |
| Write a dashboard that arranges charts | `arc protocol write-file dashboards/<name>.yaml --dir <dir> < dashboard.yaml` | `protocol_write_file` with `path`, `content`, `dir` |
| Check every chart and dashboard against what the Protocol makes | `arc chart check --dir <dir>` | `chart_check` with `dir` |
| List a chart's recorded versions, to find the id to restore | `arc history list --json --file charts/<name>.yaml --dir <dir>` | `history_list` with `file`, `dir` |
| Roll a chart back | `arc history restore <id> --file charts/<name>.yaml --dir <dir>` | `history_restore` with `id`, `file`, `dir` |
| Move the files of an older Protocol's `panels/` folder to `dashboards/` | `arc chart move-panels --dir <dir>` | `chart_move_panels` with `dir` |

- **One question per chart.** Chart the aggregated table the answer reads, not the raw one: then the number on the chart is the number in the table, and the report can show where it came from.
- **Choose the kind from `references/charts.md`**: a distribution, two measures, a map, counts over time, a grid of two categories, or ranked bars. Brightfield builds and tests those six.
- **Eight series at most in colour.** Brightfield's palette has eight colours and repeats them past eight. When a chart would have more, highlight the one to three series the answer is about and draw the rest in grey, fold the tail into `Other` in a step, or split the series across charts: `references/charts.md`, "Past eight series", says which and how.
- **Give every chart a `title`** saying what it shows. When a bound report embeds a chart with empty alt text (`![](charts/<name>.yaml)`), it falls back to `title` as the caption.
- **Name the file for what it shows** (`charts/spend_by_category.yaml`), in lowercase with underscores. A dashboard names a chart by this name, without `.yaml`.

## 2. Act on every warning

`protocol_write_file` checks a chart or dashboard as it writes it and returns `warnings` (from a shell, `warning:` lines) for each mark that reads a table or a column the Protocol does not make. The file is still written. **Do not leave a warning standing**: a chart that names a missing table or column opens in Brightfield as an empty or broken chart.

Fix it in one of two ways, then write the chart again:

- the chart is wrong (a misspelt column, the raw table's name instead of the aggregate's): correct the name, from `table_describe`;
- the Protocol is missing the table: back to `building-and-checking-a-protocol` to record the step that makes it, and run.

Before presenting, run `chart_check` (`arc chart check`) over every chart and dashboard. From a shell it prints one line per finding and exits 1 when there is any; over MCP it returns `clean` and each file's `findings`. Present only when it is clean. If it notes files under `panels/`, the Protocol was written before `charts/` and `dashboards/`: they are read as dashboards, and `chart_move_panels` (`arc chart move-panels`) moves them to `dashboards/`, leaving `panels/` free for the Panel, a dashboard that ends in an action. Move them only when the user's Brightfield is newer than v0.1.9: earlier releases draw only `panels/`.

Write the chart after the Protocol has run. Before the first run there is no database, so the check knows only the tables the steps will make and cannot check a single column. Three things it does not check at all: an object channel (`{ sum: amount }`, `{ bin: amount }`), a `data:` written as a bare string, and a three-part `catalog.schema.table` name. Check those against `table_describe` yourself.

Here the fixture gains an aggregate step, runs, and a bar chart of its two columns is written as bare strings, so the check really reads them; it finds nothing:

```sh arc-example
arc sql record "SELECT category, sum(amount) AS total FROM sales GROUP BY category" --name spend_by_category --description "Total spend in each category"
arc run
arc protocol write-file charts/spend_by_category.yaml <<'YAML'
title: Spend by category
plot:
  - mark: barX
    data: { from: spend_by_category }
    x: total
    y: category
    sort: { y: -x }
yLabel: category
marginLeft: 90
YAML
arc chart check
```

```text expect
wrote charts/spend_by_category.yaml as a chart
```

## 3. State the answer

Say it in the chat, in this order, before anything else:

1. **The answer**, in one sentence, with its number and its unit, in the user's words.
2. **How it was derived**, in a line or two: the tables it reads and the steps that matter (a filter that dropped rows, a join). The detail is in the Protocol.
3. **The caveats from profiling** that bear on it: rows dropped and how many, columns that failed validation, a source that covers only part of the period. Say what each does to the answer.
4. **What else was found**, and **the next steps**: the question the answer raises, the data that would settle a caveat. Offer at least one outright in the chat reply itself (even when `report.md` also lists next steps), as something the user could do next and what it would tell them; opening, re-running or sharing the Protocol is not a next step.

Every size stops for the user here; for a quick look it is the only checkpoint. A quick look skips the report, but still gets at least one checked chart under `charts/` (write it via `protocol_write_file` and check it via `chart_check`, do not merely offer to make one; skip a chart only when the answer is a single scalar with nothing to plot or compare), a concrete analytical next step in the reply, an explicit pointer to Brightfield and the handover of the folder.

## 4. Guide them to Brightfield

The guided route ends in Brightfield. Always name Brightfield explicitly in the final reply: tell the user to open the Protocol folder in Brightfield, which draws the charts and dashboards against the Protocol's tables and shows the steps that made them, so they can see how the answer was derived and explore from there. Name the charts and dashboards you wrote.

For someone who will not open Brightfield, offer the report.

## 5. Write the report, when they want a document

| Step | CLI | MCP |
| --- | --- | --- |
| Validate and write the bound report (`report.md`, or `report:` in `arcform.yaml`) | `arc report write --dir <dir> < report.md` (or `--file <path>`, `--prose "<text>"`, `--target <name>`) | `report_write` with `prose`, `dir`, `target` |
| Validate the saved report against the latest run, database and charts | `arc report check --dir <dir>` (optional `--target <name>`) | `report_check` with `dir`, `target` |

Write the report as Protocol-bound Markdown. `report_write` (`arc report write`) validates your Markdown against the Protocol's latest green run, database, charts and checks, writes it verbatim to `report.md` (or the relative path set under `report:` in `arcform.yaml`), and keeps replaced versions in local history. It appends no static sections (`## How this was derived`, `## Charts` and `## Run` are not added).

Bind every number, date and ranked name to the Protocol rather than hard-coding figures in prose, place charts inline beside the prose, and wrap claims that depend on data-quality rules in narrative guards:

- **Optional YAML frontmatter:** `title`, `subtitle` and `provenance` (defaults to `true`).
- **Live value bindings (`{{ ... }}`):** `{{ measures.<step>.<col> }}` for `measure:` steps; `{{ tables.<table>.<col> }}` (1-row materialised table), `{{ tables.<table>[0].<col> }}` / `[-1]` (first/last row) and `{{ tables.<table>[key="val"].<col> }}` (unique keyed lookup) for materialised tables; `{{ run.id }}`, `{{ run.finished_date }}`, `{{ run.finished_at }}` and `{{ run.outcome }}`. Add format pipes (`| ,.2f`, `| +.1f`, `| +.1%`, `| +.1pp`, `| int`, `| date`, `| iso`, `| year`) and `| default("...")` whenever SQL `NULL` or an unset value is possible.
- **Inline tables:** `{{ table("name", cols="col_a,col_b", limit=50) }}` as its own standalone paragraph.
- **Inline chart embeds:** `![Caption](charts/<name>.yaml)` (also `dashboards/` or legacy `panels/`). Omitting alt text (`![](charts/<name>.yaml)`) falls back to the chart YAML's `title:`.
- **Narrative guards:** wrap qualitative claims or caveats in paired `<!-- guard: <check> -->` ... `<!-- /guard -->` comments backed by `severity: warn` `check:` steps in `arcform.yaml`.

Errors in syntax, bindings, charts, stale edits or unrun Protocols are refused with nothing written; failing `severity: warn` guards still save the file with a warning. After editing `report.md`, updating charts or re-running the Protocol, verify the report with `report_check` (`arc report check`), which exits non-zero (and returns `ok: false` over MCP) on any error or failed/unrun guard. Load `references/report.md` for the full binding syntax, format modifiers and prose structure. A project ends with a report whether or not the user asks.

Here the fixture gains an aggregate table, a `measure:` step, a `severity: warn` `check:` step and a chart, runs, writes a bound report, and checks it:

```sh arc-example
arc sql record "SELECT category, sum(amount) AS total FROM sales GROUP BY category ORDER BY total DESC" --name spend_by_category --description "Total spend in each category, highest first"
mkdir -p measures
cat <<'SQL' > measures/headline.sql
SELECT sum(amount) AS total_spend FROM sales;
SQL
arc protocol write-file checks/no_negative_amounts.sql <<'SQL'
SELECT order_date, amount FROM sales WHERE amount < 0;
SQL
arc edit-protocol append steps '  - name: headline
    description: Total spend across all sales rows
    measure: measures/headline.sql'
arc edit-protocol append steps '  - name: no_negative_amounts
    description: Confirm no negative sales amounts exist
    check: checks/no_negative_amounts.sql
    risk: negative amounts distort category totals
    severity: warn'
arc run
arc protocol write-file charts/spend_by_category.yaml <<'YAML'
title: Spend by category
plot:
  - mark: barX
    data: { from: spend_by_category }
    x: total
    y: category
    sort: { y: -x }
yLabel: category
marginLeft: 90
YAML
arc report write <<'MD'
---
title: Sales spend by category
---

# Summary

{{ tables.spend_by_category[0].category }} had the highest spend at {{ tables.spend_by_category[0].total | ,.2f }} out of {{ measures.headline.total_spend | ,.2f }} total on {{ run.finished_date }}.

<!-- guard: no_negative_amounts -->
All recorded sales amounts are non-negative.
<!-- /guard -->

{{ table("spend_by_category", cols="category,total", limit=5) }}

![Spend by category](charts/spend_by_category.yaml)
MD
arc report check
```

```text expect
checked 5 bindings, 1 chart, 1 guard
```

The PDF, with the charts drawn from the Protocol's tables, comes from Brightfield's export (`brightfield export-pdf <dir>` shipped in Brightfield v0.1.7; bound-report rendering with `charts/` and `dashboards/` embeds, `--allow-failed-guards` and in-window *Export report as PDF* on the Publish tab require a release newer than v0.1.9). From a shell, run `brightfield export-pdf <dir>` (pass `--out <file>` to choose the output path, and `--allow-failed-guards` only when exporting despite a failed guard check), or open the Protocol folder in Brightfield and export from the Publish tab. It runs offline on the machine's GPU and refuses a failed, stale or unresolved report. Do not make a PDF with another tool: a chart drawn separately is not the chart the Protocol holds.

## 6. Hand over the folder

End by telling the user the Protocol folder can be committed to git or shared as it is: the spec, its models, the schemas, the charts, the dashboards and the report are all in it, and anyone with arc can run it again to rebuild the tables. If a step reads a file by an absolute path (a source outside the folder that could not be moved into it), say so: the Protocol is then tied to this machine, and runs elsewhere only once that file is copied into the folder and the step reads it by a relative path. The tables themselves live in the Protocol's database, outside the folder unless the spec names a `db:` inside it, and are not part of what they share.

## When to switch

- A number looks wrong, or a chart shows something the tables should not: back to `building-and-checking-a-protocol`, and trace the table before presenting anything more.
- A chart names a table the Protocol does not make: record the step in `building-and-checking-a-protocol`, run, then write the chart again.
- The user asks a new question: back to `scoping-an-analysis`, and keep this Protocol.
- You need the exact form of another verb: `../using-arcform/references/verb-map.md`.

## Traps

| Error or symptom | Fix |
| --- | --- |
| `warning: a mark reads the column <c> of <t>, which <t> does not have` | The chart names a column the table lacks. Correct it from `table_describe` and write the chart again |
| `warning: a mark reads <t>, which is neither in the file's data nor a table the Protocol makes` | Use the name of a table a step makes, or record the step that makes it and run |
| ``the chart has no `plot` key at its top level`` | A chart is one plot: put the marks in a list under `plot` |
| `a chart holds one plot` | Write each plot as a chart of its own, and arrange them in a dashboard under `dashboards/` |
| `warning: the dashboard names the chart <c>, which has no file charts/<c>.yaml` | Write that chart, or name one that is there, without `.yaml` |
| `<path> is under panels/, which is kept for the Panel` | Write a chart to `charts/<name>.yaml`, or a dashboard to `dashboards/<name>.yaml` |
| `arc chart check` exits 1 with `in the charts and dashboards the protocol does not make` | Fix each file it names, then check again; present only when it prints nothing |
| `chart_check` is clean but a chart is blank in Brightfield | The check does not look inside `{ sum: … }` or `{ bin: … }`, a bare-string `data:` or a `catalog.schema.table` name, and checks no column before the first run. Check those names with `table_describe` |
| A `title`, `xLabel` or `width` has no effect | It is indented under the last mark. Plot attributes are siblings of `plot`, at its indent |
| Brightfield shows a banner saying an instruction had no effect | An interactor binds `as: $<name>` that `params` does not declare. Declare it, or drop the interactor |
| A bar chart of dates comes out as the ten busiest days | It is ranked bars. Use `counts-over-time` from `references/charts.md`: no `sort`, no `limit` |
| Brightfield notes on a chart that its colours repeat | The chart colours more than eight series. Highlight the ones the answer is about and grey the rest, fold the tail into `Other`, or split it: "Past eight series" in `references/charts.md` |
| `has not run yet: run the Protocol first` from `report_write` | Run the Protocol, then write the report |
| `the report is empty; write a Markdown report with the findings` | Write the bound report with the answer, caveats, next steps and bindings, and pass it as `prose` (or on stdin / `--file`) |
| `report could not be written` with a missing table, column, measure or chart error | Fix the binding, chart file or Protocol step, re-run if needed, and write the report again |
| `report: '<file>' was modified after the latest run` | `arcform.yaml` or a SQL step changed after the last run. Re-run (`arc run` / `protocol_run`), then write or check the report again |
| `resolved to SQL NULL and has no \| default("...") fallback` | Add `\| default("...")` to the binding, or handle nulls in the Protocol SQL step |
| `single-row lookup ... requires exactly 1 row` or `matched 0 rows (expected exactly 1)` | Use `tables.<table>[0].<col>` or `[-1]` on an ordered table, a unique `[key="val"]` filter, or aggregate to one row |
| `table '<t>' is a view, not a materialized table` | Materialise the view as a table (`CREATE OR REPLACE TABLE ...`) to bind it in a report |
| `guard targets '<check>', which has severity: error` | A `severity: error` check stops the run before rendering; use `severity: warn` on checks backing report guards |
| `arc report check` fails on a guard (`failed guards: <name>`) | Read the flagged check with `run_checks` (`arc runs show --checks`); fix the data or narrative so the claim matches the data |
| The user asks for a PDF | Write and check `report.md` first, then export the PDF through Brightfield (`brightfield export-pdf <dir>`, or *Export report as PDF* in Brightfield's window); never draw the charts or build a PDF with another tool |
| You are about to reply without writing a chart under `charts/`, or by only offering to make one | Write at least one chart under `charts/` via `protocol_write_file` and verify it via `chart_check` before replying (even on a quick look, unless the answer is a single scalar with nothing to plot or compare) |
| You are about to send the final reply without a concrete next step or without naming Brightfield | End the chat reply with at least one analytical next step offered outright (even if `report.md` also lists next steps) and tell the user by name to open the Protocol folder in Brightfield |
| You are about to compute a figure for the answer with `sql_query` | Record the step that makes it, run, and read it from the table |
