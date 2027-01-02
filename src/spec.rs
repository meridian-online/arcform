//! The published spec contract — the whole public surface of the `arc` library.
//!
//! # What this is for
//!
//! An `arcform.yaml` is hand-authored, hand-edited, and machine-edited. A tool that
//! edits one has to know whether the result is still a valid spec, and the only
//! answer that means anything is the one `arc` itself would give. Reimplementing the
//! schema in the editor produces two schemas that agree until the day they don't.
//! So the loader is published, and callers link it.
//!
//! Validation here is a **gate, not a transform**. [`Manifest::from_yaml_str`] parses
//! raw YAML solely to decide whether it is valid; it never gives you bytes back to
//! write. An editor that wants to preserve comments, key order and formatting should
//! edit the original bytes, pass them through this gate, and — if the gate passes —
//! write the bytes it already had.
//!
//! That discipline is packaged as **the write path**: [`SpecEdit`] describes a
//! change as a plain value, [`apply_edits`] splices it into the original bytes and
//! gates the result (in memory — inspectable and refusable before any file is
//! touched), and [`edit_spec`] is the whole apply → validate → atomic-write
//! operation against a protocol directory. Every byte an edit does not target is
//! preserved verbatim; a result that will not load is refused with the loader's
//! reason, never written. [`create_spec`] is the other mode: a spec authored from
//! scratch has no prior authorship to protect, so it serialises a [`Manifest`]
//! directly — through the same gate and the same atomic write.
//!
//! The splice is not particular to a Protocol. [`apply_yaml_edits`] runs it over
//! YAML text of any shape — a chart file, say — and returns the edited text,
//! gated only on the result still loading as YAML. It reads and writes nothing, and
//! the Protocol gate stays on [`apply_edits`] and [`edit_spec`]: text that is not a
//! spec is refused there as before.
//!
//! Two edits move lines rather than replace them. [`SpecEdit::Nest`] puts entries of
//! a mapping under a new key, as the one mapping of a new sequence, re-indenting the
//! lines it moves, and [`SpecEdit::Lift`] puts them back; the comments among those
//! lines move with them. A chart that wraps its plot in a `vconcat:` to put a legend
//! below it keeps the notes its author wrote inside the plot.
//!
//! **Do not round-trip a spec through `serde` yourself.** The exported types derive
//! `serde::Serialize` because generated-manifest emission ([`create_spec`], and
//! `arc`'s own `arc init` scaffolding) serialises into a place that has no manifest
//! yet — the one case where there are no author bytes to lose. That derive is **not
//! part of this contract** for any other purpose: load-serialise-write-back destroys
//! the author's comments, key order and blank lines, and [`Manifest::from_yaml_str`]
//! would bless the result, because the mangled bytes are still a valid spec. Editing
//! an existing spec goes through [`edit_spec`], which exists so that no consumer
//! ever has a reason to re-serialise one.
//!
//! What you *can* do is build a [`Manifest`] in memory: every field is `pub`, because
//! the exported types are the schema and a consumer has to be able to read all of it.
//! Nothing stops you assembling one with a struct literal — [`create_spec`] takes
//! exactly that and turns it into a validated file.
//!
//! # The contract
//!
//! Exported types (the spec schema, exactly as `arc` parses it):
//!
//! - [`Manifest`] — the top-level `arcform.yaml`
//! - [`Step`] — one pipeline step, or a block that holds steps of its own. A Protocol's steps
//!   are read through `Manifest::top_level_steps` (the entries as written),
//!   `Manifest::leaves` (each step that runs something, inside blocks and out) or
//!   `Manifest::in_run_order` (both, a block just before its steps)
//! - [`ForEach`], [`NotFound`]: the list a block's steps run for, and the answers from a fetch it
//!   reads as "the item isn't there"
//! - [`Wait`], [`WaitFor`], [`JsonMatch`]: a step that waits, and what it waits for
//! - [`Param`] — a declared runtime parameter
//! - [`InputSpec`], [`InputKind`] — an entry in the top-level `inputs:` block
//! - [`Defaults`] — manifest-level step defaults
//! - [`RetryPolicy`] — retry/backoff configuration, with [`RetryOn`] and [`RetryClass`]
//!   naming the failures `retry.on` retries
//! - [`TargetConfig`], [`PublishMode`]: an entry in the top-level `targets:` block and whether its
//!   runs must publish
//! - [`Hooks`] — the lifecycle hook block
//! - [`Notify`], [`NotifyOn`]: the end-of-run webhook block and the outcomes it sends on
//! - [`AssetOverride`] — an entry in the top-level `assets:` block
//! - [`PackPin`] — an entry in the top-level `packs:` block
//! - [`Connection`], [`ConnectionType`]: an entry in the top-level `connections:` block and the
//!   kind of database it reaches
//! - [`needs_apple_silicon`]: whether a connection type has no Intel Mac extension build and
//!   requires Apple silicon on macOS
//! - [`Precondition`], [`ModifiedAfterConfig`], [`FreshConfig`], [`ToolConfig`] — step
//!   freshness checks
//!
//! Exported entry points:
//!
//! - [`Manifest::load`] — read and validate `arcform.yaml` from a directory
//! - [`Manifest::from_yaml_str`] — validate YAML text that is not (yet) on disk
//! - [`protocol_declared_extensions`] — deduplicated DuckDB extensions declared on steps and hooks
//! - [`Precondition::validate`] — the well-formedness check `load` applies per step
//! - [`MANIFEST_FILENAME`] — the filename [`Manifest::load`] looks for
//!
//! Reaching a Protocol's connections (pure: the caller resolves the environment and
//! passes it in, and runs what comes back):
//!
//! - [`connection_prelude`]: the `INSTALL`, `LOAD`, `CREATE TEMP SECRET` and `ATTACH`
//!   statements, environment variables and temp-file contents a DuckDB process needs
//!   first to reach the declared connections, with every secret value it embeds listed
//! - [`PreludeOptions`], [`PreludeMode`]: how it is built, and whether a connection it
//!   cannot attach fails the call or is skipped
//! - [`ConnectionPrelude`], [`PreludeTempFile`], [`RequiredExtension`],
//!   [`SkippedConnection`], [`ConnectionDescriptor`]: what it returns, the descriptor
//!   being the non-secret record of a connection a run keeps
//! - [`IMPLICIT_ENGINE_ALIAS`]: the name a top-level non-DuckDB `engine:` is attached
//!   under when no connection is named after it
//!
//! What `arc database` answers with (the `database::types` module; plain values with no
//! behaviour beyond reading and writing a table's name, so a tool that asks arc about a
//! database reads the answer into the types arc wrote it from):
//!
//! - [`TableRef`]: a table as a reader names it, `schema.name`, read and written with
//!   DuckDB's quoting
//! - [`TableEntry`], [`TableKind`]: one table or view of a database, with its column
//!   names and the row count and size the database keeps for it
//! - [`TableDescription`], [`ColumnEntry`], [`ColumnStats`], [`ForeignKey`]: one table's
//!   columns, keys in both directions, triggers and kept statistics
//! - [`Sample`], [`SampleFile`]: the Parquet files a sample or query was written to, and
//!   the limit that stopped it, if one did
//! - [`Limits`], [`Limit`]: how much one request may read and for how long
//! - [`QueryIn`]: whether a browsing query runs inside the database itself or in DuckDB
//!   SQL over the attached connections and Protocol tables
//! - [`DatabaseError`], [`DatabaseErrorCode`]: why a request failed, its message already
//!   scrubbed of every credential
//!
//! Vetted DuckDB extension metadata (read-only, compiled into the crate):
//!
//! - [`ExtensionSource`], [`VettedExtensionInfo`], [`vetted_extensions`] — the repository
//!   each extension installs from and the vetted third-party list
//! - [`QUERY_FARM_PREFIX`], [`QUERY_FARM_KEY_FINGERPRINTS`] — Query.Farm's repository
//!   prefix and pinned signing-key SHA-256 fingerprints
//!
//! The write path (see the discussion above):
//!
//! - [`SpecEdit`], [`PathPart`] — an edit as an inspectable value, and its address
//! - [`Landing`]: where [`SpecEdit::Move`] puts a step: before or after a named one
//! - [`apply_edits`] — apply + validate in memory; returns a [`ValidatedSpec`]
//! - [`ValidatedSpec`] — gated candidate bytes; [`ValidatedSpec::write_to`] is atomic
//! - [`edit_spec`] — the one-shot apply → validate → atomic-write against a directory
//! - [`create_spec`] — direct serialisation for a brand-new spec, same gate
//! - [`ensure_manifest_secret`] — idempotent, comment-preserving splice of a top-level
//!   `secrets.<name>:` declaration (`ServiceSecret`) into `arcform.yaml`, refusing conflicts
//!
//! The record path (the `record` module's docs carry the full
//! discussion — recording never runs; the marker is the license to regenerate):
//!
//! - [`RecordedStep`] — an exploration ready to become a step, as a plain value
//! - [`record_step`] — new numbered model under `models/` + step splice, refusal-first
//! - [`amend_step_sql`] — rewrite a *generated* model; hand-authored files are refused
//! - [`GENERATED_MARKER`], [`sql_is_generated`] — the ownership line, readable by anyone
//! - [`OperationRequest`], [`operation_model`], [`OperationModel`],
//!   [`DeclaredOutput`], [`OutputKind`]: the model `arc operation record` would
//!   write for one of arc's SQL operations, its notes, and any read-only preview
//!   SQL and typed non-table outputs a sink operation declares, with the record
//!   path's refusals, writing nothing and reading no Protocol: a preview runs
//!   what will be recorded
//! - [`recognise_statement`], [`RecognisedOperation`]: the operation arc reads one SQL
//!   statement as, the answer `arc sql recognise` prints, binding and running nothing
//!
//! Local history (the `history` module's docs carry the full
//! discussion — the middle tier between editor undo and version control, its
//! snapshots stored outside the project and one line per version in a log
//! inside the protocol's folder; machine edits checkpoint the state they
//! replace before writing, and no snapshot is ever promoted to git):
//!
//! - [`LocalHistory`] — the store handle; conventional root or an explicit one.
//!   Its calls take a protocol directory and keep that spec's history, and each
//!   has a `_for_file` twin that keeps one file's history under the file's own
//!   path — a chart file beside the spec, say — listed, bounded and restored
//!   apart from every other file's, the spec's included
//! - [`HistoryEntry`], [`HistoryKind`] — one recorded state: a save, a checkpoint,
//!   or a text never written to its file; [`HistoryKind::tag`] and
//!   [`HistoryKind::from_tag`] convert between a kind and the word a version history
//!   line records
//! - [`HistoryWay`] — the way arc was reached when an entry was written:
//!   `terminal`, `mcp`, or a caller's own word; a handle carries one through
//!   [`LocalHistory::reached_by`] and every entry it records names it
//! - [`HistoryAuthor`] — who made a version, named on its line in the folder's log
//!   beside the way: a handle carries one through [`LocalHistory::authored_by`], and
//!   [`HistoryAuthor::resolve`] finds it from `--author`, [`AUTHOR_ENV`], an `arc mcp`
//!   client's name, the explorer's name in arc's configuration, then the account's.
//!   [`configured_author`] and [`set_configured_author`] read and set that name, in
//!   the file [`config_path`] gives ([`CONFIG_ENV`] moves it), so an app and the
//!   command line record one person under one name; [`AUTHOR_MAX_CHARS`] bounds it
//! - [`edit_spec_with_history`] — [`edit_spec`] on the checkpointed road: the
//!   replaced bytes are snapshotted first, and no checkpoint means no write
//! - [`record_step_with_history`] — [`record_step`], same discipline
//! - [`HISTORY_MAX_ENTRIES`], [`HISTORY_MERGE_WINDOW`] — the retention policy,
//!   as constants a surface can print beside the entries it governs
//! - [`VERSIONS_FILENAME`] — the log in a protocol's folder that names each version
//!   the store records of a file there, one line each, with no contents
//! - [`VersionLine`] — one such line as a value, [`VersionPlace`] and
//!   [`version_place`] — where a file's version history lives and the relative path its
//!   lines record for that file — and [`HISTORY_WAY_ENV`], the variable
//!   that names the way the `arc` command line records under when a caller runs it
//!
//! Reading a Protocol written by someone else (the `protocol_read` module's docs
//! carry the detail; each call reads the filesystem and writes nothing):
//!
//! - [`protocol_db_path`] — where the Protocol's database is, by arc's own rule, and
//!   [`protocol_db_path_for_target`] — where a target's is
//! - [`runs_dir`] — where `arc run` writes run contracts and live status streams
//! - [`check_charts`], [`check_charts_for_target`], [`check_chart`], [`chart_tables`],
//!   [`ChartFinding`], [`CheckedCharts`] — what a chart or dashboard names that the
//!   Protocol does not make, held to the database a run on no target, or on a target,
//!   uses, plus the database tables a chart or dashboard YAML's marks read directly
//! - [`run_tables`], [`RunTables`] — the tables a run made, with their content hashes,
//!   from the run's contract (sources it only read are not included)
//! - [`report_run`] — the run id a legacy snapshot report names (`None` for bound
//!   reports, which resolve live against the latest run via [`resolve_report`])
//! - [`read_versions`] — the lines of the log, in file order
//!
//! Reading a Protocol without running it (the `protocol_reading` module's docs
//! carry the detail; reads the folder and writes nothing):
//!
//! - [`read_protocol`], [`read_sql_statements`], [`ReadOptions`]: read a Protocol's
//!   steps, lifecycle hooks, statements, declarations, and assets (or a single SQL text
//!   in memory) without running anything
//! - [`ProtocolReading`], [`StepReading`], [`StepKind`], [`OperatorRef`],
//!   [`StatementReading`], [`StatementForm`], [`Declared`], [`AssetReading`]: the read
//!   step, statement, and asset shapes
//! - [`operator_roles`], [`OperatorRoles`], [`OperatorRole`]: what each
//!   described operator reads, writes, and fetches from by `with:` role,
//!   including operators gated behind optional runtime features
//! - [`operator_catalog_names`], [`check_operator_with`], [`CheckWithResult`],
//!   [`WithFault`], [`OperatorStepAsset`], [`OperatorStepAssets`]: list built-in
//!   operator names and validate an operator `with:` block in memory against
//!   both its JSON Schema and its typed config parser, returning resolved assets
//!   on success
//! - [`operator_preview_sql`]: the read-only query giving what an operator step that
//!   writes a file or to another service would write
//!
//! Parsing a Protocol-bound Markdown report (the `report_parse` module's docs
//! carry the detail; reads the manifest/filesystem only in [`report_path`]):
//!
//! - [`DEFAULT_REPORT_FILENAME`], [`report_path`]: discover the report path
//!   configured by `report:` or defaulting to `report.md`, confined inside the
//!   Protocol folder
//! - [`parse_report`], [`ParsedReport`], [`ReportFrontmatter`], [`ReportNode`],
//!   [`ValueBinding`], [`ValueRef`], [`LookupLiteral`], [`RunField`],
//!   [`ValueFormat`], [`TableDirective`], [`ChartEmbed`]: parse frontmatter, value
//!   bindings, table directives, chart embeds, and nested narrative guards
//! - [`report_dependencies`], [`ReportDependencies`]: collect referenced tables,
//!   measures, checks, and charts across a parsed report
//!
//! Validating and resolving a Protocol-bound Markdown report (the `report_resolve`
//! module's docs carry the detail; opens DuckDB read-only or reads `.results/` Parquet
//! without executing SQL from the report or Protocol):
//!
//! - [`RunSummary`], [`SummaryStep`], [`SummaryAsset`], [`SummaryCheck`],
//!   [`run_summary`]: host-path-free run provenance and metrics/checks summary
//! - [`TableSource`], [`GuardStatus`], [`ResolvedTable`], [`ResolvedChart`],
//!   [`ResolvedBlock`], [`ResolvedReport`], [`resolve_report`]: resolve values,
//!   inline tables, charts, and narrative guards against a green run
//! - [`DiagnosticSeverity`], [`ReportDiagnostic`], [`ReportCheckResult`],
//!   [`check_report`], [`check_report_markdown`]: validate report syntax,
//!   bindings, charts, and guards with line-numbered diagnostics
//!
//! Local secrets management (the `secrets` module's docs carry the detail; pure
//! manifest discovery and DuckDB `CREATE TEMP SECRET` prelude generation with no
//! OS keychain or filesystem I/O):
//!
//! - [`ServiceSecret`], [`ServiceSecretType`]: top-level `secrets:` service
//!   credential declarations in `arcform.yaml` (names and non-secret metadata only;
//!   `ai` maps to the community `ai` extension, refused before a run while unvetted)
//! - [`SecretRequirement`], [`SecretConsumer`], [`DeclaredSecret`],
//!   [`SecretSourceKind`], [`required_secrets`]: deduplicated secret discovery across
//!   top-level `secrets:`, step and hook `secrets:`, operators,
//!   `connections.<name>.credentials`, and `notify:`, plus the resolution source tag
//! - [`RequiredSecretExtension`], [`SecretPreludeOptions`], [`SecretPrelude`],
//!   [`build_secret_prelude`]: pure DuckDB `INSTALL`/`LOAD`/`CREATE TEMP SECRET`
//!   prelude builder
//!
//! Checking a step's shell command lines (pure: parses with brush and applies the
//! same allowed-programs rules `arc run` checks before step 1, executing nothing):
//!
//! - [`check_step_commands`], [`CommandFault`]: parse and check a [`Step`]'s `command:`,
//!   `command:` preconditions, and `tool:` precondition `version:` lines, returning each
//!   fault with its place as `arc run` names it
//!
//! Exported error types:
//!
//! - [`Error`] — `#[non_exhaustive]`; new variants are not a breaking change
//! - [`Answer`] — what a fetch's source said when it did not send the file, in
//!   [`Error::SourceAnswered`]
//! - [`Result`] — `std::result::Result<T, Error>`
//!
//! That is the list. `tests/public_surface.rs` enumerates it and fails if it grows.
//!
//! # What is deliberately not here
//!
//! Execution. There is no way through this surface to run a pipeline, open a Protocol's
//! DuckDB database, evaluate a precondition, or touch the registry. [`read_protocol`]
//! reads a Protocol's SQL (asking the DuckDB CLI to parse it when reachable, and falling
//! back to sqlparser-rs) and builds its asset graph as `arc` does, without running any
//! step, opening any database, or writing to the Protocol's folder. [`operation_model`]
//! writes an operation's SQL and runs none of it: the in-memory DuckDB it parses arguments
//! on is the record path's, not a connection a caller reaches. Of the database and the run
//! contract, [`protocol_db_path`], [`runs_dir`] and [`run_tables`] give the database's
//! path, the runs directory and the tables a run made with their hashes, and read none
//! of them further. Those internals are the engine's
//! business and they move; the spec does not.
//!
//! The crate root carries one further item, `cli_main`, the `arc` binary's entry
//! point. It is `#[doc(hidden)]` and gated behind the default `cli` feature, and it
//! is not a library function: it parses the **calling process's** `argv` and can end
//! the calling process. Depend on `arcform` with `default-features = false` and it does
//! not exist at all — which also drops `clap` and the command dispatch from the
//! build:
//!
//! ```toml
//! [dependencies]
//! arcform = { version = "=0.4.0", default-features = false }
//! ```
//!
//! # Stability
//!
//! **Pin an exact version.** `arcform` is pre-1.0 and the spec schema is still growing;
//! treat every version bump as potentially breaking and move deliberately. A
//! consumer inside the same organisation should pin a git revision; one outside
//! should pin `version = "=x.y.z"`. The guarantee offered is narrow and real:
//! within a version, what is listed above is what exists, it behaves as `arc`
//! itself behaves, and nothing else is reachable.
//!
//! [`OperationRequest`] holds its tables and arguments as `serde_json` maps, the JSON
//! `arc mcp`'s `operation_record` takes, so building one means depending on
//! `serde_json` 1.
//!
//! One wart to know about: [`Step::with`] — the typed config block of an `op:` step —
//! is a `serde_yaml::Value`, so inspecting it means depending on `serde_yaml` 0.9.
//! That crate is unmaintained. It is load-bearing for `arc`'s own parsing today, and
//! replacing it is a change to how specs parse, not a change to this surface, so it
//! is recorded here rather than papered over.
//!
//! Two build-time facts a consumer inherits, recorded here because they bite at
//! resolve or link time rather than in this API:
//!
//! - `arcform` depends on the published **`sqlparser`** crate, version 0.64, so a
//!   workspace that also depends on `sqlparser` resolves one crate when its own
//!   requirement is compatible with that, and two when it is not.
//! - The private engine still compiles into the library, so the **DuckDB C library**
//!   must be present to build (`DUCKDB_LIB_DIR`/`DUCKDB_INCLUDE_DIR`, or a system
//!   install the linker finds), even for a consumer that only loads specs.
//!   `default-features = false` drops `clap`, not the engine's dependency graph.
//!
//! # Example
//!
//! ```no_run
//! use arcform::spec::{Manifest, Result, SpecEdit, edit_spec};
//!
//! # fn main() -> Result<()> {
//! // Load and validate a spec that is on disk.
//! let dir = std::path::Path::new("examples/almanac");
//! let manifest = Manifest::load(dir)?;
//! println!("{} — {} steps", manifest.name, manifest.top_level_steps().len());
//!
//! // Edit it through the write path: the change is applied to the original
//! // bytes, validated by the same loader, and written atomically — or refused
//! // with a reason, leaving the file untouched.
//! let edit = SpecEdit::Replace {
//!     path: vec!["params".into(), "port".into(), "default".into()],
//!     value: "\"hobart\"".into(),
//! };
//! edit_spec(dir, &[edit])?;
//! # Ok(())
//! # }
//! ```
//!
//! Reading a Protocol an agent wrote, with arc's own rules:
//!
//! ```no_run
//! use arcform::spec::{Result, check_charts, protocol_db_path, report_run, run_tables};
//!
//! # fn main() -> Result<()> {
//! let dir = std::path::Path::new("examples/almanac");
//! println!("database: {}", protocol_db_path(dir)?.display());
//! let (_from_database, charts) = check_charts(dir)?;
//! for (file, findings) in charts {
//!     println!("{}: {} findings", file.display(), findings.len());
//! }
//! let newest = run_tables(dir, None)?;
//! println!("{} made {} tables", newest.run_id, newest.tables.len());
//! // Bound reports written by `arc report write` resolve live against the latest run
//! // via `resolve_report` and return `None` here; legacy snapshot reports carry `- Run: `<id>``.
//! if let Some(legacy_run) = report_run(dir)? {
//!     println!("legacy report run: {legacy_run}");
//! }
//! # Ok(())
//! # }
//! ```
//!
//! Reading a Protocol's steps, statements, and assets without running it:
//!
//! ```no_run
//! use arcform::spec::{ReadOptions, Result, read_protocol};
//!
//! # fn main() -> Result<()> {
//! let dir = std::path::Path::new("examples/almanac");
//! let reading = read_protocol(dir, &ReadOptions { duckdb: None })?;
//! println!(
//!     "{}: {} steps, {} assets",
//!     reading.name,
//!     reading.steps.len(),
//!     reading.assets.len()
//! );
//! # Ok(())
//! # }
//! ```

