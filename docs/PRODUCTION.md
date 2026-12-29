# Running arc in production

How to run one Protocol in development, staging and production without editing it between them, how to schedule it, and how its retries behave. `arc run` runs a Protocol once and exits: whatever starts it (cron, a systemd timer, a CI job, a hosted runner) owns the schedule.

## Targets

A target is a named environment a run can be pointed at. Declare them in `arcform.yaml`:

```yaml
params:
  lake_prefix:
    default: local/
dotenv: [.env]

targets:
  staging:
    dotenv: [.env.staging]
    params:
      lake_prefix: staging/
  prod:
    dotenv: [.env.prod]
    params:
      lake_prefix: ""
    publish: required
```

Run on one with `arc run --target prod`, or set `ARC_TARGET=prod`. With neither, the run uses the top-level settings, exactly as a manifest without `targets:` does.

A target sets four things, and nothing else:

| Key | What it does |
|---|---|
| `dotenv:` | Dotenv files for this target, in place of the top-level list. Unset: the top-level list. |
| `params:` | Values for parameters `params:` declares. An undeclared name is refused at load. |
| `db:` | The working database, relative to the manifest directory. Unset: the top-level `db:` when there is one, else `<name>.<target>.duckdb` in arc's data folder. |
| `publish:` | `required` makes every run on the target publish live, as `--publish` does. `optional` (the default) leaves it to the flag. |

A target's name is a lower-case letter followed by lower-case letters, digits, `-` and `_`, since it becomes part of a database's file name.

**Parameter order.** A parameter takes the first value found in: `--param`, the target's `params:`, the dotenv files (the target's when it names them), the parameter's `default`. A target's values rank above dotenv so the value that picks, say, a publish destination is in the manifest and reviewed with it: a stray key in `.env.prod` cannot redirect a production publish.

**One database per target.** Each target keeps its own working database and run state, so a development run never writes into the database a production run reads, and freshness skips never cross targets. Before any run of a manifest that declares targets, arc works out every target's database, and the one a run on no target would use, canonicalising the part of each path that exists so a symbolic link cannot hide a match. Two that are the same file are refused. So a manifest with a top-level `db:` gives each target its own `db:`.

**Reading a target.** The verbs that read a Protocol's database or run state take a target as `arc run` does, from `--target`, else `ARC_TARGET`: `arc table describe`, `arc table profile`, `arc table validate`, `arc sql query`, `arc chart check` and `arc step describe` (which also sees the target's parameter values and dotenv files). With neither, they read the database a run on no target uses. The `arc mcp` tools that do the same (`table_describe`, `table_profile`, `table_validate`, `sql_query`, `chart_check`, `step_describe`) take a `target` argument, else `ARC_TARGET` from the server's environment, the same variable `protocol_run`'s child `arc run` reads. A target the manifest does not declare is refused. In the library, `protocol_db_path_for_target` and `check_charts_for_target` do the same; `protocol_db_path` and `check_charts` read a run on no target.

**Run logs of every target** go into `build/.arcform/runs/`, and each says its target. Given a target, `arc runs show` and the `arc mcp` tool `run_checks` take the newest run on it, and `arc runs show` refuses a run id of a run on another target, or on none. Given `--target` (CLI) or `target` (MCP), else `ARC_TARGET`, `arc report write`, `arc report check`, `report_write` and `report_check` validate the bound report against the newest run on that target and that target's database (refusing a target that has not run yet). With no target they take the newest run of any target, so a Protocol only ever run on `prod` still resolves its newest run, and check the report's bindings, tables and charts against the database of the target that run was on.

**What records the target.** A run on a target names it in its run log (`run.target`), on the status stream's `run_complete` line, in the `notify:` webhook's body and in a `ducklake_write` snapshot's commit metadata. Each parameter's `source` in the run log reads `target` when the target's `params:` gave its value. Every step and hook gets `ARC_TARGET`. A run on no target writes none of these, so its records read as they did before targets existed.

