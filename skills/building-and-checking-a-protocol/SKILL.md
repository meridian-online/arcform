---
name: building-and-checking-a-protocol
description: "Use once the data is profiled and its quality findings are reported (and, past a quick look, agreed), to turn it into the tables that answer the question, and again whenever a run looks wrong. Records each step into the Protocol (raw, then cleaned and conformed, then aggregated, one purpose and one description per step), choosing the step kind in order: an operation arc holds, then SQL, then an operator for fetching, matching, embedding or export, and a shell command last. Runs the Protocol, reads the run log rather than the exit status (the run's outcome, each step's status, each table's row count), traces an empty or wrong table upstream to the step that caused it, and undoes edits through history. Do not use it to compute an answer outside the Protocol, or to fix a table by hand."
metadata:
  arc_version: "0.4.0"
---

# Building and checking a Protocol

If no Protocol has been scoped and profiled yet for this question, load `using-arcform`, `scoping-an-analysis` and `profiling-and-typing-data` first rather than recording or running steps straight away.

Build records the steps that turn the profiled data into the tables the answer reads. Check runs them and reads what the run really did. The two stages loop: record, run, read, and record again until every table holds the rows you expect.

Recording runs nothing. A run replaces the tables its steps make, and the files its export steps write, with no earlier version kept: before a run that re-makes tables the user has seen, say which. History covers the spec, the steps you record and the files written through `protocol_write_file` or `report_write`, so an edit can be undone; a run cannot.

Load `references/step-kinds.md` when you choose how to record a step. Load `references/tracing-a-wrong-table.md` when a table is empty, smaller than it should be, or holds the wrong numbers.

**The worked Protocol** is `examples/brewtrend` in the arcform repository (github.com/meridian-online/arcform): six `http_fetch` steps with 24-hour preconditions, a raw load, a transform, and a ranking with its Parquet export, with no shell command. Read it for the shape. Its SQL files were written by hand and each makes several tables; record yours one table per step.

## 1. Discover first

Before recording anything, know what the Protocol already makes and what arc can do for you.

| Step | CLI | MCP |
| --- | --- | --- |
| Read the spec (`arcform.yaml`) and, optionally, its SQL models | `arc protocol spec --dir <dir>` (add `--models` for SQL files) | `protocol_spec` with `dir`, `models` |
| Read the validated steps, statements and asset graph without running | `arc protocol read --dir <dir>` | `protocol_read` with `dir` |
| List the SQL operations and explorer-facing operators arc holds | `arc operation list --json` | `operation_describe` (no arguments) |
| Find a SQL operation or explorer-facing operator by another tool's word for it, such as `keep only` or `write_parquet` (each JSON hit's `kind` names `operation` for `operation_record` or `operator` for `operator_record`) | `arc operation search --json "<words>"` | `operation_search` with `text` |
| List the operators | `arc operator describe` | `operator_describe` with no arguments |
| One operator's `with:` | `arc operator describe <operator>` | `operator_describe` with `operator` |
| Check an operator's `with:` before recording (and see resolved reads/produces assets) | `arc operator check <operator> --with '<json>' --json` | `operator_check` with `operator`, `with` |
| One operator step's values as set, in force and bounded by its input | `arc step describe <step> --dir <dir>` | `step_describe` with `step`, `dir` |
| Each input table: rows, types, nulls | `arc table describe <table> --dir <dir>` | `table_describe` with `table`, `dir` |

## 2. Layer the steps

Build in three layers, in this order, and give each step one purpose.

- **Raw**: the data as it arrived. Fetches and loads, with no cleaning, so a wrong answer can always be checked against what the source sent.
- **Cleaned and conformed**: the fixes profiling called for. Cast types, drop or flag the rows that failed validation, give one thing one name and one unit, and bring sources to one shape before they are joined.
- **Aggregated**: the tables the answer reads, at the grain the question asks (one row per month, per category, per customer).

