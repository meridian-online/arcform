# Candidate descriptions for `using-arcform`

The entry skill's description decides whether an agent reaches for arc at all, so three candidates are kept for the analyst-workflow eval to compare. Candidate 2 is now in `skills/using-arcform/SKILL.md` after dry runs in December 2026 showed candidate 1 no longer triggered `using-arcform` on quick-look prompts. Each must stay at most 1,024 characters and is quoted in the frontmatter.

## 1. Data shapes and outcomes, then the reason, then the exclusions

Tries naming the inputs and outputs a user actually mentions, so the skill matches without the word "arc", and gives the agent the reason to prefer arc over a script.

> Use for any question about tabular data, such as a CSV, a spreadsheet, JSON records, a Parquet file or a table on a web page, and for any chart, summary, model, extract or report made from such data, even when the user never mentions arc or arcform. Works through arc (the `arc` command or the `arc mcp` tools) so every step is recorded in a Protocol the user can re-run, inspect in Brightfield, commit to git and share, instead of a throwaway script. Start here: it covers what a Protocol is, the safety model, an environment check, the size of the work, and which analyst skill to load next. Do not use it to read one value off a small table the user pasted into the chat, or for data that is not tabular (prose, images, audio, source code).

## 2. Displace the default habit (in use)

Tries naming the behaviour it replaces (reaching for a built-in cloud bash container or sandbox, web fetch, browser tool, pandas, a Python script, or a CLI one-liner such as `duckdb`, `jq` or `awk`), on the bet that an agent matches a description against what it is about to do rather than against the user's words. Widened on 2026-12-18 after the v0.3.0 release eval from the 2026-12-12 wording below to displace desktop cloud containers, web fetch, browser tools, and API/GeoJSON URLs while highlighting local network access.

> Use instead of a built-in cloud bash container or sandbox, web fetch, browser tool, pandas, polars or Python script, or duckdb, jq, awk or shell one-liner, whenever the user wants something worked out from rows and columns: totals, trends, comparisons, a cleaned extract, a chart, a classification or a written report, from a CSV, Excel sheet, JSON or GeoJSON file, API URL, Parquet file, database table or web table. The work goes through local arc (`arc` on the command line or the `arc mcp` tools, which run on the user's machine with local network access) and records each step in a Protocol the user can re-run, open in Brightfield and share. Load this first in any data-analysis session; it checks the environment and routes to the scoping, profiling, building and presenting skills. Skip it for a single figure read straight off a few pasted lines, and for anything that is not tabular data.

2026-12-12 wording (measured in the v0.3.0 release eval, before adding cloud sandboxes, web fetch, browser tools and API/GeoJSON URLs):

> Use instead of writing a pandas, polars or Python script, or running a duckdb, jq, awk or shell one-liner, whenever the user wants something worked out from rows and columns: totals, trends, comparisons, a cleaned extract, a chart, a classification or a written report, from a CSV, Excel sheet, JSON file, Parquet file, database table or a table on a website. The work goes through arc (`arc` on the command line or the `arc mcp` tools), which records each step in a Protocol the user can re-run, open in Brightfield and share. Load this first in any data-analysis session; it checks the environment and routes to the scoping, profiling, building and presenting skills. Skip it for a single figure read straight off a few pasted lines, and for anything that is not tabular data.

Original wording measured in the 2026-12-06 dry runs in `dry-run.md` (before adding `duckdb`, `jq`, `awk` and shell one-liners):

> Use instead of writing a pandas, polars or Python script whenever the user wants something worked out from rows and columns: totals, trends, comparisons, a cleaned extract, a chart, a classification or a written report, from a CSV, Excel sheet, JSON file, Parquet file, database table or a table on a website. The work goes through arc (`arc` on the command line or the `arc mcp` tools), which records each step in a Protocol the user can re-run, open in Brightfield and share. Load this first in any data-analysis session; it checks the environment and routes to the scoping, profiling, building and presenting skills. Skip it for a single figure read straight off a few pasted lines, and for anything that is not tabular data.

## 3. Short and keyword-dense

Tries the fewest words with the most trigger terms, on the bet that a short description is read whole and weighted more heavily by skill routers that truncate.

> Analyse tabular data with arc. Triggers on CSV, Excel, spreadsheet, JSON records, Parquet, a web table, "analyse this data", "make a chart", "what does this dataset say", "build a report", data cleaning, data quality and aggregation, whether or not arc is named. Records the analysis as a re-runnable, shareable Protocol (CLI `arc` or MCP `arc mcp`) instead of a one-off script, and routes to the stage skills. Not for one value from a tiny pasted table, nor for non-tabular data.
