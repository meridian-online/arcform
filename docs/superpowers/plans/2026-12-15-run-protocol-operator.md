# `run_protocol@1` Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Add top-level Protocol `inputs:`, standalone `arc run --input NAME=PATH`, and a typed `op: run_protocol@1` Rust operator that invokes another Protocol in an isolated workspace with zero-copy file exchange, transitive staleness hashing, check bubbling, secret scrubbing, and `arc test` integration.

**Architecture:** Shared subflow mechanics (reference grammar, `ProtocolResolver` trait, workspace mirroring, transitive authored-tree hashing, zero-copy linking/hand-back, and cycle/depth stack handling) live in `src/subflow.rs`, while the `run_protocol@1.0.0` operator lives in `src/operator/run_protocol.rs` behind two small `Operator` hooks (`always_runs_for`, `extra_config_hash`). Top-level `inputs:` and internal run overrides (`--input`, `--no-publish`, `--no-notify`, `--source-dir`, `--db`) plug into `src/manifest.rs`, `src/asset.rs`, `src/cli.rs`, and `src/runner.rs`; `ChildRunInfo` and `Error::ChildRunFailed` keep run logs, `.jsonl` streams, `run.checks`, `notify`, `runs show`, MCP `run_checks`, and `public_record` in lockstep.

**Tech Stack:** Rust (edition 2024), Clap, Serde/YAML/JSON, `indexmap`, `semver`, `sha2`, DuckDB 2.0.1 (`duckdb` crate + CLI), `python3 -I scripts/check_wiring.py`.

**Spec:** `docs/superpowers/specs/2026-12-13-run-protocol-operator-design.md`

## Global Constraints

- **Public repository hygiene:** No private planning terms, private repo names, issue IDs, local paths, or other companies' product names in branch names, commit messages, PR text, or surviving tracked files.
- **Contract version stays `b5/1`:** Every new field on `StepEntry` (`child_run: Option<ChildRunInfo>`) uses `#[serde(default, skip_serializing_if = "Option::is_none")]`.
- **Single outcome across run records:** DuckDB run state, `<run_id>.json`, its published copy (`public_record`), `.jsonl` status stream, `run.checks`, `notify::checks_json`, `notify::payload`, `arc runs show`, and MCP `run_checks` must agree on step outcome and check totals on both success and failure.
- **Paths stay inside their root:** Always canonicalise the existing prefix of a path and verify it stays under the canonicalised root before creating, mirroring, linking, renaming, or deleting files. Reuse one shared lexical path validator across `outputs:`, `inputs:`, and `with.outputs`.
- **Step workspace isolation:** Never interpolate raw `step.name` into a path; derive `<sanitised-slug>-<12-hex-sha256-of-step-name>` under `build/.arcform/subflows/`. Isolate every child database unconditionally under `.../db/<child_name>.duckdb` via hidden `--db` and exclude declared `db:` / `targets.*.db` (plus `.wal`) from mirroring, stale-file cleanup, and hashing.
- **Clean environment and secret scrubbing:** Spawn child `arc run` with `Command::env_clear()` plus only the explicit runtime allowlist (`PATH`, `HOME`, `TMPDIR`, `LD_LIBRARY_PATH`, `DYLD_LIBRARY_PATH`, `ARC_DUCKDB_BIN`, `FINETYPE_BIN`, `FINETYPE_DUCKDB_EXT`, `ARCFORM_ASSETS_DIR`, `ARCFORM_ASSETS_CATALOGUE`, `ARCFORM_FETCH_CACHE`, `ARCFORM_DB_DIR`, `ARCFORM_OFFLINE`, `NO_COLOR`, `ARC_SUBFLOW_STACK`, `ARC_SUBFLOW_DEPTH`, `ARC_SUBFLOW_SOURCE_DIR`). Forward `with.secrets` (dotenv then process env, fail if missing/empty, forbid `ARC_*` and reserved vars) and pass their values into `public_record`.
- **Determinism:** Use `BTreeMap` / `BTreeSet` / `IndexMap` on every order-bearing path (file-tree hashing, mirroring, check ordering, schema keys).
- **Wiring and contract tests stay green:** Update `tests/public_surface.rs`, `tests/operation_catalogue.rs`, `operators/run_protocol/README.md`, and run `python3 -I scripts/check_wiring.py`.

## Review Focus

1. **Nested subflow staleness (`A -> B -> C`) with `B` running inside `A`'s `work/`:** Editing a file in `C` must invalidate `A`, and when `A` re-runs `B` without `--force`, `B` must resolve `../C` against `B`'s `--source-dir` (not `work/`) and re-run its `call_c` step rather than skipping as fresh. Pinned in Task 2, Task 4, and Task 6.
2. **Failed child check under parent `defaults.retry`:** A child Protocol that fails an error-severity `check:` must halt immediately without retrying (`retryable: false`), record `child_run` on the parent's failed `StepEntry`, and fold the child's check counts into `parent.run.checks` and `notify` outputs. Pinned in Task 4 and Task 6.
3. **Standalone `--input NAME=PATH` pointing at the slot's own path:** Running `arc run --input raw=build/raw.csv` when `build/raw.csv` is already the target path must detect same-file identity and skip unlink+link so the user's file is never deleted. Pinned in Task 1 and Task 6.
4. **Re-run handing back a directory output over a non-empty destination:** Re-running a parent whose child declares a directory output must replace the existing non-empty parent destination directory without POSIX `ENOTEMPTY`. Pinned in Task 2 and Task 6.
5. **Child declaring explicit `db:` outside `build/` (for example `db: local.duckdb`) or `../escape.db`:** Running it via `run_protocol@1` must isolate the DB under `build/.arcform/subflows/<step_key>/db/`, never touch or hash `source_dir/local.duckdb`, and never delete the child's incremental DB on re-run. Pinned in Task 2, Task 3, and Task 6.

---

## File Structure