One purpose per step means a step does one thing its description can name: a filter, a join, a grouping. Split a step that filters and then groups, so that when a count is wrong its row counts show which of the two caused it. Name steps by layer (`raw_orders`, `clean_orders`, `orders_by_month`) so the reader sees the layering in the step list.

At the analysis and project sizes, stop for the user before a step that changes the grain or drops rows (a filter, an inner join, a deduplication): say how many rows it keeps, and why. For a quick look, carry on and fold it into the answer.

## 3. Choose the step kind

Take the first that fits; `references/step-kinds.md` has the forms and the reasons.

1. **An operation arc holds**, when `sql_recognise` names one for your statement (`arc sql recognise "<statement>"`).
2. **A SQL step** for any other statement: `sql_record` (`arc sql record`).
3. **An operator** for fetching, entity resolution, embedding, projection, export or publishing: `operator_record` (`arc operator record`), with its `with:` from `operator_describe` (`arc operator describe <operator>`).
4. **A shell command**, last, only when none of these can do it.

## 4. Describe every step

Every record verb takes a description: `--description "<why>"` from a shell, `description` over MCP. Pass it on every `sql_record`, `operation_record` and `operator_record` call (raw, cleaned and aggregate steps alike), writing one line saying what the step does and why in the user's words ("Keep only paid orders, since refunds are counted separately"). The record verbs quote it for you. It is what the user, Brightfield and the next agent read; a step without one is a step nobody can check.

| Step | CLI | MCP |
| --- | --- | --- |
| Add a description to a step recorded without one | `arc edit-protocol --dir <dir> add 'steps[name=<step>]' description '"<why>"'` | `protocol_edit` with `edit`, `path`, `key`, `value`, `dir` |

Over MCP, `edit` is "add", `path` is "steps[name=<step>]" (the step named `<step>`; "steps[<i>]" names its place in the list, from 0, which another writer can change under you) and `key` is "description". `value` is written into the YAML as it stands, so wrap it in double quotes inside the string, and inside them escape any `"` as `\"` and any `\` as `\\`; or wrap it in single quotes and double any `'` inside. A description with a colon in it is otherwise refused as a YAML error.

## 5. Run

| Step | CLI | MCP |
| --- | --- | --- |
| Run the Protocol and get its run log | `arc run --dir <dir>` | `protocol_run` with `dir` |
| Run with a parameter override | `arc run --param <name>=<value> --dir <dir>` | `protocol_run` with `dir`, `params` |
| Re-run every step, fresh or not | `arc run --force --dir <dir>` | `protocol_run` with `dir`, `force` |

**Parameters for repeatable runs.** Declare parameters under `params:` in `arcform.yaml` as named objects (never a bare string such as `month: "2024-01"`). Because `arc create-protocol` writes an empty `params: {}` line, replace `params` (`protocol_edit` with `edit` set to "replace" and `path` set to "params") rather than adding a duplicate `params` key. Pass either a single-line flow mapping (`{month: {default: "2024-01"}}`) or a block value starting with a newline and indented under `params` (`\n  month:\n    default: "2024-01"`), which yields:

```yaml
params:
  month:
    default: "2024-01"
```

arc passes every resolved parameter to steps as the environment variable `ARC_PARAM_<NAME>` (uppercased). Read it inside SQL steps through DuckDB's `getenv('ARC_PARAM_MONTH')`, and inside shell or operator steps as `$ARC_PARAM_MONTH`.

Before the first run of a fetch step, say that it reaches the network. A run skips each step whose inputs and SQL are unchanged, and each fetch inside its precondition's period. **Offer `force`; do not default to it.** It re-runs every step, and every fetch goes back to the network. Offer it when something arc cannot see has changed, such as a source updated within its 24-hour window, and say what it will re-fetch.

## 6. Read the result, not the exit status

A run that exits 0 can still have made an empty table: a filter no row meets is a successful step. Read the run log in this order, every time.