pub use crate::author::{
    AUTHOR_ENV, AUTHOR_MAX_CHARS, CONFIG_ENV, HistoryAuthor, config_path, configured_author,
    set_configured_author,
};
pub use crate::block::{ForEach, JsonMatch, NotFound, Wait, WaitFor};
pub use crate::chart_check::{
    ChartFinding, CheckedCharts, chart_tables, check_chart, check_charts, check_charts_for_target,
};
pub use crate::connection::{
    Connection, ConnectionDescriptor, ConnectionPrelude, ConnectionType, IMPLICIT_ENGINE_ALIAS,
    PreludeMode, PreludeOptions, PreludeTempFile, RequiredExtension, SkippedConnection,
    connection_prelude, needs_apple_silicon,
};
pub use crate::database::types::{
    ColumnEntry, ColumnStats, DatabaseError, DatabaseErrorCode, ForeignKey, Limit, Limits, QueryIn,
    Sample, SampleFile, TableDescription, TableEntry, TableKind, TableRef,
};
pub use crate::edit::{
    Landing, PathPart, SpecEdit, ValidatedSpec, apply_edits, apply_yaml_edits, create_spec,
    edit_spec, ensure_manifest_secret,
};
pub use crate::error::{Answer, Error, Result};
pub use crate::extension_meta::{
    ExtensionSource, QUERY_FARM_KEY_FINGERPRINTS, QUERY_FARM_PREFIX, VettedExtensionInfo,
    vetted_extensions,
};
pub use crate::history::{
    HISTORY_MAX_ENTRIES, HISTORY_MERGE_WINDOW, HISTORY_WAY_ENV, HistoryEntry, HistoryKind,
    HistoryWay, LocalHistory, VERSIONS_FILENAME, VersionLine, VersionPlace, edit_spec_with_history,
    record_step_with_history, version_place,
};
pub use crate::manifest::{
    AssetOverride, Defaults, HistoryWindow, Hooks, InputKind, InputSpec, MANIFEST_FILENAME,
    Manifest, MeasureHistory, Notify, NotifyOn, PackPin, Param, PublishMode, RetryClass, RetryOn,
    RetryPolicy, Severity, Step, TargetConfig, protocol_declared_extensions,
};
pub use crate::precondition::{FreshConfig, ModifiedAfterConfig, Precondition, ToolConfig};
pub use crate::protocol_read::{
    RunTables, protocol_db_path, protocol_db_path_for_target, read_versions, report_run,
    run_tables, runs_dir,
};
pub use crate::protocol_reading::{
    AssetReading, CheckWithResult, Declared, OperatorRef, OperatorRole, OperatorRoles,
    OperatorStepAsset, OperatorStepAssets, ProtocolReading, ReadOptions, StatementForm,
    StatementReading, StepKind, StepReading, WithFault, check_operator_with,
    default_stage_for_operator, operator_catalog_names, operator_preview_sql, operator_roles,
    read_protocol, read_sql_statements,
};
pub use crate::record::{
    DeclaredOutput, GENERATED_MARKER, OperationModel, OperationRequest, OutputKind,
    RecognisedOperation, RecordedStep, amend_step_sql, operation_model, recognise_statement,
    record_step, sql_is_generated,
};
pub use crate::report_parse::{
    ChartEmbed, DEFAULT_REPORT_FILENAME, LookupLiteral, ParsedReport, ReportDependencies,
    ReportFrontmatter, ReportNode, RunField, TableDirective, ValueBinding, ValueFormat, ValueRef,
    parse_report, report_dependencies, report_path,
};
pub use crate::report_resolve::{
    DiagnosticSeverity, GuardStatus, ReportCheckResult, ReportDiagnostic, ResolvedBlock,
    ResolvedChart, ResolvedReport, ResolvedTable, RunSummary, SummaryAsset, SummaryCheck,
    SummaryStep, TableSource, check_report, check_report_markdown, resolve_report, run_summary,
};
pub use crate::secrets::{
    DeclaredSecret, RequiredSecretExtension, SecretConsumer, SecretPrelude, SecretPreludeOptions,
    SecretRequirement, SecretSourceKind, ServiceSecret, ServiceSecretType, build_secret_prelude,
    required_secrets,
};
pub use crate::shell::{CommandFault, check_step_commands};