- `src/manifest.rs` — `InputKind`, `InputSpec`, `Manifest::inputs`, shared `validate_relative_output_paths`, `inputs:` validation and one-writer-per-file check against producers.
- `src/state.rs` — `SkipReason::ChildPublishDisabled`.
- `src/asset.rs` — recognise `Manifest::inputs` paths as external inputs with their `AssetKind`.
- `src/cli.rs` — `--input NAME=PATH` plus hidden `--no-publish`, `--no-notify`, `--source-dir`, `--db` on `Commands::Run`.
- `src/subflow.rs` (new) — reference grammar, `ProtocolResolver` trait (`LocalProtocolResolver`, `RegistryProtocolResolver`), safe workspace keys & containment checks, DB exclusions, authored-file mirroring, transitive authored-tree hashing, zero-copy file/dir linking & hand-back, cycle/depth helpers.
- `src/contract.rs` — `ChildRunInfo`, optional `StepEntry.child_run` / `StepOutcome.child_run`, recursive `extract_flagged_checks`, folding `child_run.checks` into `run.checks`, and unified `collect_all_checks`.
- `src/engine.rs` — `StepOutput.child_run: Option<ChildRunInfo>`.
- `src/error.rs` — `Error::ChildRunFailed` (exit code 2).
- `src/shell.rs` — expose `pub(crate) fn arc_executable() -> PathBuf`.
- `src/operator.rs` — `ExtraConfigHash`, `Operator::always_runs_for`, `Operator::extra_config_hash`, extended `OpContext`, and `run_protocol` catalogue/schema/description/test registration.
- `src/operator/run_protocol.rs` (new) — `RunProtocolConfig`, `RunProtocol`, boundary checks, clean subprocess invocation, secrets forwarding, output hand-back, child contract extraction, `plan()`.
- `operators/run_protocol/README.md` (new) — operator overview and generated Reference section.
- `src/runner.rs` — `RunOverrides`, input staging and `ARC_INPUT_*`, `--no-publish`/`--no-notify`/`--source-dir`/`--db`, `always_runs_for`, `op_config_hash` with `ExtraConfigHash`, `ChildRunFailed` retry/recording, `forwarded_secrets` + `child_run.flagged_checks` scrubbing in `public_record`.
- `src/notify.rs` — include prefixed `child_run.flagged_checks` in `write_flagged`, `write_run`, `checks_json`, and `payload`.
- `src/protocol_test/plan.rs` — `fixtures:` matching for `inputs:` slots/paths, recursive offline/write-containment inspection of live `run_protocol@1` children.
- `src/protocol_test/fixture.rs` — `Format::Parquet` round-trip support (`read_parquet` / `COPY ... (FORMAT parquet)`).
- `src/protocol_test/run.rs` — pass `--source-dir`, `--no-publish`, `--no-notify`, and `ARCFORM_OFFLINE=1` to child `arc run`.
- `tests/public_surface.rs`, `tests/operation_catalogue.rs`, `skills/building-and-checking-a-protocol/references/step-kinds.md`, `docs/ARCHITECTURE.md` — sibling registrations and docs fold.
- `tests/run_protocol.rs` (new) — end-to-end integration tests with real `arc` binary and DuckDB 2.0.

---

### Task 1: Top-level `inputs:`, `AssetGraph`, and standalone `arc run --input` + run overrides

**Files:**
- Modify: `src/manifest.rs`
- Modify: `src/state.rs`
- Modify: `src/asset.rs`
- Modify: `src/cli.rs`
- Modify: `src/runner.rs`

**Interfaces:**
- Produces in `src/manifest.rs`:
  - `#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)] #[serde(rename_all = "lowercase")] pub enum InputKind { #[default] File, Directory }`
  - `#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)] pub struct InputSpec { pub path: String, #[serde(default = "default_true")] pub required: bool, #[serde(default)] pub kind: InputKind }`
  - `Manifest::inputs: IndexMap<String, InputSpec>` (`#[serde(default, skip_serializing_if = "IndexMap::is_empty")]`)
  - `pub(crate) fn validate_relative_output_paths(paths: &[String], label: &str) -> Result<()>` (refuses empty, absolute, `.`/`..` segments, bare `build`, `build/.arcform/*`, nested/overlapping paths, and duplicates)
  - `pub(crate) fn normalize_declared_path(raw: &str) -> String` (change visibility to `pub(crate)`)
- Produces in `src/state.rs`:
  - `SkipReason::ChildPublishDisabled` (serialises/displays as `"child_publish_disabled"`)
- Produces in `src/runner.rs`:
  - `#[derive(Debug, Clone, Default)] pub struct RunOverrides { pub inputs: Vec<(String, PathBuf)>, pub no_publish: bool, pub no_notify: bool, pub source_dir: Option<PathBuf>, pub db_override: Option<PathBuf> }`
  - `pub fn run_with_overrides(dir: &Path, engine: &dyn Engine, state: &dyn StateBackend, force: bool, cli_params: &[(String, String)], publish: bool, fail_on_warn: bool, assets: AssetRunOptions, target: Option<&str>, overrides: RunOverrides) -> Result<()>` (keep `run_with_options` delegating to `run_with_overrides(..., RunOverrides::default())` so all existing callers keep compiling)
- Produces in `src/cli.rs`:
  - `Commands::Run` flags: `--input NAME=PATH` (repeatable), hidden `--no-publish`, hidden `--no-notify`, hidden `--source-dir <PATH>`, hidden `--db <PATH>`

- [ ] **Step 1: Write failing unit tests in `src/manifest.rs`, `src/asset.rs`, and `src/runner.rs`**