1. **`run.outcome`**: `success`, `partial` (some steps ran, then one failed) or `error`. Anything but `success` means a step or the run failed; fix it first. From a shell, `arc run` prints the error and exits non-zero. In the run log (`protocol_run` returns it, and `arc run` writes it to `build/.arcform/runs/<run-id>.json`), the failing step's `status.error` carries the error message for SQL, operator, command, check and measure steps alike, and `run.error` carries the run's terminal error (covering hook, declared-output and post-step failures when no step failed).
2. **Each step's `status.state`**: `success`, `failed` or `skipped`. A skip with `skip_reason` `hash_clean` or `precondition_modified_after` was fresh. A skip with `condition_no` or `upstream_skipped` means the step did not run this time because a conditional block's `only_if:` answered no: check `from_earlier_run` on assets, `not_made` on declared outputs, and `run.checks.not_run` on checks to see what was left from an earlier run or omitted. A skip with a null `skip_reason` never ran, because an earlier step failed.
3. **Each asset's `row_count`**: every table should hold about the rows you expect. Zero, or far fewer than its input, is a finding: trace it with `references/tracing-a-wrong-table.md` before you go on.

`protocol_run` returns the run log. From a shell, `arc run` prints each step's state and an asset graph with each table's rows (`large_sales [table, 0 rows]`); the full record is `build/.arcform/runs/<run-id>.json`, and `arc table describe` gives one table's `row_count`.

Here every step succeeds and the run exits 0, but the filter step's table is empty:

```sh arc-example fixture=skills-empty-filter
arc run
arc table describe large_sales
```

```text expect
"row_count": 0
```

**Write a rule the data must keep as a check, not as a SQL step that calls `error()`.** Write the query that returns the rows breaking the rule to `checks/<name>.sql` with `protocol_write_file` (`arc protocol write-file checks/<name>.sql --dir <dir> < check.sql`, which validates that it is one SQL query and keeps versions in history), and add it to `arcform.yaml` as a `check:` step with a `risk:` line saying what would go wrong in the published data without it. No rows means it passes. The run log then shows the check by name, with how many rows broke the rule and a sample of them; a `sql:` step calling `error()` is just another failed step. A check stops the run by default; `severity: warn` lets the run carry on and report it. Keep `error()` for a load model that must stop the moment a source file looks wrong.

```yaml
- name: unique_orders
  check: checks/unique_orders.sql   # SELECT order_id FROM clean_orders GROUP BY order_id HAVING count(*) > 1
  risk: a duplicated order is counted twice in revenue
```

**Prove a load refuses bad data with a test, not by waiting for the source to send some.** Write `tests.yaml` beside `arcform.yaml`: a list of tests, each with a `name:` and a required `risk:` line saying what would go wrong in published data without it. Under `fixtures:`, map each fetch step to a checked-in file standing in for what it downloads; a test never reaches the network, so a fetch step without a fixture refuses the test, and publishing steps never run. To show a refusal fires, add a `break:` mapping that fixture to SQL over a table named `fixture` (for an xlsx sheet, a `row` column and one column per letter: `UPDATE fixture SET B = 'Code' WHERE row = 8`), and `expect: { fails_with: <text of arc's error> }`; arc writes the file back and also runs the test without the break, to prove the failure comes from it. A test with no `expect:` asserts the run succeeds, and its `checks:` list holds inline queries that must return no rows. Run them with `arc test`, or one with `arc test <name>`; `--junit <file>` writes JUnit XML for CI. Each test runs in a copy of the Protocol, so the Protocol's own tables and database are left alone; a fixture or SQL step that would write outside the Protocol's folder refuses the test, but a `command:` step that writes there still does, since arc cannot see a script's writes, and so does SQL writing into a database it `ATTACH`es.

The Check stage's checkpoint is anything that changes the meaning of the answer: a table that had to be rebuilt, rows dropped that the question counts, a join that lost a source. Tell the user before presenting.

