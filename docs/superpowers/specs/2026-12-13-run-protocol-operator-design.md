# Running Another Protocol as a Step (`run_protocol@1`)

## Intent and why

Protocols currently share logic by pointing steps at files in sibling folders through relative paths (for example `../hts/models/outline.sql`, `../naics/models/load.sql`, and shared contract SQL under `../../contracts/`). Those relative paths break as soon as a Protocol runs standalone in its own folder, such as a copy fetched from a registry or unpacked from an archive.

Arcform does not ship a macro library; reusable analysis lives either in described catalogue operations (when explorers use it regularly) or in standalone Protocols. Allowing a step to invoke another Protocol by reference (a local folder path or a registry reference) and take back its declared outputs keeps shared logic DRY while making every shared piece a self-contained, versionable Protocol. It also provides the reusable-workflow (`control.subflow`) capability for explorers, following the isolated sub-workflow model of Dagu (`action: dag.run`), KNIME Components (`Container Input/Output`), and Apache Airflow's post-`SubDagOperator` decoupled runs.

## Goals, non-goals, and anti-goals

### Goals

- **Invoke a child Protocol as a typed step (`op: run_protocol@1`).** Pass string parameters, zero-copy input files, and explicitly named secrets into the child, and receive its declared `outputs:` files and check outcomes back.
- **Strict isolation by default.** Run the child in its own working DuckDB database and isolated per-step workspace with its own run ID linked from the parent's run log. Never leak parent dotenv or arbitrary process environment variables into the child, and never accidentally trigger a child's publishing steps.
- **Explicit child interface (`inputs:` alongside `params:` and `outputs:`).** Let a child Protocol declare the input files it accepts in `arcform.yaml`, mirroring `outputs:`, so both transform Protocols and check-only Protocols (such as shared contract checks) work over the same file-and-parameter boundary.
- **Static asset graph and accurate staleness.** Declare all parent-side reads and produces statically at manifest load time so ordering, one-writer-per-file checks, `arc protocol read`, and `arc test` work without executing or fetching the child. Automatically re-run the parent step whenever any authored file in the child, any parameter, any input file, or any output file changes.
- **Local paths working now, registry references ready behind a seam.** Execute local folder paths end to end in this build; parse and validate registry references (`<namespace>/<name>[@<revision>]`) behind a clean resolver trait so the index-backed registry resolver and lockfile plug in later without changing manifest syntax.

### Non-goals

- **Registry index fetching and lockfile persistence.** Fetching `<namespace>/<name>[@<revision>]` from Meridian's registry index and writing the resolved commit to a lockfile belong to the registry reference resolver work; this build validates the grammar and routes through a resolver seam that fails cleanly until that resolver lands.
- **Per-row or fan-out invocation.** Running a child once per row or item is a separate fan-out feature, out of scope here.
- **Inline multi-document sub-workflows.** A child is always a separate Protocol folder or registry reference, never an inline YAML document after `---`.
- **Shared-database execution or table outputs.** Parent and child never share a DuckDB database file; data crosses the boundary as files (for example Parquet or JSON) and scalar parameters.
- **Desktop authoring UI.** Brightfield's step form for `run_protocol@1` is separate work in the desktop app, consuming `arc operator describe` and the shared operator-step authoring path.
- **Migrating downstream dataset Protocols.** Moving shared files in `open-analytics` is separate work in that repository (recorded rollout order below: HTS outline, then NAICS load, then `contracts/`).

### Anti-goals

- **Accidental child publishing.** Running `arc run --publish` on a parent Protocol must never silently publish a child dataset Protocol (such as `census/naics_2022`) to a live lake as a side effect.
- **Secret leakage.** A parent's dotenv values or unrelated process environment secrets (such as R2 write keys) must never reach a child step that did not explicitly receive those names.
- **Copying multi-GB Parquet files on disk.** Passing an existing Parquet file into a child or handing a child's exported Parquet back to the parent must be zero-copy on the same filesystem.
- **Mutating the child's source folder.** Running a local sibling Protocol or a cached registry Protocol must never write `build/`, a database, or logs into the child's source directory.
- **Silent staleness.** Editing a child's `arcform.yaml`, SQL model, or check file must invalidate the calling parent step on the next run.
- **Buried child failures.** A failing check or step inside a child must surface the child Protocol name, failing child step name, risk line (for checks), and child run log path in the parent's terminal output and run log.