Add tests pinning:
- `inputs_validation_accepts_file_and_directory_and_defaults_required_true` (`src/manifest.rs`)
- `inputs_validation_refuses_bad_slot_name_bad_path_duplicates_and_producer_collision` (`src/manifest.rs`: rejects `BadName`, `../x`, `/abs`, `build`, `build/.arcform/x`, duplicate paths across two slots, and collision with a step's `produces:` / `op` produces / `assets:`)
- `asset_graph_recognises_manifest_inputs_as_external_with_declared_kind` (`src/asset.rs`: verifies `AssetKind::File` and `AssetKind::Directory` for declared `inputs:`)
- `runner_stages_inputs_sets_env_handles_fallback_same_file_and_missing_required` (`src/runner.rs`: covers `--input raw=<src>` linking without copying, `ARC_INPUT_RAW` pointing to `<dir>/<input.path>` not external path, same-file `--input raw=<dir>/<input.path>` preserving contents without deleting, omitted `--input` using existing file on disk, omitted required `--input` failing before step 1, undeclared `--input` failing before step 1, wrong file-vs-dir kind failing before step 1)
- `runner_honours_no_publish_no_notify_and_db_override` (`src/runner.rs` / `src/cli.rs`: verifies `--no-publish` skips a publishing op with `SkipReason::ChildPublishDisabled` and does not set `ARC_PUBLISH`; `--db` overrides explicit `manifest.db` for BOTH `DuckDbEngine` tables AND `DuckDbStateBackend` run state, leaving no database file at `manifest.db` or in `ARCFORM_DB_DIR`)

- [ ] **Step 2: Run targeted tests to confirm they fail**

Run: `cargo test --lib manifest::tests::inputs_validation`
Expected: FAIL (missing `InputSpec` / `Manifest::inputs`).

- [ ] **Step 3: Implement `InputSpec`, `Manifest::inputs`, and shared `validate_relative_output_paths` in `src/manifest.rs`**

- Add `InputKind`, `InputSpec`, and `Manifest::inputs`.
- Refactor `validate_outputs` to call `pub(crate) fn validate_relative_output_paths(paths: &[String], label: &str) -> Result<()>` (keeping exact existing error phrasing for `"outputs"`).
- In `Manifest::validate`: validate each `(slot, spec)` with `check_protocol_name(slot)`, validate all input paths through `validate_relative_output_paths`, and verify no normalised input path appears in `declared_writers` (one-writer-per-file).
- Make `normalize_declared_path` `pub(crate)`.

- [ ] **Step 4: Add `SkipReason::ChildPublishDisabled` in `src/state.rs` and input kind recognition in `src/asset.rs`**

- Add `ChildPublishDisabled` to `SkipReason` in `src/state.rs` (handling `as_str` / `Display` / serde `"child_publish_disabled"`).
- In `src/asset.rs` (`AssetGraph::build_with_sql`), ensure any step reading a path matching a declared `manifest.inputs` entry gets the input's declared `AssetKind` (`File` vs `Directory`) when not otherwise typed, so `produced_artifact_hash` hashes external input directories as directories and files as files.

- [ ] **Step 5: Implement CLI flags in `src/cli.rs` and `RunOverrides` + staging in `src/runner.rs`**

- In `src/cli.rs`: add `--input NAME=PATH` (`Vec<String>`), plus `#[arg(long, hide = true)]` `no_publish: bool`, `no_notify: bool`, `source_dir: Option<PathBuf>`, `db: Option<PathBuf>`. Parse `--input` on the first `=` (matching `--param`), resolving relative CLI input paths, `--source-dir`, and `--db` against startup cwd BEFORE `enter_protocol_dir` changes cwd. When `overrides.db_override` is `Some(db_path)`, `run_pipeline` MUST construct the state backend via `DuckDbStateBackend::new(db_path)` instead of `DuckDbStateBackend::for_protocol(&manifest, dir)` so tables and `_arcform_state` share the single isolated database file (and no DB file is created at `manifest.db` or under `ARCFORM_DB_DIR`).
- In `src/runner.rs`:
  - Add `RunOverrides` and `run_with_overrides`; delegate `run_with_options` to `run_with_overrides`.
  - Resolve `effective_db_path = overrides.db_override.clone().unwrap_or(manifest.db_path(dir)?)`.
  - Resolve `effective_source_dir = overrides.source_dir.clone().or_else(|| std::env::var_os("ARC_SUBFLOW_SOURCE_DIR").map(PathBuf::from)).unwrap_or_else(|| dir.to_path_buf())`.
  - Stage declared `manifest.inputs` before opening/running steps using a helper `link_input_zero_copy(src: &Path, dst: &Path, is_dir: bool) -> Result<()>` (defined in `src/runner.rs` in Task 1 and moved to `src/subflow.rs` in Task 2):
    - Refuse any `--input` name not in `manifest.inputs`.
    - For each `(slot, spec)` in `&manifest.inputs`: compute `dest = dir.join(&spec.path)` and verify `dest` stays inside canonicalised `dir`. If supplied via `--input`, verify source exists and matches `spec.kind` (file vs dir); if `src` and `dest` already canonicalise to the same path, skip unlink+link; otherwise create parent dirs, unlink any existing `dest`, hardlink for files with symlink fallback on cross-device error (`EXDEV`) or symlink for directories. If omitted, verify existing `dest` matches `spec.kind`, else if `spec.required` return `Error::ManifestValidation` naming slot and expected path.
    - Insert `ARC_INPUT_<SLOT_UPPER>` = `dest.to_string_lossy()` into `env_map` (only when file/dir is present).
  - When `overrides.no_publish` is true: suppress `ARC_PUBLISH` (even if `publish` was passed) and skip any step whose resolved operator returns `op.publishes() == true`, recording `SkipReason::ChildPublishDisabled` and `StepOutcome { state: "skipped", skip_reason: Some(SkipReason::ChildPublishDisabled), ... }`.
  - When `overrides.no_notify` is true: skip `send_notify`.

- [ ] **Step 6: Run tests and commit**

Run: `cargo test --lib manifest:: asset:: runner:: cli::`
Expected: PASS (0 failures).

```bash
git add src/manifest.rs src/state.rs src/asset.rs src/cli.rs src/runner.rs
git commit -m "Add top-level Protocol inputs, --input flag, and internal run overrides"
```

---

### Task 2: Subflow core module (`src/subflow.rs`)

**Files:**
- Create: `src/subflow.rs`
- Modify: `src/lib.rs`
- Modify: `tests/public_surface.rs`

**Interfaces:**
- Consumes: `crate::manifest::{Manifest, check_protocol_name, normalize_declared_path}`
- Produces in `src/subflow.rs`:
  - `pub(crate) const MAX_SUBFLOW_DEPTH: usize = 16;`
  - `pub(crate) const SUBFLOW_STACK_ENV: &str = "ARC_SUBFLOW_STACK";`
  - `pub(crate) const SUBFLOW_DEPTH_ENV: &str = "ARC_SUBFLOW_DEPTH";`
  - `pub(crate) const SUBFLOW_SOURCE_DIR_ENV: &str = "ARC_SUBFLOW_SOURCE_DIR";`
  - `#[derive(Debug, Clone, PartialEq, Eq)] pub enum ProtocolRef { Local(String), Registry { namespace: String, name: String, revision: Option<String> } }`
  - `pub(crate) fn parse_protocol_ref(raw: &str) -> Result<ProtocolRef>`
  - `#[derive(Debug, Clone)] pub struct ResolvedProtocol { pub source_dir: PathBuf, pub canonical_id: String, pub revision: Option<String>, pub source_hash: String }`
  - `pub(crate) trait ProtocolResolver { fn resolve(&self, reference: &ProtocolRef, caller_source_dir: &Path) -> Result<ResolvedProtocol>; }`
  - `pub(crate) struct LocalProtocolResolver;` and `pub(crate) struct RegistryProtocolResolver;`
  - `pub(crate) fn resolve_protocol(reference: &ProtocolRef, caller_source_dir: &Path) -> Result<ResolvedProtocol>`
  - `pub(crate) fn step_workspace_key(step_name: &str) -> String`
  - `pub(crate) fn canonicalize_inside(root: &Path, path: &Path) -> Result<PathBuf>`
  - `pub(crate) fn excluded_db_paths(manifest: &Manifest) -> BTreeSet<String>`
  - `pub(crate) fn sync_authored_files(source_dir: &Path, work_dir: &Path, manifest: &Manifest) -> Result<()>`
  - `pub(crate) fn hash_authored_tree(source_dir: &Path, manifest: &Manifest, active_path: &mut BTreeSet<PathBuf>, depth: usize) -> Result<String>`
  - `pub(crate) fn link_input_zero_copy(src: &Path, dst: &Path, is_dir: bool) -> Result<()>`
  - `pub(crate) fn hand_back_output_zero_copy(src: &Path, dst: &Path, is_dir: bool) -> Result<()>`
  - `pub(crate) fn check_cycle_and_depth(stack_env: Option<&str>, depth_env: Option<&str>, caller_canonical_id: &str, child_canonical_id: &str) -> Result<(String, usize)>`

- [ ] **Step 1: Write failing unit tests in `src/subflow.rs`**

Pin every rule and edge case:
- `parse_protocol_ref_handles_local_and_registry_grammar`:
  - Accepts `./child`, `../hts_outline`, `usitc/hts_outline`, `usitc/hts_outline@latest`, `usitc/hts_outline@v1.0.0`, `usitc/hts_outline@main`, and 40-char lowercase hex commit.
  - Refuses empty, `/abs/path`, `hts_outline` (bare name), `USITC/hts` (uppercase), `usitc/hts@` (empty rev), 7-char / 12-char / 39-char hex abbreviated hashes, 40-char uppercase hex, invalid git ref chars (`..`, whitespace, control chars).
- `step_workspace_key_prevents_traversal_and_case_collisions`:
  - `../../../../tmp/target` -> safe ASCII slug + 12-hex hash containing no `/` or `..`.
  - `"Step"` and `"step"` produce distinct keys.
- `canonicalize_inside_refuses_symlink_escape`
- `sync_authored_files_mirrors_removes_stale_and_preserves_build_and_excludes_db`:
  - Copies regular files, skips `build/`, `.git/`, `protocol-versions.jsonl`, `.env`, `.env.local`, `manifest.db` + `.wal`, `targets.*.db` + `.wal`; deletes stale authored files in `work/`; preserves `work/build/`.
- `hash_authored_tree_is_deterministic_transitive_diamond_safe_and_cycle_safe`:
  - 3-level `A -> B -> C`: editing a SQL file in `C` changes `A`'s hash; editing `B/local.duckdb` (declared `db:`) does NOT change `A`'s hash.
  - Repeated sibling / diamond (`A -> B -> D` and `A -> C -> D`, plus one manifest calling the same child in two steps): hashes deterministically and returns `Ok(digest)` (NOT a false cycle).
  - True back-edge cycle (`A -> B -> A`): returns an error rather than recursing forever.
- `hand_back_output_replaces_existing_non_empty_directory_without_enotempty`
- `check_cycle_and_depth_detects_cycles_and_depth_cap_16`
- `registry_resolver_returns_clear_not_enabled_error`

- [ ] **Step 2: Register `mod subflow;` in `src/lib.rs`, add `"subflow.rs"` to `tests/public_surface.rs`, and run tests to confirm failure**

Run: `cargo test --lib subflow::`
Expected: FAIL (unimplemented stubs).

- [ ] **Step 3: Implement `src/subflow.rs`**

- `parse_protocol_ref`: starts with `./` or `../` -> `Local` (refuse empty remainder or NUL); starts with `/` -> refuse as non-portable absolute path; otherwise split on optional `@`, split left on `/` (must be exactly two parts validated via `check_protocol_name`), validate revision (non-empty, reject 7..=39 ASCII hex chars, allow 40 lowercase hex chars or `latest` or safe git ref chars without `..`/whitespace/control/leading `-`).
- `canonicalize_inside`: canonicalise `root`, walk up `path` to deepest existing ancestor, canonicalise that ancestor, append remaining lexical components (refusing `ParentDir` / `RootDir` / `Prefix`), assert `starts_with(&canonical_root)`.
- `sync_authored_files`: verify `work_dir` is canonicalised inside its root, walk `source_dir` in sorted order (skipping symlinks escaping `source_dir`, excluded top-level dirs/files, `.env*`, and `excluded_db_paths(manifest)`), copy changed regular files, then walk `work_dir` (skipping `build/`) and remove any file/empty-dir not present in the synced set.
- `hash_authored_tree`: walk `source_dir` in sorted relative-path order with the exact same skip rules as `sync_authored_files`, hash `<rel_path>\x00<file_sha256>\n`, then for every step in `manifest.steps` where `step.op` resolves to `run_protocol` and `with.protocol` parses as `ProtocolRef::Local`, recursively resolve against `source_dir`, check `depth < MAX_SUBFLOW_DEPTH` and `!active_path.contains(&child_canonical)`, insert `child_canonical` into `active_path` before recursing and remove it when the branch returns (tracking only the active ancestor path so repeated sibling calls and diamonds `A -> B -> D`, `A -> C -> D` hash cleanly without false cycle errors), and hash `<step.name>\x00<child_hash>\n`.
- `hand_back_output_zero_copy`: create parent dirs; if `is_dir` and `dst` exists, rename `dst` to a unique sibling backup `.arc-subflow-bak-<pid>-<nanos>`, rename `src` to `dst` (with recursive copy+remove fallback on `EXDEV`), remove backup on success or restore backup on failure; for files, rename `src` to `dst` (with temp-file copy+rename+unlink fallback on `EXDEV`).
- `check_cycle_and_depth`: use `\x1f` (ASCII unit separator) in `ARC_SUBFLOW_STACK`; check `depth >= MAX_SUBFLOW_DEPTH` and membership in stack (formatting `A -> B -> A` on cycle).
- Move `link_input_zero_copy` from `src/runner.rs` (Task 1) into `src/subflow.rs` beside `hand_back_output_zero_copy` and update `src/runner.rs` to call `crate::subflow::link_input_zero_copy` so one shared helper owns zero-copy linking.

- [ ] **Step 4: Run tests and commit**

Run: `cargo test --lib subflow:: && cargo test --test public_surface`
Expected: PASS.

```bash
git add src/subflow.rs src/lib.rs src/runner.rs tests/public_surface.rs
git commit -m "Add subflow resolver, workspace sync, transitive hashing, and file exchange"
```

---

### Task 3: `ChildRunInfo`, `Error::ChildRunFailed`, `Operator` hooks, and `run_protocol@1` operator

**Files:**
- Modify: `src/contract.rs`
- Modify: `src/engine.rs`
- Modify: `src/error.rs`
- Modify: `src/shell.rs`
- Modify: `src/operator.rs`
- Create: `src/operator/run_protocol.rs`
- Create: `operators/run_protocol/README.md`
- Modify: `tests/public_surface.rs`
- Modify: `tests/operation_catalogue.rs`

**Interfaces:**
- Consumes: Task 1 (`Manifest::inputs`, `validate_relative_output_paths`, `normalize_declared_path`), Task 2 (`crate::subflow::*`)
- Produces in `src/contract.rs`:
  - `#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)] pub struct ChildRunInfo { pub protocol: String, pub protocol_name: String, pub revision: Option<String>, pub source_hash: String, pub run_id: String, pub log_path: String, pub outcome: String, pub checks: ChecksSummary, #[serde(default)] pub flagged_checks: Vec<CheckSection>, #[serde(default, skip_serializing_if = "Option::is_none")] pub failed_step: Option<String> }`
  - `StepEntry.child_run: Option<ChildRunInfo>` and `StepOutcome.child_run: Option<ChildRunInfo>`
  - `pub(crate) fn extract_flagged_checks(contract: &Contract) -> Vec<CheckSection>` (recursive across `step.check` and nested `step.child_run.flagged_checks` with `<step>/<name>` prefixing)
- Produces in `src/engine.rs`:
  - `StepOutput.child_run: Option<crate::contract::ChildRunInfo>`
- Produces in `src/error.rs`:
  - `Error::ChildRunFailed { step: String, code: i32, message: String, child_run: Option<Box<crate::contract::ChildRunInfo>>, retryable: bool }` (exit code 2)
- Produces in `src/operator.rs`:
  - `#[derive(Debug, Clone, PartialEq, Eq)] pub enum ExtraConfigHash { None, Digest(String), AlwaysStale }`
  - `Operator::always_runs_for(&self, _with: &Value) -> bool`
  - `Operator::extra_config_hash(&self, _with: &Value, _source_dir: &Path) -> ExtraConfigHash`
  - `OpContext` extended with `step_name: &'a str`, `source_dir: &'a Path`, `force: bool`, `publish: bool`, `no_publish: bool`, `offline: bool`, `forwarded_secrets: &'a std::sync::Mutex<Vec<String>>`
- Produces in `src/operator/run_protocol.rs`:
  - `pub(crate) struct RunProtocolConfig` (deserialisable for `configuration_fields_of` and `configured`)
  - `pub(crate) struct RunProtocol;` implementing `Operator` (`name = "run_protocol"`, `version = 1.0.0`)
  - `pub(crate) fn plan(with: &Value, dir: &Path) -> Result<serde_json::Value>` (for `plan_of` contract test)

- [ ] **Step 1: Write failing unit tests in `src/operator/run_protocol.rs` and `src/contract.rs`**

Pin:
- `assets_records_inputs_as_reads_and_outputs_as_produces_with_directory_kinds`
- `assets_refuses_bad_protocol_bad_paths_duplicate_outputs_and_forbidden_secrets` (rejects `ARC_FOO`, `PATH`, `HOME`, `TMPDIR`, `LD_LIBRARY_PATH`, `DYLD_LIBRARY_PATH`, `DUCKDB_AGENT_MODE`, `1BAD`, bare `build`, nested outputs, `..` paths)
- `always_runs_for_is_true_when_outputs_empty_or_allow_publish_true`
- `extra_config_hash_returns_always_stale_on_resolution_error_and_digest_for_valid_local_child`
- `extract_flagged_checks_recurses_three_levels_deep_with_prefixed_names` (`src/contract.rs`)
- `step_entry_without_child_run_deserialises_compatibly_on_b5_1` (`src/contract.rs`)

- [ ] **Step 2: Add `ChildRunInfo` (`src/contract.rs`), `StepOutput.child_run` (`src/engine.rs`), `Error::ChildRunFailed` (`src/error.rs`), `pub(crate) fn arc_executable()` (`src/shell.rs`), and `Operator` / `OpContext` extensions (`src/operator.rs`)**

- Update all existing `StepOutput { ... }`, `StepEntry { ... }`, `StepOutcome { ... }`, and `OpContext { ... }` construction sites cleanly (updating `src/runner.rs` temporarily to pass defaults/empty values for the new `OpContext` fields, which Task 4 wires fully).

- [ ] **Step 3: Implement `src/operator/run_protocol.rs` and register `run_protocol` in `src/operator.rs`, `tests/public_surface.rs`, `tests/operation_catalogue.rs`, and `operators/run_protocol/README.md`**

- `RunProtocol::assets`: parse `RunProtocolConfig`, validate `protocol` grammar via `parse_protocol_ref`, validate `inputs` paths (safe relative inside parent, no `..`, no absolute, no `build/.arcform/`), validate `outputs` parent destination paths via `validate_relative_output_paths`, validate `secrets` names (`[A-Za-z_][A-Za-z0-9_]*`, not starting with `ARC_`, not in reserved list), record every `inputs` value via `record_reads` (`Directory` if trailing `/`, else `File`), record every `outputs` value via `record_produces` (`Directory` if trailing `/`, else `File`).
- `RunProtocol::always_runs_for`: `cfg.outputs.is_empty() || cfg.allow_publish`.
- `RunProtocol::extra_config_hash`: parse config; if `ProtocolRef::Local`, resolve against `source_dir`, load child manifest, call `hash_authored_tree` -> `ExtraConfigHash::Digest(h)`; on any error return `ExtraConfigHash::AlwaysStale`; for `ProtocolRef::Registry` return `ExtraConfigHash::AlwaysStale`.
- `RunProtocol::run`:
  1. Resolve child protocol against `ctx.source_dir`.
  2. Check cycle & depth against `ARC_SUBFLOW_STACK` / `ARC_SUBFLOW_DEPTH` (defaulting caller canonical ID to `ctx.source_dir.canonicalize()`).
  3. Load & validate child `Manifest` from `resolved.source_dir`.
  4. Runtime boundary checks:
     - Every key in `with.inputs` exists in `child.inputs`.
     - Every `required: true` slot in `child.inputs` is present in `with.inputs`.
     - Every key in `with.outputs` (normalised) is listed in `child.outputs` (normalised).
     - Every key in `with.params` is declared in `child.params`.
  5. Resolve `with.secrets` (from `ctx.dotenv` first, then `std::env::var`); fail before spawn if any is missing or empty (naming only the variable name); push non-empty secret values into `ctx.forwarded_secrets`.
  6. Compute safe workspace dirs under `ctx.dir/build/.arcform/subflows/<step_workspace_key(ctx.step_name)>/{work,db}` and verify both via `canonicalize_inside`. Sync authored files via `sync_authored_files`.
  7. Resolve each `(slot, parent_rel)` in `with.inputs` via `canonicalize_inside(ctx.dir, &ctx.dir.join(parent_rel))` and verify existence.
  8. Build `Command::new(crate::shell::arc_executable())` with `env_clear()`, passing only the spec's exact runtime allowlist (including `LD_LIBRARY_PATH`, `DYLD_LIBRARY_PATH`, `ARCFORM_OFFLINE`=`1` when `ctx.offline`, `ARCFORM_FETCH_CACHE`, `ARCFORM_ASSETS_CATALOGUE`, `FINETYPE_DUCKDB_EXT`, `ARCFORM_ASSETS_DIR`, `ARCFORM_DB_DIR`, `ARC_DUCKDB_BIN`, `FINETYPE_BIN`, `NO_COLOR`, `PATH`, `HOME`, `TMPDIR`, `ARC_SUBFLOW_STACK`, `ARC_SUBFLOW_DEPTH`, `ARC_SUBFLOW_SOURCE_DIR`) plus resolved `with.secrets`.
  9. Pass CLI args: `run`, `--dir <work_dir>`, `--db <db_dir>/<child.name>.duckdb`, `--source-dir <resolved.source_dir>`, `--no-notify`, plus `--no-publish` when `!cfg.allow_publish || ctx.no_publish`, or `--publish` when `cfg.allow_publish && !ctx.no_publish && ctx.publish`, plus `--force` when `ctx.force`, plus `--param=<k>=<v>` and `--input=<slot>=<canonical_parent_path>`.
  10. Execute subprocess respecting `ctx.timeout`, capturing stderr tail (last 4,000 bytes).
  11. Locate the newly written child run log under `work_dir/build/.arcform/runs/` (compare run files before vs after or read latest written for this invocation). Parse `Contract` if present; build `ChildRunInfo` with relative `log_path` (`build/.arcform/subflows/<key>/work/build/.arcform/runs/<run_id>.json`), `checks: child_contract.run.checks`, `flagged_checks: extract_flagged_checks(&child_contract)`, and `failed_step` (first failed step name).
  12. On non-zero exit: set `retryable = child_run.as_ref().is_none_or(|c| c.checks.failed == 0)` (false for child check failures), format clear message with child protocol name, failing step name, check risk line (if any), error summary, and relative `log_path` (falling back to exit code + stderr tail), and return `Err(Error::ChildRunFailed { ... })`.
  13. On exit 0: verify every requested output in `with.outputs` is present in `child_contract.outputs` and canonicalises inside `work_dir`; hand each back via `hand_back_output_zero_copy` to `ctx.dir.join(parent_dest)` (verifying destination canonicalises inside `ctx.dir`). Return `Ok(StepOutput { stderr: String::new(), stdout: None, report: None, child_run: Some(info) })`.
- Create `operators/run_protocol/README.md` with hand-written intro and markers, then run `ARC_UPDATE_READMES=1 cargo test --lib operator::reference` to populate the generated Reference section.

- [ ] **Step 4: Run operator, catalogue, contract, and public surface tests, then commit**

Run: `cargo test --lib operator:: contract:: && cargo test --test operation_catalogue && cargo test --test public_surface`
Expected: PASS.

```bash
git add src/contract.rs src/engine.rs src/error.rs src/shell.rs src/operator.rs src/operator/run_protocol.rs src/runner.rs operators/run_protocol/README.md tests/public_surface.rs tests/operation_catalogue.rs
git commit -m "Add run_protocol@1 operator, Operator staleness hooks, and ChildRunInfo"
```

---

### Task 4: Runner integration, check bubbling across all surfaces, and `public_record` scrubbing

**Files:**
- Modify: `src/runner.rs`
- Modify: `src/contract.rs`
- Modify: `src/notify.rs`

**Interfaces:**
- Consumes: Task 3 (`ChildRunInfo`, `Error::ChildRunFailed`, `ExtraConfigHash`, `Operator::always_runs_for`, `Operator::extra_config_hash`, extended `OpContext`)
- Produces in `src/contract.rs`:
  - `pub(crate) fn all_checks(contract: &Contract) -> Vec<CheckSection>` (returns every top-level `step.check` plus each executed `step.child_run.flagged_checks` entry with `name` prefixed `<step.name>/<check.name>`; passed child checks stay in the child's run log referenced by `child_run.log_path` while their counts are folded into `child_run.checks` and `parent.run.checks`)
- Updates `src/notify.rs`:
  - `write_flagged` and `payload` (`failed_checks`) filter `!check.success` over `contract::all_checks(contract)` (preserving the exact invariant that passed parent checks never appear in `write_flagged` or webhook `failed_checks`).
  - `write_run(..., true)` and `checks_json` emit `contract::all_checks(contract)` (all top-level checks plus all flagged child checks prefixed `<step>/<check>`, alongside `checks_summary` carrying full folded passed/warned/failed counts).

- [ ] **Step 1: Write failing unit tests in `src/contract.rs`, `src/notify.rs`, and `src/runner.rs`**

Pin:
- `build_contract_folds_child_run_checks_into_run_summary_on_success_and_failure` (`src/contract.rs`)
- `notify_surfaces_child_flagged_checks_with_step_prefix_everywhere` (`src/notify.rs`: checks `write_flagged`, `write_run(..., true)`, `checks_json`, and `payload` all list `parent_step/child_check` with matching `rows_returned`, `severity`, `risk`)
- `public_record_scrubs_child_flagged_checks_and_forwarded_secrets` (`src/runner.rs`: `check_samples: false` empties `child_run.flagged_checks[*].sample` while keeping `sample_columns`; non-null `error` becomes `PUBLISHED_CHECK_ERROR`; forwarded secret value is caught and refused by `public_record`; relative `log_path` passes while `$HOME` path is refused)
- `runner_does_not_retry_non_retryable_child_check_failure_and_records_child_run` (`src/runner.rs`: verifies `Error::ChildRunFailed { retryable: false, child_run: Some(...) }` runs once despite `defaults.retry`, records `StepEntry.child_run`, folds `checks.failed` into `parent.run.checks`, and writes matching `.jsonl` stream outcome)
- `runner_always_runs_for_and_extra_config_hash_always_stale` (`src/runner.rs`: verifies `ExtraConfigHash::AlwaysStale` forces staleness and `always_runs_for` controls skip eligibility)

- [ ] **Step 2: Run targeted tests to verify they fail**

Run: `cargo test --lib contract::tests::build_contract_folds_child_run notify::tests::notify_surfaces_child_flagged`
Expected: FAIL.

- [ ] **Step 3: Wire `src/contract.rs`, `src/notify.rs`, and `src/runner.rs`**

- In `src/contract.rs`:
  - In `build_contract`: sum `ChecksSummary::count(...)` from top-level `o.check` AND add `c.checks.{passed,warned,failed}` from every `o.child_run` present on `step_outcomes` (note: skipped steps have `child_run: None`, contributing 0).
  - In `build_step`: populate `child_run: outcome.and_then(|o| o.child_run.clone())`.
  - Implement `pub(crate) fn all_checks(contract: &Contract) -> Vec<CheckSection>`.
- In `src/notify.rs`:
  - Update `write_flagged` and `payload` (`failed_checks`) to iterate `contract::all_checks(contract)` filtered by `!check.success` (so passed parent checks never appear in `write_flagged` or webhook `failed_checks`).
  - Update `write_run(..., true)` and `checks_json` to iterate `contract::all_checks(contract)` (top-level checks plus flagged child checks prefixed `<step>/<check>`, with `checks_summary` carrying full folded counts; change `FlaggedCheck` to hold `pub name: String` so prefixed names serialise identically).
- In `src/runner.rs`:
  - Update `always_runs(step)` to pass `&step.with.clone().unwrap_or(serde_yaml::Value::Null)` to `o.always_runs_for(&with)`.
  - Update `op_config_hash(step, source_dir) -> Option<String>`: resolve operator, call `o.extra_config_hash(&with, source_dir)`:
    - `ExtraConfigHash::AlwaysStale` -> `None`.
    - `ExtraConfigHash::Digest(d)` -> `Some(state::content_hash(format!("{op}\n{with}\n{d}").as_bytes()))`.
    - `ExtraConfigHash::None` -> `Some(state::content_hash(format!("{op}\n{with}").as_bytes()))`.
  - In `is_hash_stale`: when `op_config_hash(step, source_dir)` returns `None`, treat the step as unconditionally stale (`Stale`).
  - At the pre-run hash capture site (`runner.rs` where `sql_hash` is computed before step execution): store `op_config_hash(step, source_dir).unwrap_or_default()` (empty string on `None`), so an `AlwaysStale` step cannot match any valid stored hash on the next run either.
  - Hold `forwarded_secrets: std::sync::Mutex<Vec<String>>` across the run, pass `&forwarded_secrets` + real `step_name`, `source_dir`, `force`, `publish`, `no_publish`, `offline` (`assets.no_download || local_assets::run_plan::offline_from_env()`) into `OpContext`.
  - On `Ok(output)`: attach `child_run: output.child_run` to `StepOutcome`.
  - On `Err(Error::ChildRunFailed { code, message, child_run, retryable, .. })`:
    - If `retryable && effective_retry.is_some_and(|p| p.retries(Some(code), &message))`, retry like `StepFailed` (keeping `last_error` with its `child_run`).
    - Otherwise break immediately (no retry).
    - When recording final step failure (both immediate and after exhausted retries), extract `child_run` from `Error::ChildRunFailed` onto `StepOutcome.child_run`, record failed step state and `.jsonl` status stream event, and emit `Failed` line.
  - Merge `forwarded_secrets` into `record_secrets` passed to `public_record`.
  - In `public_record`: iterate `steps[*]["child_run"]["flagged_checks"][*]` with the exact same scrubbing loop used for `steps[*]["check"]` (empty `sample` while keeping `sample_columns` when `!check_samples`; replace non-null `error` with `PUBLISHED_CHECK_ERROR`).

- [ ] **Step 4: Run tests and commit**

Run: `cargo test --lib contract:: notify:: runner::`
Expected: PASS.

```bash
git add src/contract.rs src/notify.rs src/runner.rs
git commit -m "Wire run_protocol staleness, check bubbling, error handling, and scrubbing"
```

---

### Task 5: `arc test` integration (`inputs:` fixtures, Parquet `break:`, and live child inspection)

**Files:**
- Modify: `src/protocol_test/plan.rs`
- Modify: `src/protocol_test/fixture.rs`
- Modify: `src/protocol_test/run.rs`

**Interfaces:**
- Consumes: Task 1 (`Manifest::inputs`, `RunOverrides` CLI flags), Task 2 (`parse_protocol_ref`, `LocalProtocolResolver`), Task 3 (`RunProtocolConfig`, `RunProtocol`)
- Produces:
  - `protocol_test::plan::plan_test` resolves `fixtures:` keys against `manifest.inputs` (slot name or normalised path) after step names and produced outputs, and recursively inspects live local `run_protocol@1` children for network/write invariants.
  - `protocol_test::fixture::place` supports `.parquet` round-tripping in `break:` tests.
  - `protocol_test::run::run_child` passes `--source-dir`, `--no-publish`, `--no-notify`, and `ARCFORM_OFFLINE=1` to child `arc run`.

- [ ] **Step 1: Write failing unit tests in `src/protocol_test/plan.rs`, `src/protocol_test/fixture.rs`, and `src/protocol_test/run.rs`**

Pin:
- `plan_test_fixtures_manifest_input_by_slot_name_or_path` (`src/protocol_test/plan.rs`)
- `plan_test_live_child_refuses_ingress_remote_sql_remote_hooks_and_escape_writes` (`src/protocol_test/plan.rs`: covers child `op.ingress()`, child SQL remote URL read, child SQL remote URL write, child `sql:` hook remote URL / out-of-folder write, child `produces:` outside folder, cycle detection, and registry ref refusal)
- `plan_test_fixtured_run_protocol_step_removes_step_and_allows_ingress_in_child` (`src/protocol_test/plan.rs`)
- `fixture_parquet_round_trip_and_break_mutates_rows` (`src/protocol_test/fixture.rs`: creates a real Parquet file via DuckDB, applies a `break:` SQL `DELETE` / `UPDATE`, verifies mutated Parquet bytes/rows and control round-trip)

- [ ] **Step 2: Run targeted tests to verify they fail**

Run: `cargo test --lib protocol_test::`
Expected: FAIL.

- [ ] **Step 3: Implement `plan.rs`, `fixture.rs`, and `run.rs` changes**

- In `src/protocol_test/fixture.rs`:
  - Add `Format::Parquet` (`"parquet"`), `parquet_sql` (`CREATE TABLE fixture AS FROM read_parquet({dest});\n{}\nCOPY fixture TO {temp} (FORMAT parquet);\n`), and update the unsupported-format message to list `.parquet`.
- In `src/protocol_test/plan.rs`:
  - In `fixtures:` key resolution: after checking step names and step-produced output paths, check `manifest.inputs`: match exact slot name OR case-insensitive normalised `input.path`. Refuse directory inputs for `break:` if unsupported (or place file inputs at `<copy>/<input.path>` checking `!leaves_the_folder` and refusing duplicate placement for the same input slot). Do NOT add any step to `removed_steps` (the input comes from outside the Protocol).
  - For every kept (unfixtured) step whose `op` resolves to `run_protocol`: parse `RunProtocolConfig`; if `ProtocolRef::Registry`, refuse with a clear message that live registry children are not supported in offline `arc test` (suggest fixturing the step); if `ProtocolRef::Local`, recursively load and inspect the child Protocol at `source_dir` (tracking visited canonical paths and depth <= `MAX_SUBFLOW_DEPTH` to refuse cycles) using the exact same checks as top-level `plan_test` (skipping `op.publishes()` steps since `arc test` always passes `--no-publish`, refusing `op.ingress()`, SQL remote reads/writes, `sql:` hooks with remote URLs or out-of-folder writes, and kept steps' `produces:` paths that leave the folder, and recursing into nested `run_protocol@1` steps).
- In `src/protocol_test/run.rs`:
  - Thread original `protocol_dir` (canonicalised) into `run_child`, passing `--source-dir <canonical_protocol_dir>`, `--no-publish`, `--no-notify`, and `.env("ARCFORM_OFFLINE", "1")` to the spawned `arc run`.

- [ ] **Step 4: Run tests and commit**

Run: `cargo test --lib protocol_test:: && cargo test --test arc_test`
Expected: PASS.

```bash
git add src/protocol_test/plan.rs src/protocol_test/fixture.rs src/protocol_test/run.rs
git commit -m "Support Protocol inputs, Parquet breaks, and live subflows in arc test"
```

---

### Task 6: End-to-end integration suite (`tests/run_protocol.rs`), skills/docs updates, and full verification

**Files:**
- Create: `tests/run_protocol.rs`
- Modify: `skills/building-and-checking-a-protocol/references/step-kinds.md`
- Modify: `docs/ARCHITECTURE.md`

**Interfaces:**
- Consumes: Tasks 1-5 via the real compiled `arc` binary and DuckDB 2.0 CLI.

- [ ] **Step 1: Write `tests/run_protocol.rs` covering every spec requirement and Review Focus item**

Include real end-to-end tests using `env!("CARGO_BIN_EXE_arc")` and `DuckDB` (never `#[ignore]`d unless gated on real DuckDB CI — check how `tests/checks.rs` and `tests/arc_test.rs` run in CI so CI actually runs every test without skipping!):
1. `standalone_input_flag_links_sets_env_falls_back_and_skips_same_file`
2. `local_subflow_exchanges_files_is_incremental_and_leaves_source_untouched`
3. `three_level_nested_subflow_invalidates_both_parent_and_middle_on_leaf_edit`
4. `explicit_child_db_stays_isolated_and_incremental_across_reruns` (asserting no DB file is created at the child's declared `db:` path in `source_dir` or `work/`, nor in `ARCFORM_DB_DIR`)
5. `check_only_subflow_always_runs_bubbles_checks_across_all_surfaces_and_halts_without_retry` (verifies terminal output, parent `<run_id>.json`, `arc runs show`, `arc runs show --checks --json`, and when `#[cfg(feature = "mcp")]` `arc mcp` `run_checks`)
6. `allow_publish_controls_child_publishing_and_suppresses_child_notify`
7. `clean_env_blocks_parent_dotenv_and_forwards_explicit_secrets_only`
8. `cycle_detection_and_registry_ref_refusal`
9. `directory_output_hand_back_replaces_existing_non_empty_directory_on_rerun`
10. `arc_test_supports_inputs_parquet_break_fixtured_subflow_and_live_subflow`

- [ ] **Step 2: Update `skills/building-and-checking-a-protocol/references/step-kinds.md` and `docs/ARCHITECTURE.md`**

- Add `run_protocol` to the operator summary table in `skills/building-and-checking-a-protocol/references/step-kinds.md`.
- Fold the approved design decisions and architecture (top-level `inputs:`, `src/subflow.rs`, `run_protocol@1`, workspace isolation, `ExtraConfigHash`, `ChildRunInfo`, check bubbling, Parquet `break:` and live child checks in `arc test`) into `docs/ARCHITECTURE.md`.

- [ ] **Step 3: Run full verification gate and commit**

Run:
1. `python3 -I scripts/check_wiring.py`
2. `cargo fmt --check`
3. `cargo clippy --all-targets --features mcp -- -D warnings`
4. `cargo test --features mcp --test run_protocol`
5. `cargo test --features mcp --test skills`
6. `cargo test --features mcp`
Expected: All pass with 0 failures and 0 warnings.

```bash
git add tests/run_protocol.rs skills/building-and-checking-a-protocol/references/step-kinds.md docs/ARCHITECTURE.md
git commit -m "Add run_protocol end-to-end tests and update architecture and skill docs"
```