## 7. Undo through history

| Step | CLI | MCP |
| --- | --- | --- |
| List the recorded versions of the spec | `arc history list --json --dir <dir>` | `history_list` with `dir` |
| Print one version | `arc history show <id> --dir <dir>` | `history_show` with `id`, `dir` |
| Roll the spec back to a version | `arc history restore <id> --dir <dir>` | `history_restore` with `id`, `dir` |

A restore keeps the state it replaces, so a wrong restore is undone by restoring the entry it made. Restoring the spec removes the steps recorded after that version; a model file a removed step wrote stays in `models/`, unused. History does not bring back a table: after a restore, run again so the tables match the spec.

## When to switch

- A new input turns up (another file, another source): back to `profiling-and-typing-data` for it, then record its raw step here.
- The run's outcome is `success`, every step has the state you expect, and every table holds the rows you expect: load `presenting-findings`.
- What the build found changes what the question can answer: back to `scoping-an-analysis` with the user.
- You need the exact form of another verb: `../using-arcform/references/verb-map.md`.

## Traps

| Error or symptom | Fix |
| --- | --- |
| The run exits 0 and you are about to present | Read `run.outcome`, each step's `status.state` and each asset's `row_count` first |
| A table has 0 rows | Trace it upstream with `references/tracing-a-wrong-table.md`; do not present from it |
| `invalid manifest: duplicate step name` | A step of that name exists. To change it, delete it (`protocol_edit` with `edit` set to "delete", or `arc edit-protocol --dir <dir> delete 'steps[name=<step>]'`) and record it again |
| `dependency order violation: step '<a>' reads asset '<b>' but ... runs after it` | Steps are recorded at the end. Move the reader after the step that makes its table: `arc edit-protocol --dir <dir> reorder steps name=<a> after=<maker>` (`protocol_edit` with `edit` set to "reorder") |
| `sql_query` over `read_text`, `read_csv` or `read_json` returns no rows or `No files found` | `sql_query` reads relative file paths from the server's working directory, not the Protocol's. Give the absolute path under the Protocol folder (use `protocol_spec` rather than `read_text` to read `arcform.yaml` and SQL models) |
| `failed to parse arcform.yaml: mapping values are not allowed` after `protocol_edit` | The value has a colon and was written unquoted. Wrap it in double quotes inside the string, escaping `"` as `\"` and `\` as `\\`, or in single quotes with any `'` doubled |
| `failed to parse arcform.yaml` after appending to `steps` | For a block sequence such as `steps`, pass a pre-indented block item starting with `- ` (never YAML flow syntax `{name: ...}`) |
| `duplicate field params` or `expected struct Param` when declaring a parameter | `arcform.yaml` already holds `params: {}`: use `replace` on `params` (not `add`), passing either `{month: {default: "2024-01"}}` or a leading-newline indented block `\n  month:\n    default: "2024-01"` |
| `no database for this Protocol yet` | The Protocol has not run. Run it, then look |
| A run says `skipped (fresh)` after you changed a source | The step's inputs looked unchanged, or a fetch is inside its period. Offer `force`, saying what it re-fetches |
| A step is `skipped`, its `skip_reason` null | It never ran: an earlier step failed. Fix that one |
| `succeeded but does not appear to have produced: <name>` | A `produces:` names something the step does not write. Name the file or table it really writes, or drop the `produces:` (an operator's output file is already known) |
| You are about to compute the answer with `sql_query` | `sql_query` is for looking. Record the step and run it, so the Protocol reproduces the answer |
| A recorded step has no `description:` in `arcform.yaml` | Pass `--description "<why>"` (CLI) or `description` (MCP) on every `sql_record`, `operation_record` and `operator_record` call; add a missing description via `protocol_edit` (`arc edit-protocol`) before presenting |
| You are about to add a shell command step | Check `operator_describe` first; a command is the last resort, and arc cannot see what it reads or writes |
