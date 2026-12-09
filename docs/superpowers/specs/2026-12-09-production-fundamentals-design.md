# Production fundamentals: arc against dbt, Prefect and Airflow

Status: draft for the author's rulings, 2026-12-09. Nothing here is built yet; the open questions at the end decide what is.

## Why

Publishing into a lake shipped with the smallest switch that works: a `ducklake_write` step publishes live when its credential variables are set, publishes into a local lake when they are not, and `arc run --publish` makes a missing credential fail the run. That switch was deliberately left with room for a fuller model. The author asked for a comparison with dbt, Prefect and Airflow so that arc has production fundamentals: data teams are not the main audience, but arc should not put a ceiling on what someone can run with it. The ground to cover is environments and targets, scheduling, retries and alerting, backfills, secrets per environment, and promotion from staging to production.

This document lays out what arc has today in each area, what the three tools do, where arc falls short, and a recommendation for each. It is a comparison and a proposal, not a plan.

## Goals

- Name, for each of the six areas, the smallest addition that lets a team run one Protocol in development and in production without editing the manifest between them.
- Keep the design principles intact: local-first, one binary, everything in the manifest portable, no secret values in `arcform.yaml`.
- Keep scheduling where earlier rulings put it: running a Protocol on someone's behalf, on a schedule, on hardware they do not own, is the managed offering, not a feature of the open-source engine.

## Non-goals

- A scheduler inside arc, a long-running arc server, or a web UI for runs.
- Copying data between environments as a promotion mechanism.
- Multi-tenant isolation, metering or billing for hosted runs; those belong to the managed-runs work.
- Matching every feature of the three tools. Each comparison below asks only what a Protocol author misses.

## How the three tools frame the problem

The three sit at different layers, which matters for what arc should borrow.

- **dbt** is a transformation compiler. It owns no schedule and no process; it is run by something else (dbt Cloud jobs, Airflow, cron). Its production model is the *target*: a named connection and schema in `profiles.yml`, which lives outside the project, selected with `--target`. Code reads `target.name` to vary behaviour. Production safety comes from running the same project against a different target, plus "slim CI" (`--state`, `--defer`) which builds only what changed against production's artefacts.
- **Prefect** is a Python workflow orchestrator. Flows run anywhere; a *deployment* attaches a flow to a schedule, a work pool (where it runs) and default parameters. Environments are usually separate workspaces, each holding its own *blocks* (typed connection configs and credentials) and *variables*. Retries, timeouts and caching are task and flow decorators; alerting is "automations" that react to run states.
- **Airflow** is a scheduler-first orchestrator. A DAG has a schedule, and every run has a logical date and data interval, which is what makes catch-up and backfill native. Environments are separate Airflow deployments, each with its own connections and variables, often read from a secrets backend (Vault, AWS Secrets Manager and the like). Retries, retry delay and exponential backoff are task arguments; alerting is failure callbacks and deadline alerts.

arc is closest to dbt in shape (a declarative project run by a single command) and closest to Prefect in what one run does (fetch, load, transform, check, publish, with retries and hooks). Like dbt, it should own the *target* and leave the *schedule* to whatever runs it.

## The six areas

### 1. Environments and targets