**Secrets.** A target holds no secrets: it lists dotenv files, a database path, a publish mode and parameter values that are not secret. Keep secrets in environment variables declared under top-level `secrets:`, step/hook `secrets:`, operator `headers_env:` / `auth:` / `credential:`, `connections.<name>.credentials`, or `notify:`. `arc` resolves them in order (process environment > `--secrets-stdin` or `0600` `--secrets-file` > target or top-level `dotenv:`), strips every other declared secret from child processes, scrubs sensitive values from output and run logs, and lets you verify availability without printing values via `arc secrets check --target <name> [--runnable] [--publish] [--json]`. A value that resolves a parameter, from any source, is passed as `ARC_PARAM_<NAME>` to the processes arc starts to do the Protocol's work (`command:` steps, hooks, precondition commands and tool version probes, SQL steps' DuckDB process and subprocess operators), so a secret never belongs in a parameter.

## The run contract

What a scheduler can rely on:

- **Exit codes.** 0: the run passed, or its checks only warned and `--fail-on-warn` was not given. Any other code is a failure: 2 when arc attempted the work and the attempt failed, 1 for other errors, as `Error::exit_code` in `src/error.rs` defines them. Treat any non-zero code as failure.
- **One run log per run** under `build/.arcform/runs/<run_id>.json`, with the outcome, the target, each parameter and its source, and each step's attempts.
- **Alerting** through `notify:`, sent on `warn` and `fail` by default.
- **Re-running is safe.** SQL steps whose inputs have not changed, and steps whose preconditions say they are fresh, are skipped; fetches skip unchanged downloads; and an unchanged publish commits nothing.
- **Publishing on a schedule.** Run on a target with `publish: required` (or pass `--publish`), so a missing credential fails the run rather than publishing into a local lake and going green.

### Recipes

**cron**, daily at 06:15:

```cron
15 6 * * * cd /srv/protocols/brewtrend && arc run --target prod >> /var/log/brewtrend.log 2>&1
```

**systemd timer**, `brewtrend.service` and `brewtrend.timer`:

```ini
[Service]
Type=oneshot
WorkingDirectory=/srv/protocols/brewtrend
ExecStart=/usr/local/bin/arc run --target prod

[Timer]
OnCalendar=*-*-* 06:15:00
Persistent=true
```

`OnFailure=` on the service runs a unit of your own when the run exits non-zero.

**A CI schedule** (GitHub Actions shown):

```yaml
on:
  schedule: [{ cron: "15 6 * * *" }]
jobs:
  run:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v4
      - run: arc run --target prod
        env:
          R2_ACCESS_KEY_ID: ${{ secrets.R2_ACCESS_KEY_ID }}
          R2_SECRET_ACCESS_KEY: ${{ secrets.R2_SECRET_ACCESS_KEY }}
```