## Constraints

- **Sandboxed desktop edition parity.** The operator must work in both the standard CLI and the sandboxed desktop edition, where `arc` may spawn its own bundled binary (as `arc test` and `arc mcp`'s `protocol_run` already do) and cannot rely on external shell tools.
- **Static `Operator::assets`.** `Operator::assets(&self, with: &Value)` runs synchronously at manifest load time without opening databases, executing children, or touching the network.
- **Path containment and secret scrubbing.** All path checks must canonicalise existing path prefixes and refuse traversal out of the allowed root. All new run-log fields and forwarded secret values must pass through `public_record` scrubbing in `src/runner.rs`.
- **Single outcome across run records.** The DuckDB state table, parent run log (`<run_id>.json`), `.jsonl` status stream, and `run.checks` counts must agree on step outcome and check totals.
- **Contract compatibility.** New fields on `StepEntry` in `src/contract.rs` must be optional and default cleanly on read so the run contract stays on `b5/1`.

## Approaches considered

Three ways of building nested Protocol execution were evaluated:

1. **Approach A: `op: run_protocol@1` Rust operator + small engine hooks (Chosen).** Uses the existing `op:` / `with:` step arm (matching Dagu's `action: dag.run` + `with:`), spawning `arc run` in an isolated per-step workspace with small engine hooks for top-level `inputs:`, child authored-file hashing in `op_config_hash`, run-log `child_run` linking and check bubbling, and `arc test` integration. Trades two extra lines of YAML (`op: run_protocol@1` and `with:`) for full reuse of `op:` validation, `AssetGraph`, `arc operator describe|record`, `arc mcp`, and desktop operator-step authoring without introducing a sixth `StepKind` across the codebase.
2. **Approach B: Dedicated top-level step arm (`call:` or `protocol:`) (Rejected).** Adds a new step arm beside `sql:`, `op:`, `command:`, `check:`, and `measure:`. Saves two lines of indentation in YAML and avoids adding a config-hash hook on `Operator`, at the cost of a new `StepKind` across manifest parsing, editing, reading, tree checks, contracts, CLI, MCP, and a bespoke desktop authoring form.
3. **Approach C: In-process DAG expansion / inlining child steps into the parent DAG (Dropped).** Expands child steps directly into the parent graph and database, like dbt `ephemeral` or Airflow `TaskGroup`. Violates the isolated-database boundary, causes table-name and step-state collisions, and cannot support non-DuckDB child Protocols.

Approach A was selected.

## Design

### 1. Child Protocol `inputs:` declaration

Add an optional top-level `inputs:` map to `Manifest` (`IndexMap<String, InputSpec>`, omitted when empty during serialisation), mirroring `params:` and `outputs:`:

```yaml
name: hts_outline
engine: duckdb
inputs:
  hts_json:
    path: build/hts.json
    required: true        # optional, defaults to true
outputs:
  - build/hts_outline.parquet
  - build/hts_levels.parquet
```

Rules for `inputs:`:

- **Slot names** match `[a-z][a-z0-9_]*` (same identifier discipline as step and parameter names) so they map cleanly to `ARC_INPUT_<UPPER>` environment variables and CLI flags.
- **`path`** is a relative path inside the Protocol folder. `Manifest::validate` applies the same safety rules as `outputs:`: refuse empty paths, absolute paths, `.` or `..` components, paths under `build/.arcform/`, and duplicate paths across `inputs:`.
- **One writer per file:** `Manifest::validate` refuses an `inputs:` path that any step in the same manifest declares as a produced file (`step.produces:`, operator `OpAssets::produces`, or top-level `assets:`). An input slot is supplied from outside the Protocol.
- **Optional `kind`:** defaults to `file`; `directory` may be declared when an input slot expects a folder.
- **Standalone execution (`arc run --input NAME=PATH`):** `arc run` gains a repeatable `--input NAME=PATH` flag (parsed on the first `=`, like `--param`).
  - Refuse an `--input` whose `NAME` is not declared in `inputs:`.
  - When `--input NAME=PATH` is supplied, arc verifies `PATH` exists (matching file vs directory kind), creates parent directories for `path` if needed, and links `PATH` into `<protocol_dir>/<path>` without copying bytes (hardlink for files on the same filesystem, symlink fallback across filesystems or for directories). Arc also sets `ARC_INPUT_<NAME_UPPER>` to the resolved path in step environments.
  - When `--input` is omitted for a declared slot: if a file (or directory) already exists on disk at `<protocol_dir>/<path>` (for instance a checked-in sample or an `arc test` fixture), the run uses it; otherwise, if `required: true`, `arc run` refuses before any step runs, naming the missing input slot and its expected path.
- **Lineage (`AssetGraph`):** Declared `inputs:` paths are recognised as external inputs (not missing upstream producers) and participate in `produced_artifact_hash` / external-read hashing so a step reading an input file re-runs whenever the supplied file's contents change.

### 2. Parent step configuration (`op: run_protocol@1`)

Register `run_protocol` at version `1.0.0` in `src/operator.rs`'s `catalog()` with a closed JSON Schema for `with:`:

```yaml
steps:
  - name: hts_outline
    op: run_protocol@1
    with:
      protocol: ../hts_outline
      params:
        year: "2026"
      inputs:
        hts_json: build/hts.json
      outputs:
        build/hts_outline.parquet: build/hts_outline.parquet
        build/hts_levels.parquet: build/hts_levels.parquet
      secrets:
        - CENSUS_API_KEY
      allow_publish: false
```

Fields in `with:`:

- **`protocol` (required string):** Target child Protocol. Either a local folder path starting with `./` or `../`, or a registry reference `<namespace>/<name>[@<revision>]` (see Section 3).
- **`params` (optional map of string to string):** Parameters forwarded to the child as `--param=KEY=VALUE`.
- **`inputs` (optional map of child input slot name to parent relative path):** Files or directories from the parent folder handed into the child's declared `inputs:` slots. Parent paths must be safe relative paths inside the parent folder (refuse absolute paths, `..`, and `build/.arcform/`).
- **`outputs` (optional map of child declared output path to parent destination path):** Maps each needed path from the child's top-level `outputs:` list to a destination path inside the parent folder. May be empty or omitted (for example when calling a check-only Protocol such as `contracts/`). Parent destination paths must be safe relative paths inside the parent folder (refuse absolute paths, `..`, `build/.arcform/`, and duplicate destinations).
- **`secrets` (optional list of strings):** Names of environment variables to forward from the parent into the child (names only, never values). Each name must be a valid environment variable identifier (`[A-Za-z_][A-Za-z0-9_]*`), must not start with `ARC_`, and must not name reserved runtime variables (`PATH`, `HOME`, `TMPDIR`, `LD_LIBRARY_PATH`, `DYLD_LIBRARY_PATH`, `DUCKDB_AGENT_MODE`).
- **`allow_publish` (optional boolean, default `false`):** Controls whether the child's `publishes()` steps execute. Always forced `false` during `arc test`.

Static asset declaration (`Operator::assets`):

- Every parent path in `with.inputs` is recorded via `record_reads` (with `AssetKind::File`, or `AssetKind::Directory` if the path ends with `/`).
- Every parent destination in `with.outputs` is recorded via `record_produces` (with `AssetKind::File`, or `AssetKind::Directory` if the path ends with `/`).
- `Operator::assets` validates the `protocol` grammar, all path safety rules, `secrets` identifier rules, and duplicate output destinations at manifest load time, without touching the filesystem or network.

Runtime boundary validation (before spawning the child):

- Load and validate the resolved child `Manifest`.
- Refuse if any key in `with.inputs` is not declared in the child's `inputs:`.
- Refuse if any `required: true` slot in the child's `inputs:` is missing from `with.inputs`.
- Refuse if any key in `with.outputs` is not listed in the child's top-level `outputs:` (normalised lexically). A parent may request a subset of the child's `outputs:`, never an undeclared internal file.
- Refuse if any key in `with.params` is not declared in the child's `params:`.

### 3. Protocol reference grammar and resolver seam

Disambiguate local paths from registry references syntactically, with zero filesystem sniffing:

- **Local folder path:** starts with `./` or `../` (for example `./helpers/clean`, `../hts_outline`). Resolved relative to the parent Protocol directory, canonicalised, and verified to contain a regular `arcform.yaml`. Absolute filesystem paths are refused as non-portable.
- **Registry reference:** anything not starting with `./` or `../`. Parsed as `<namespace>/<name>` or `<namespace>/<name>@<revision>`:
  - `<namespace>` and `<name>` each match `[a-z][a-z0-9_]*`. Bare names without a namespace are refused in manifest files (namespace is always written out in files).
  - When `@<revision>` is present, it must be non-empty and must not be an abbreviated hexadecimal commit hash (7 to 39 hex characters are refused; 40 lowercase hex characters represent an exact commit pin; `latest` means the default branch; other valid git branch/tag names are accepted).

Define a `ProtocolResolver` trait returning a `ResolvedProtocol`:

- `source_dir: PathBuf` (read-only directory holding the child's authored files)
- `canonical_id: String` (canonical directory path for local refs, or `<namespace>/<name>@<commit>` for registry refs, used for cycle detection)
- `revision: Option<String>` (commit hash for registry refs, `None` for local paths)
- `source_hash: String` (deterministic SHA-256 over the child's authored file tree)

Implementations in this build:

- **`LocalProtocolResolver`:** Resolves `./` and `../` paths end to end.
- **`RegistryProtocolResolver`:** Validates the reference grammar and returns a clear structured error stating that registry reference resolution is not yet enabled (waiting for the index-backed registry resolver and lockfile). Once that resolver lands, it implements this trait with no manifest or operator schema changes.

### 4. Isolated execution workspace and zero-copy file exchange

The child Protocol runs in an isolated per-step workspace inside the parent's `build/.arcform/` tree so the child's source directory (whether a sibling folder in git or a read-only registry cache) is never modified:

- **Isolated execution workspace and zero-copy file exchange:** When resolving local relative `protocol:` paths inside a nested child Protocol `B` running in `work/`, resolve `./` and `../` against `B`'s original `source_dir` (passed via an internal `--source-dir` / `ARC_SUBFLOW_SOURCE_DIR` context) rather than `work/`, so multi-hop local subflows (`A -> B -> C`) and cycles (`A -> B -> A`) resolve accurately. Registry-cached children refuse `../` escapes out of their cached root.
- **Workspace paths:**
  - `build/.arcform/subflows/<step_name>/work/` (working directory for the child run)
  - `build/.arcform/subflows/<step_name>/db/` (passed as `ARCFORM_DB_DIR` for children without explicit `db:`)
- **Mirroring authored files into `work/`:** Before invoking the child, synchronise regular authored files from `source_dir` into `work/` (skipping `build/`, `.git/`, `protocol-versions.jsonl`, and `.env*`), preserving `work/build/` across runs so unchanged internal child steps (such as fetches) keep their incremental state unless `--force` is passed. Remove stale authored files in `work/` that were deleted from `source_dir`. When `--force` is active on the parent run, pass `--force` to the child.
- **Zero-copy input linking:** For each `(slot, parent_rel)` in `with.inputs`, resolve and canonicalise `parent_dir.join(parent_rel)` (verifying it stays inside `parent_dir` and exists), then pass `--input <slot>=<canonical_parent_path>` to the child `arc run`. Inside `work/`, the child links `<work>/<child_input_path>` to `<canonical_parent_path>` without copying bytes (hardlink on the same filesystem for files, symlink fallback for cross-filesystem or directories). Before linking, unlink any previous link at `<work>/<child_input_path>` so prior targets are never mutated.
- **Zero-copy output hand-back:** After the child exits 0, read the child's run log (`work/build/.arcform/runs/<child_run_id>.json`) and verify every requested output in `with.outputs` is present in `contract.outputs` and resolves inside `work/`. Hand each output to `parent_dir.join(parent_dest)` via atomic `rename` on the same filesystem (with parent directories created first, and copy-plus-unlink fallback only across filesystems). Moving the finished output out of `work/` is zero-copy and avoids any hazard of a future child run mutating a hardlinked parent file in place.

### 5. Subprocess execution, secrets, publishing, and cycle guard

- **Subprocess binary:** Spawn `arc run` using the running executable (sharing the `arc_executable()` helper in `src/shell.rs` so both installed binaries and `cargo test` resolve the `arc` binary beside the harness). Apply remaining parent step timeout (`ctx.timeout`).
- **Clean environment:** Start with `Command::env_clear()` and pass only the minimal runtime environment required for `arc` and its tools (`PATH`, `HOME`, `TMPDIR`, `ARC_DUCKDB_BIN`, `FINETYPE_BIN`, `ARCFORM_ASSETS_DIR`, `ARCFORM_DB_DIR`, `NO_COLOR`, `ARC_SUBFLOW_STACK`, `ARC_SUBFLOW_DEPTH`, plus `ARC_TEST_OFFLINE` when running inside `arc test`). Never pass the parent's `dotenv` map or unrelated parent process environment variables.
- **Explicit secret forwarding (`with.secrets`):** For each name in `with.secrets`, look up the value in `ctx.dotenv` first, then the parent's process environment (`std::env::var`), matching arcform's credential precedence. If any listed variable is missing or empty, fail the step before spawning the child, naming only the variable name. Pass resolved `(name, value)` pairs into the child's environment, and register those values with the parent run's secret scrubber so `public_record` scrubs them from the parent's published run log as well.
- **Publishing and notification control (`allow_publish`, child `notify:`):**
  - Add hidden internal flags `--no-publish` and `--no-notify` on `arc run`.
  - When `allow_publish` is `false` (the default) or when running inside `arc test`, invoke the child with `--no-publish`, which causes the child runner to skip every step where `op.publishes()` is `true` (recording those steps as skipped with reason `child_publish_disabled`) and never sets `ARC_PUBLISH=required`.
  - When `allow_publish` is `true` (outside `arc test`), omit `--no-publish`, and forward `--publish` to the child if the parent run itself has `ARC_PUBLISH=required`.
  - Always pass `--no-notify` to child runs so a standalone child declaring `notify:` neither emits spurious missing-webhook-variable warnings under the clean environment nor fires duplicate webhooks; the parent run owns end-of-run notification.
- **Cycle and depth guard:** Maintain `ARC_SUBFLOW_STACK` (newline- or unit-separator-delimited canonical IDs of active Protocols, starting with the parent's own canonical directory) and `ARC_SUBFLOW_DEPTH` (unsigned integer, max depth `16`). Before spawning, refuse if the child's `canonical_id` is already in `ARC_SUBFLOW_STACK` (printing the full cycle path `A -> B -> A`) or if `depth >= 16`.

### 6. Staleness and config hashing

Extend the `Operator` trait with two hooks:

```rust
fn always_runs_for(&self, _with: &Value) -> bool {
    self.always_runs()
}

fn extra_config_hash(&self, _with: &Value, _dir: &Path) -> Option<String> {
    None
}
```

Update `always_runs(step)` and `op_config_hash(step, dir)` in `src/runner.rs` to call `always_runs_for` and fold in `extra_config_hash` when present:

- **`always_runs_for` on `run_protocol@1`:** Returns `true` when `with.outputs` is empty (check-only Protocols such as `contracts/`, matching arcform's standing invariant that `check:` steps produce nothing a file hash can certify and run on every run without cascading staleness downstream) OR when `with.allow_publish` is `true` (matching `ducklake_write`/`ducklake_publish`, so a dry run followed by `arc run --publish` never silently skips live child publishing).
- **Transitive authored-tree hashing (`extra_config_hash`):** For `run_protocol@1`, resolve the child Protocol and compute a deterministic SHA-256 over the child's authored file tree (all regular files under `source_dir` sorted by relative path, skipping `build/`, `.git/`, `protocol-versions.jsonl`, and `.env*`), plus recursively fold in the `extra_config_hash` of any nested local `run_protocol@1` steps declared in the child's manifest (with cycle protection and the nesting depth cap). Editing `C` in `A -> B -> C` therefore invalidates `A`.

Combined with arcform's existing checks:

- Any change to `with:` (`protocol`, `params`, `inputs`, `outputs`, `secrets` names, `allow_publish`) changes `op_config_hash`.
- Any edit to any authored file in the child Protocol or any transitive local child changes `extra_config_hash`.
- Any change to a parent input file in `with.inputs` or output file in `with.outputs` changes `upstream_input_hash` / `produced_artifact_hash`.
- For data-producing subflows (`with.outputs` non-empty and `allow_publish: false`), when all match and the step previously succeeded, the parent skips `run_protocol@1` as fresh without spawning a child process (and a skipped step contributes zero checks to that run, matching `StepEntry.check`). When `--force` is passed to the parent, the step runs and passes `--force` to the child. (Note: a child containing its own remote `http_fetch` steps re-checks those URLs when the child runs, such as under `--force` or an input/config change; cross-Protocol remote freshness probing is left for later if needed.)

### 7. Run log linking, check bubbling, and error surfacing

- **`StepOutput` and `StepEntry`:** Extend `StepOutput` (in `src/engine.rs`) with an optional `child_run: Option<ChildRunInfo>` and add the matching optional field to `StepEntry` (in `src/contract.rs`, `#[serde(default, skip_serializing_if = "Option::is_none")]`, preserving `contract_version: "b5/1"`):

```json
{
  "protocol": "../contracts",
  "protocol_name": "contracts",
  "revision": null,
  "source_hash": "e3b0c442...",
  "run_id": "20261213-112000-abcd",
  "log_path": "build/.arcform/subflows/run_contracts/work/build/.arcform/runs/20261213-112000-abcd.json",
  "outcome": "error",
  "checks": { "passed": 9, "warned": 1, "failed": 1 },
  "flagged_checks": [
    {
      "name": "check_code_list_unique",
      "success": false,
      "severity": "error",
      "risk": "code list publishes duplicate codes",
      "violation_count": 3,
      "sample_columns": ["code"],
      "sample": [["111110"]],
      "error": null
    }
  ],
  "failed_step": "check_code_list_unique"
}
```

- **Check bubbling across all surfaces:**
  - `child_run.flagged_checks` carries full `CheckSection`-compatible fields (`name`, `success`, `severity`, `risk`, `violation_count`, `sample_columns`, `sample`, `error`), so every reader sees the same structure as a top-level `check:` step.
  - Fold every executed `run_protocol@1` step's `child_run.checks` counts into the parent run's `run.checks` summary.
  - Wire `child_run.flagged_checks` (with names prefixed `<parent_step>/<child_step>`) into every consumer of `run.checks` so no surface contradicts another: end-of-run terminal output, plain-text `arc runs show`, `notify::checks_json` (which drives `arc runs show --checks --json` and MCP `run_checks`), and `notify::payload`'s `failed_checks`.
- **Failure reporting:** Even when the child exits non-zero, read its run log (if written), attach `child_run` to the failed `StepEntry` so the parent run log and `.jsonl` status stream agree on the failure, and build the `Error::StepFailed` message from the child's failing step name, risk line (if a check), error summary, and relative `log_path`. Fall back to the child process's exit code and stderr tail if no child run log was written.
- **Scrubbing:** Ensure `public_record` scrubs `child_run` fields identically to top-level `StepEntry.check` (redacting `sample` and `sample_columns` when `check_samples: false`, replacing `error` with `PUBLISHED_CHECK_ERROR`, scrubbing forwarded secret values, and verifying `log_path` stays relative to the parent directory with no home-directory leakage).

### 8. `arc test` integration

- **Standalone `arc test` on a Protocol that declares `inputs:`:** Extend `protocol_test::plan_test` so a key in `tests.yaml`'s `fixtures:` map may also target a declared `inputs:` slot name or its declared `path` (after step names and produced output paths). `plan_test` places the fixture at `<copy>/<input.path>` after `ProtocolCopy::make` strips `build/`, and applies any `break:` SQL mutations to it exactly as for step fixtures. This lets standalone child Protocols such as `hts_outline` and `contracts/` keep full `arc test` coverage with `break:` tests and no new `tests.yaml` top-level key.
- **Fixturing a `run_protocol@1` step in a parent's `tests.yaml`:** Because `Operator::assets` declares `with.outputs` as produced files, `protocol_test::plan_test` naturally allows a test in `tests.yaml` to fixture a `run_protocol@1` step (by step name when it has one output, or by output path when it has several), removing the step from the test copy and placing the fixture files directly.
- **Running a child live in `arc test`:** When a `run_protocol@1` step is not fixtured:
  - `plan_test` inspects local child manifests recursively (with cycle detection) and refuses the test if the child contains any unfixtured network ingress (`op.ingress()` or SQL remote URL reads), preserving `arc test`'s offline guarantee.
  - Because `arc test` copies the parent Protocol into a scratch folder beside the parent, relative `./` and `../` child paths in the parent copy resolve against the original parent directory (via the same `--source-dir` mechanism used for nested children) so local sibling paths keep resolving during tests, while enforcing that the child writes only inside the test copy's `build/.arcform/subflows/` workspace.
  - Child publishing and child notifications are always disabled during `arc test` (`--no-publish` and `--no-notify`), even if `allow_publish: true` is written in the manifest.

### 9. Downstream rollout order (separate repository)

Once this build lands in `arcform`, migrate shared files in `open-analytics` in ascending risk order (tracked under its own issues):

1. **HTS outline:** Extract `usitc/hts_outline` and call it from `hts` and `schedule_b` (2 callers, simplest data-producing shape).
2. **NAICS load:** Call `census/naics_2022` (or a shared NAICS load Protocol) from `naics_2017_to_2022` and `naics_2022_titles` (validates skipping a child's `publish` step under `--publish` and fixturing a child step in `arc test`).
3. **`contracts/`:** Convert the shared contract checks and policy files into a callable validation Protocol used across all 15 dataset Protocols (validates `inputs:` zero-copy Parquet passing and check-summary bubbling at full fan-in).

## What is left to the builder

- Internal Rust module layout (for example `src/operator/run_protocol.rs` plus a shared subflow helper module).
- Exact Rust struct definitions and helper signatures for `InputSpec`, `ProtocolResolver`, `ResolvedProtocol`, and `ChildRunInfo`.
- Exact mechanics of hardlink-with-symlink-fallback and workspace file synchronisation across macOS and Linux.
- Exact wording of CLI flags, error diagnostics, and terminal output formatting consistent with `src/terminal.rs`.
- Test suite organisation (unit tests, end-to-end tests with real DuckDB via `arc` binary, `arc test` tests, and `python3 -I scripts/check_wiring.py`).
- Updating `docs/ARCHITECTURE.md` and operator reference docs when the build folds in.

## Calls made on Hugh's behalf

- **Local vs registry disambiguation:** Local folder paths must start with `./` or `../`; anything else is parsed as a registry reference `<namespace>/<name>[@<revision>]`. This avoids filesystem-sniffing ambiguity (such as a local subfolder shadowing a registry namespace).
- **Isolated workspace mirroring under `build/.arcform/subflows/<step>/work/`:** Mirroring the child's authored files into a persistent per-step workspace keeps the child's source directory completely untouched (working identically for sibling git folders and read-only registry caches) while letting internal child steps stay incremental across runs.
- **Atomic rename for outputs:** Moving finished declared outputs out of `work/` into the parent's destination paths is zero-copy on the same filesystem and avoids any hazard of a future child run modifying a hardlinked parent file in place.
- **Whole authored-tree hashing for staleness (transitive):** Hashing every regular authored file in the child folder (excluding `build/`, `.git/`, `protocol-versions.jsonl`, and `.env*`), recursively across nested local `run_protocol@1` children, ensures edits to any child or grandchild SQL model or check file always rerun the parent step.
- **Always-run rule for zero-output and publishing subflows:** `run_protocol@1` returns `always_runs_for == true` whenever `with.outputs` is empty (check-only Protocols like `contracts/`, matching `check:` steps so `run.checks`, `--fail-on-warn`, and `notify:` stay truthful on every run) or `with.allow_publish` is `true` (matching `ducklake_write`/`ducklake_publish` so toggling `--publish` never silently skips publishing).
- **Consistent check bubbling across all surfaces:** `child_run.flagged_checks` carries full `CheckSection`-compatible fields (scrubbed identically by `public_record`) and flows into `notify::payload`, `arc runs show --checks --json`, MCP `run_checks`, and terminal output so no surface disagrees with `contract.run.checks`.
- **Suppressing child `notify:` webhooks:** Child runs always pass `--no-notify` so calling a standalone notifying Protocol never produces missing-variable warnings or duplicate webhooks.
- **Nesting depth cap of 16:** In addition to exact cycle detection (`ARC_SUBFLOW_STACK`), cap nesting depth at 16 to prevent runaway recursion, resolving nested local `./`/`../` paths against each child's original `source_dir` while refusing `../` escapes from registry-cached children.
- **Standalone `--input` fallback and `tests.yaml` `fixtures:` support:** When a standalone `arc run` omits `--input`, an existing file at the input slot's declared `path` satisfies it; in `tests.yaml`, `fixtures:` keys also match declared `inputs:` slot names or paths (with `break:` support) so standalone child Protocols stay testable with `arc test`.
- **Offline and no-publish enforcement in `arc test`:** Local child Protocols run live inside `arc test` are checked recursively for network ingress and always run with `--no-publish` and `--no-notify` regardless of `allow_publish`.