**arc today.** One implicit axis. A run's database is `<name>.duckdb` in arc's data folder (or the manifest's `db:`), shared by every run of that Protocol on the machine. Publishing chooses live or local by whether the credential variables are present, and `--publish` turns absence into failure. `--param KEY=VALUE` and `dotenv:` files vary inputs, but nothing names an environment, and the run record does not say which one a run was.

**What the others do.** dbt: named targets outside the project, `--target`, `target.name` in code, a separate schema per developer. Prefect and Airflow: a separate workspace or deployment per environment, each with its own connections.

**Gap.** A team cannot say "this is the staging run" in a way arc records, cannot point the publish step at a staging lake without editing the manifest, and a development run writes into the same working database a production run on that machine reads.

**Recommendation: named targets in the manifest.**

```yaml
targets:
  dev:                       # the default when no --target is given
    dotenv: [.env]
  staging:
    dotenv: [.env.staging]
    params: { lake_prefix: staging/ }
  prod:
    dotenv: [.env.prod]
    params: { lake_prefix: "" }
    publish: required        # the same as --publish
```

- `arc run --target <name>` (or `ARC_TARGET`) picks one; with no `targets:` block, behaviour is exactly today's.
- A target can set only three things: its dotenv files (replacing the top-level list), parameter defaults (below `--param`, above the manifest's own defaults), and whether publishing is required. Publish destinations vary through parameters the step already reads, so no operator learns a new field.
- Each target gets its own working database (`<name>.<target>.duckdb`) and its own run state, so freshness skips never cross targets.
- The run record, the `.jsonl` status stream, the lake commit metadata and the notify body name the target.
- Values never appear in the manifest: a target names files and variables, as `credential:` and `notify:` already do.

Targets go in the manifest rather than in a per-machine file like dbt's `profiles.yml` because the manifest is what a hosted run receives and because "no local-only features" is a standing principle. The per-machine part (the values) is already outside the manifest in dotenv files and the environment.

### 2. Scheduling

**arc today.** None, by design. The runner image runs one Protocol at one pinned commit and exits; it is the unit a scheduler starts. Earlier rulings set scheduled runs as the managed-Protocol product, to be designed for a paying user's isolation, quotas and failure semantics, with a queue, a dispatcher and Meridian's own run ledger as the researched substrate.

**What the others do.** dbt Core: none. Prefect and Airflow: the scheduler is the product.

**Gap.** Someone running arc themselves has to wire cron, systemd timers or CI by hand, and nothing in the Protocol says how often it is meant to run.

**Recommendation: arc stays scheduler-free and makes itself easy to schedule.** Document a run contract that any scheduler can rely on: exit codes (0 pass, 2 fail or warned with `--fail-on-warn`), `--target prod` implying `--publish`, the run record as the one outcome, `notify:` for alerting, and that an unchanged re-run commits nothing. Add recipes for cron, a systemd timer and a CI workflow to the docs. Optionally (open question 2) a declarative `schedule:` hint in the manifest that arc validates and records but never acts on, for a managed service or a recipe generator to read.

### 3. Retries and alerting

**arc today.** Per-step `retry:` with `max_attempts` and exponential `backoff_sec`, a manifest-wide `defaults.retry`, step and pipeline `timeout_sec`, lifecycle hooks (`on_init`, `on_success`, `on_failure`, `on_exit`) and a signed end-of-run `notify:` webhook sent on `warn` and `fail` by default. Checks with `severity: warn` or `error` cover data quality, much as dbt tests do.

**What the others do.** Airflow and Prefect add retry delay caps and jitter, and Prefect a retry condition. Airflow and Prefect alert on state changes and on runs that are late or missing; dbt has source freshness.

**Gap.** Two small ones. A retry repeats every failure, including ones that will fail the same way (a SQL syntax error, a missing column), and retries have no jitter or cap, so several Protocols retrying one source line up. And nothing alerts when a run did not happen at all: that needs a watcher outside the run, which is the scheduler's job, or the managed service's.

**Recommendation.** Add `max_backoff_sec` and jitter to `retry:`, and retry only failures arc classifies as transient (network errors, HTTP 429 and 5xx, timeouts, lock contention) unless the step says `retry.on: any`. Leave missed-run alerting to the scheduler; the recipes in area 2 show how.

### 4. Backfills

**arc today.** Parameters and `--force`. No notion of a run's data interval.

**What the others do.** Airflow is built on it: every run has a data interval, catch-up fills missed intervals, and a backfill runs a date range. dbt's incremental models take `--full-refresh`, and its microbatch strategy takes an event-time start and end. Prefect leaves it to parameters.

**Gap.** Real only for Protocols that load by period. Meridian's open datasets are mostly full snapshots of a source, rebuilt and compared each run, and DuckLake already keeps every published snapshot.

**Recommendation: defer, and document the parameter pattern.** A Protocol that loads by period declares `period_start` and `period_end` parameters; a backfill is a loop of `arc run --param`. Revisit a built-in `arc backfill` once a real Protocol needs one, so its shape comes from that Protocol rather than from Airflow's.

### 5. Secrets per environment

**arc today.** Secrets are named by variable, never written in the manifest. Values come from `dotenv:` files, then the process environment; dotenv values reach only the credential lookups that ask for them, never a spawned process's environment. Published records are scrubbed of secret values and the home directory. Hosted runs exchange a one-time token for short-lived credentials. Keychain storage for the desktop app is noted as later work.

**What the others do.** dbt: environment variables read in `profiles.yml`. Prefect: blocks per workspace. Airflow: connections per deployment, optionally from a secrets backend.

**Gap.** Only the per-environment selection, which targets supply: each target names its own dotenv files.

**Recommendation.** Nothing beyond targets now. A secrets-backend fetch (cloud secret managers, a keychain) is a later, separate feature, and would slot in as one more source after dotenv and the environment.

### 6. Promotion from staging to production

**arc today.** None as a concept. The runner image pins a full commit, and the run record names it.

**What the others do.** None of the three promotes *data*. dbt promotes code through git and CI (build and test against a CI schema, then deploy the same commit to production; `--defer` lets CI reuse production's unchanged models). Prefect and Airflow promote code by deploying it to the next environment.

**Recommendation: promote code, not data.** The commit that ran green against `staging` is the commit that runs against `prod`. arc's part is to make that checkable: the run record already names the commit; with targets it also names the target, so "this commit passed staging" is a query over run records. Copying a staging lake's snapshot into production is out of scope: DuckLake snapshots belong to one catalogue, and re-running is cheap for the data arc handles.

## What a first build would hold

If the recommendations stand, one bounded change covers most of the gap:

1. `targets:` in the manifest and `--target` / `ARC_TARGET` on `arc run` (and `arc test`, so tests can name a target's parameters).
2. A working database and run state per target.
3. The target named in the run record, status stream, lake commit metadata and notify body, through the existing scrubbing path.
4. `retry.max_backoff_sec`, jitter, and transient-only retry by default with `retry.on: any` to opt out. This changes behaviour for existing Protocols, so it is a separate pull request with a changelog note.
5. A "Running arc in production" doc: targets, the run contract, scheduler recipes, the backfill parameter pattern, promotion by commit.

## Calls made on the author's behalf

- Stopped at this document rather than building: every recommendation sets what arc offers, which is the author's call.
- Placed targets in the manifest rather than a per-machine file, on the standing "no local-only features" principle.
- Treated scheduling as out of the engine, on the earlier ruling that scheduled runs are the managed offering.
- Read the comparison tools' behaviour from general knowledge of their current releases, without re-reading their documentation for this draft; a build that copies a specific behaviour should check it first.

## Open questions for the author

1. **Targets.** Named targets in `arcform.yaml` as above (recommended); a per-machine profiles file outside the project, as dbt does; or keep today's credential switch and add nothing.
2. **A schedule hint.** No schedule in the manifest, scheduling documented as recipes (recommended); or a declarative `schedule:` that arc validates and records but never runs, for a managed service to read.
3. **Retries.** Transient-only retry by default, with jitter and a cap (recommended, a behaviour change); or keep retrying every failure and add only jitter and a cap.
4. **Backfills.** Defer until a period-loading Protocol needs one (recommended); or add a built-in `arc backfill` over a date range now.