Nothing in a run notices a run that never started. Alert on that from the scheduler (a systemd `OnFailure=`, a CI notification, a monitor that checks the lake's last snapshot time).

## Retries

A step retries only when it, or `defaults:`, declares `retry:`. Without one, a failure fails the step.

```yaml
retry:
  max_attempts: 4       # including the first
  backoff_sec: 2        # waits 4, 8, 16 ... seconds before attempts 2, 3, 4: backoff_sec * 2^(attempt - 1)
  max_backoff_sec: 60   # no single wait longer than this
  jitter: 0.2           # each wait moves at random by up to 20% either way
  on: [75, io, http, timeout]
```

- **What is retried.** A step that exits non-zero or runs out of time. A refusal before the step runs, a failed `error` check and a step arc could not start are never retried.
- **`on:`** narrows which failures get another attempt. Empty (the default): every retryable failure. Otherwise a failure must match one entry, or the step fails at its first attempt:
  - an exit code, such as `75`, for a command step or an operator's process;
  - `timeout`, a step that ran out of time;
  - `http`, also a fetch whose source refused: an HTTP status of 400 or more for `http_fetch` and `dlt`, and a store with no such object for `opendal_fetch`, whose client gives arc no status for any other refusal;
  - `io`, `http`, `network`, `connection`, `transaction`, `out_of_memory` or `interrupt`: DuckDB's error type: the first `<Type> Error:` header on a line of the failure's message, at the line's start (`IO Error: ...`) or after the `<context>: ` prefixes an operator adds (`ducklake_write: attach the catalogue: IO Error: ...`). A header after a quote, or after another header, is part of that error's text and does not count. A SQL step's failure always carries a header; an operator's carries one when DuckDB raised the error.
- **`jitter:`** is a fraction between 0 and 1, default 0. It spreads out Protocols that failed on one source together, so they do not retry it together.
- **`max_backoff_sec:`** caps each wait after jitter. Unset: no cap.
- **`Retry-After`:** when a server refuses an `http_fetch` with this header, arc waits as long as it asks before the next attempt, if that is longer than the backoff. The wait stops at `max_backoff_sec`, or at 60 seconds when that is unset.
- **A wait that would outlast the run's own `timeout_sec` is not started.** The step fails with the failure it has.

The run log's `attempts` for a step is the attempts it made, which `on:` can end before `max_attempts`.

## Time limits

`timeout_sec` on a step sets how long it may run, and at the top level how long the whole run may take. A step with both gets whichever is less. A negative number, one that is not finite, or one too long to count is refused when the Protocol is read.

- **Stopped at the limit, and failed as timed out:** `sql:`, `check:` and `measure:` steps, `command:` steps, and the operators `http_fetch`, `splink`, `ydf`, `ydf_analyze`, `ydf_apply`, `statsforecast`, `surprise`, `hmmlearn`, `highs`, `sklearn_linear`, `sklearn_mlp`, `rules`, `find_topics`, `uv`, `bun`, `uvr`, `dlt`, `umap_project`, `frictionless_validate`, `image_embed`, `reconcile`, `parse_international_address`, `database_write` and `run_protocol`. `parse_international_address` and `image_embed` finish loading their model before they stop, so they can overrun by that long. `datapackage_describe` and `describe_write` hold each FineType command they run to the limit, but not the checks they make on the data afterwards, and `sklearn_linear` holds its training but not the reading of the rows or the writing of the model table. `database_write` rolls back when it is stopped, and reports a write the database did not confirm, or a table left behind, in its own words instead of as a timeout.
- **Not stopped:** most other operators, such as `opendal_fetch`, `ducklake_write` and `reduce_columns`. They run to their end. A run past its own limit then stops before the next step.

A SQL step is stopped by ending its DuckDB process, so the statement it was running leaves its table as it was. Statements the step's file had already finished stay finished, as when a later statement fails: put `BEGIN;` and `COMMIT;` around them to keep all or none.

## Promotion

Promote code, never data. The commit that ran green on `staging` is the commit that runs on `prod`. A run log names the target, the SHA-256 of the manifest it ran, and, when the Protocol's folder is in a git checkout, the git commit and whether the tree was dirty (`run.protocol.git`). The manifest's hash does not cover the SQL files beside it, but the commit does: compare `run.protocol.git.commit` in the staging and prod records, and treat `dirty: true` as a run from uncommitted changes. A Protocol run outside a checkout records no commit, so have the scheduler record it. For a Protocol published to a registry, pass `--protocol-ref <namespace>/<name>@<commit>` and the run log names it in `run.protocol.reference`; `arc registry run` records its own. arc does not copy a staging lake's snapshots into production. A DuckLake snapshot belongs to one catalogue, and re-running a Protocol is cheap for the data arc handles.

## Backfills

arc has no notion yet of the period a run covers. A Protocol that loads by period declares the bounds as parameters and is run once per period:

```sh
for day in 2026-12-01 2026-12-02 2026-12-03; do
  arc run --target prod --param day="$day" || break
done
```

How a run should carry its period, load only new data and record which periods have run is a separate design, to be settled before arc schedules runs for anyone.

## Why it is shaped this way

These choices were made after comparing how eight pipeline and orchestration tools handle the same ground: dbt, SQLMesh, Prefect, Dagster, Airflow, Kestra, Bruin and Dagu.

- **Targets live in the manifest; values do not.** Tools that keep environment definitions on each machine leave a hosted run without them and leave runs unlabelled. arc's manifest is what a hosted run receives and is meant to run the same everywhere, so the names and shape of each target go there, and the values stay in dotenv files and the environment. Few of the tools compared record the environment on each run; arc does, everywhere a run is recorded.
- **No `schedule:` field.** arc has no periods to compute from a schedule, so a schedule would be metadata arc never acts on. It may be worth adding with the backfill design, where a schedule can tell arc which periods are due.
- **Declared retries retry every failure unless `on:` narrows them.** Every orchestrator compared retries nothing by default and, once retries are declared, retries every failure while letting the author mark some as not worth retrying. arc follows that, so no existing Protocol changes behaviour, and `on:` is the way to mark them. Retrying by exit code for scripts follows the same reasoning: a script is the only party that knows which of its failures are transient.
- **Backfills wait for their own design.** The tools that track which periods ran all declare periods in the project. Deciding how arc does that also decides what a scheduled run's identity is, so it is settled first.
