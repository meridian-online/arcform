//! The published surface, enumerated.
//!
//! `arcform` exports a spec loader and the operations' words, and nothing else. That is a promise, and promises made
//! only in prose get broken by a stray `pub` in an unrelated commit. This test reads
//! the source and fails when the surface changes — widening it is then a deliberate
//! act with a diff to argue about, not a side effect.
//!
//! # Why it reads every file, and reads them with a lexer
//!
//! Rust lets an inherent `impl Manifest { pub fn … }` sit in *any* module of the
//! crate, and a `pub fn` on an exported type is exported whether anyone meant it or
//! not. A scan that looks at a hand-picked list of modules, or that truncates each
//! file at its first `#[cfg(test)]`, misses both of those shapes — a helper added to
//! `Manifest` from an unrelated module, or a `pub fn` placed after an inline test
//! module, widens the API with the guard green.
//!
//! So: every `.rs` file under `src/` is scanned, and scanning goes through
//! `blank_non_code`, which blanks comments, string literals and char literals so that
//! `#[cfg(test)]` items can be removed by brace matching rather than by truncation.
//! `the_scanner_sees_through_the_shapes_that_would_fool_a_naive_scan` holds the
//! scanner itself to those two shapes.
//!
//! # What is checked
//!
//! 1. The set of module files is frozen — a new module is a deliberate act.
//! 2. The crate root exports `spec` and `words`, plus the doc-hidden `cli_main` under
//!    the `cli` feature; `Cargo.toml` gates the feature so `default-features = false`
//!    leaves `spec` and `words` alone at the root. `words`' own items are frozen.
//! 3. `arcform::spec` re-exports exactly the documented contract.
//! 4. Every `impl` block on an exported type, `spec`'s or `words`', lives in that type's own module — so
//!    inherent methods (and trait impls) cannot be bolted on from somewhere this
//!    file does not freeze.
//! 5. Those modules' `pub` items are frozen.
//! 6. No `use … as …` renames an exported type, which would slip an `impl` past (4).
//! 7. The schema types' and `words`' types' derive lists are frozen — a derive on an exported type is
//!    public API too.
//! 8. `Error` stays `#[non_exhaustive]`.
//!
//! Struct *fields* are not frozen. The exported types are the spec schema, and the
//! schema is expected to grow; a new field is a spec change reviewed as a spec change.
//!
//! If a change here is intentional: update the lists, update the contract doc in
//! `src/spec.rs`, and treat it as a version-visible change to the crate.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

// ---------------------------------------------------------------- the contract

/// Every type, constant and function `arcform::spec` re-exports, and the module that
/// owns it. An `impl` on any of these names may only appear in its owning file.
const EXPORTED: [(&str, &str); 185] = [
    ("Answer", "error.rs"),
    ("Manifest", "manifest.rs"),
    ("Step", "manifest.rs"),
    ("Severity", "manifest.rs"),
    ("MeasureHistory", "manifest.rs"),
    ("HistoryWindow", "manifest.rs"),
    ("Param", "manifest.rs"),
    ("InputKind", "manifest.rs"),
    ("InputSpec", "manifest.rs"),
    ("Defaults", "manifest.rs"),
    ("RetryPolicy", "manifest.rs"),
    ("RetryOn", "manifest.rs"),
    ("RetryClass", "manifest.rs"),
    ("TargetConfig", "manifest.rs"),
    ("PublishMode", "manifest.rs"),
    ("Hooks", "manifest.rs"),
    ("Notify", "manifest.rs"),
    ("NotifyOn", "manifest.rs"),
    ("AssetOverride", "manifest.rs"),
    ("PackPin", "manifest.rs"),
    ("MANIFEST_FILENAME", "manifest.rs"),
    ("protocol_declared_extensions", "manifest.rs"),
    // A block of steps and a wait: the list a block works through, the answers it
    // reads as "not there", and what a wait is for. Each is the type of a `Step` field.
    ("ForEach", "block.rs"),
    ("NotFound", "block.rs"),
    ("Wait", "block.rs"),
    ("WaitFor", "block.rs"),
    ("JsonMatch", "block.rs"),
    // Read-only vetted DuckDB extension metadata and Query.Farm pinned key fingerprints.
    ("ExtensionSource", "extension_meta.rs"),
    ("VettedExtensionInfo", "extension_meta.rs"),
    ("vetted_extensions", "extension_meta.rs"),
    ("QUERY_FARM_PREFIX", "extension_meta.rs"),
    ("QUERY_FARM_KEY_FINGERPRINTS", "extension_meta.rs"),
    // Named connections to databases other than the Protocol's own.
    ("Connection", "connection.rs"),
    ("ConnectionType", "connection.rs"),
    ("needs_apple_silicon", "connection.rs"),
    // The pure session prelude that attaches those connections in a DuckDB process.
    ("connection_prelude", "connection/prelude.rs"),
    ("PreludeMode", "connection/prelude.rs"),
    ("PreludeOptions", "connection/prelude.rs"),
    ("ConnectionPrelude", "connection/prelude.rs"),
    ("PreludeTempFile", "connection/prelude.rs"),
    ("RequiredExtension", "connection/prelude.rs"),
    ("SkippedConnection", "connection/prelude.rs"),
    ("ConnectionDescriptor", "connection/prelude.rs"),
    ("IMPLICIT_ENGINE_ALIAS", "connection/prelude.rs"),
    // What `arc database` answers with: a database's tables, one table's columns and
    // keys, and the files a sample was written to.
    ("TableRef", "database/types.rs"),
    ("TableEntry", "database/types.rs"),
    ("TableKind", "database/types.rs"),
    ("TableDescription", "database/types.rs"),
    ("ColumnEntry", "database/types.rs"),
    ("ColumnStats", "database/types.rs"),
    ("ForeignKey", "database/types.rs"),
    ("Sample", "database/types.rs"),
    ("SampleFile", "database/types.rs"),
    ("Limit", "database/types.rs"),
    ("Limits", "database/types.rs"),
    ("QueryIn", "database/types.rs"),
    ("DatabaseError", "database/types.rs"),
    ("DatabaseErrorCode", "database/types.rs"),
    ("Precondition", "precondition.rs"),
    ("ModifiedAfterConfig", "precondition.rs"),
    ("FreshConfig", "precondition.rs"),
    ("ToolConfig", "precondition.rs"),
    // The write path: an edit as a value, its application, and the gated result.
    ("PathPart", "edit.rs"),
    ("Landing", "edit.rs"),
    ("SpecEdit", "edit.rs"),
    ("ValidatedSpec", "edit.rs"),
    ("apply_edits", "edit.rs"),
    ("apply_yaml_edits", "edit.rs"),
    ("create_spec", "edit.rs"),
    ("edit_spec", "edit.rs"),
    ("ensure_manifest_secret", "edit.rs"),
    // The record path: an exploration promoted into a step, and the ownership
    // marker that licenses regeneration of what the machine wrote.
    ("RecordedStep", "record.rs"),
    ("record_step", "record.rs"),
    ("amend_step_sql", "record.rs"),
    ("GENERATED_MARKER", "record.rs"),
    ("sql_is_generated", "record.rs"),
    // An operation's model, given without a Protocol: what a preview runs is
    // what the record path writes.
    ("OperationRequest", "record.rs"),
    ("DeclaredOutput", "record.rs"),
    ("OutputKind", "record.rs"),
    ("OperationModel", "record.rs"),
    ("operation_model", "record.rs"),
    // What a SQL statement is read as, for an app that asks as a person types.
    ("RecognisedOperation", "record.rs"),
    ("recognise_statement", "record.rs"),
    // Local history: the middle tier between undo and version control, and
    // the checkpointed roads machine edits take through it.
    ("LocalHistory", "history.rs"),
    ("HistoryEntry", "history.rs"),
    ("HistoryKind", "history.rs"),
    // The way arc was reached when an entry was written: arc's two words are
    // values of this type, and a library caller names its own as one.
    ("HistoryWay", "history.rs"),
    ("HISTORY_MAX_ENTRIES", "history.rs"),
    ("HISTORY_MERGE_WINDOW", "history.rs"),
    // The log a protocol's folder holds, one line per version: its name, so
    // a caller that reads the log does not spell it a second time.
    ("VERSIONS_FILENAME", "history.rs"),
    ("VersionLine", "history.rs"),
    ("VersionPlace", "history.rs"),
    ("version_place", "history.rs"),
    // The variable that names the way the command line records under.
    ("HISTORY_WAY_ENV", "history.rs"),
    // Who made a version, named on its line beside the way, and the explorer's
    // name in arc's configuration, which an app reads and sets so a person is
    // one author in the app and the terminal.
    ("HistoryAuthor", "author.rs"),
    ("AUTHOR_ENV", "author.rs"),
    ("AUTHOR_MAX_CHARS", "author.rs"),
    ("CONFIG_ENV", "author.rs"),
    ("config_path", "author.rs"),
    ("configured_author", "author.rs"),
    ("set_configured_author", "author.rs"),
    ("edit_spec_with_history", "history.rs"),
    ("record_step_with_history", "history.rs"),
    // Reading a Protocol an agent wrote, with arc's own rules: the chart check,
    // where its database is, what its newest run made, the run its report
    // names, and its version log.
    ("ChartFinding", "chart_check.rs"),
    ("CheckedCharts", "chart_check.rs"),
    ("chart_tables", "chart_check.rs"),
    ("check_chart", "chart_check.rs"),
    ("check_charts", "chart_check.rs"),
    ("check_charts_for_target", "chart_check.rs"),
    ("RunTables", "protocol_read.rs"),
    ("protocol_db_path", "protocol_read.rs"),
    ("protocol_db_path_for_target", "protocol_read.rs"),
    ("runs_dir", "protocol_read.rs"),
    ("run_tables", "protocol_read.rs"),
    ("report_run", "protocol_read.rs"),
    ("read_versions", "protocol_read.rs"),
    // Reading a Protocol without running it: steps, statements, declarations, and assets.
    ("ReadOptions", "protocol_reading.rs"),
    ("read_protocol", "protocol_reading.rs"),
    ("read_sql_statements", "protocol_reading.rs"),
    ("ProtocolReading", "protocol_reading.rs"),
    ("StepReading", "protocol_reading.rs"),
    ("StepKind", "protocol_reading.rs"),
    ("OperatorRef", "protocol_reading.rs"),
    ("OperatorRole", "protocol_reading.rs"),
    ("OperatorRoles", "protocol_reading.rs"),
    ("operator_roles", "protocol_reading.rs"),
    ("WithFault", "protocol_reading.rs"),
    ("OperatorStepAsset", "protocol_reading.rs"),
    ("OperatorStepAssets", "protocol_reading.rs"),
    ("CheckWithResult", "protocol_reading.rs"),
    ("check_operator_with", "protocol_reading.rs"),
    ("operator_catalog_names", "protocol_reading.rs"),
    ("operator_preview_sql", "protocol_reading.rs"),
    ("default_stage_for_operator", "protocol_reading.rs"),
    ("StatementForm", "protocol_reading.rs"),
    ("StatementReading", "protocol_reading.rs"),
    ("Declared", "protocol_reading.rs"),
    ("AssetReading", "protocol_reading.rs"),
    // Parsing a Protocol-bound Markdown report and extracting its dependencies.
    ("DEFAULT_REPORT_FILENAME", "report_parse.rs"),
    ("report_path", "report_parse.rs"),
    ("ReportFrontmatter", "report_parse.rs"),
    ("ValueRef", "report_parse.rs"),
    ("LookupLiteral", "report_parse.rs"),
    ("RunField", "report_parse.rs"),
    ("ValueFormat", "report_parse.rs"),
    ("ValueBinding", "report_parse.rs"),
    ("TableDirective", "report_parse.rs"),
    ("ChartEmbed", "report_parse.rs"),
    ("ReportNode", "report_parse.rs"),
    ("ParsedReport", "report_parse.rs"),
    ("ReportDependencies", "report_parse.rs"),
    ("parse_report", "report_parse.rs"),
    ("report_dependencies", "report_parse.rs"),
    // Validating and resolving a Protocol-bound Markdown report.
    ("SummaryStep", "report_resolve.rs"),
    ("SummaryAsset", "report_resolve.rs"),
    ("SummaryCheck", "report_resolve.rs"),
    ("RunSummary", "report_resolve.rs"),
    ("run_summary", "report_resolve.rs"),
    ("TableSource", "report_resolve.rs"),
    ("GuardStatus", "report_resolve.rs"),
    ("ResolvedTable", "report_resolve.rs"),
    ("ResolvedChart", "report_resolve.rs"),
    ("ResolvedBlock", "report_resolve.rs"),
    ("ResolvedReport", "report_resolve.rs"),
    ("DiagnosticSeverity", "report_resolve.rs"),
    ("ReportDiagnostic", "report_resolve.rs"),
    ("ReportCheckResult", "report_resolve.rs"),
    ("check_report", "report_resolve.rs"),
    ("check_report_markdown", "report_resolve.rs"),
    ("resolve_report", "report_resolve.rs"),
    // Local secrets management: manifest service secrets, discovery, and DuckDB prelude builder.
    ("ServiceSecret", "secrets.rs"),
    ("ServiceSecretType", "secrets.rs"),
    ("SecretRequirement", "secrets.rs"),
    ("SecretConsumer", "secrets.rs"),
    ("DeclaredSecret", "secrets.rs"),
    ("SecretSourceKind", "secrets.rs"),
    ("RequiredSecretExtension", "secrets.rs"),
    ("SecretPreludeOptions", "secrets.rs"),
    ("SecretPrelude", "secrets.rs"),
    ("required_secrets", "secrets.rs"),
    ("build_secret_prelude", "secrets.rs"),
    // Checking a step's shell command lines (parse and allowed-programs rules).
    ("CommandFault", "shell.rs"),
    ("check_step_commands", "shell.rs"),
    ("Error", "error.rs"),
    ("Result", "error.rs"),
];

/// Every type `arcform::words` publishes, and the module that owns it. Kept apart
/// from `EXPORTED`, which is compared exactly with `spec`'s re-exports, and joined to
/// it wherever an impl's location or a rename is checked.
const WORDS_EXPORTED: [(&str, &str); 8] = [
    ("Alias", "words.rs"),
    ("OperationKind", "words.rs"),
    ("OperationWords", "words.rs"),
    ("Stage", "words.rs"),
    ("Matched", "words.rs"),
    ("Rank", "words.rs"),
    ("Candidate", "words.rs"),
    ("Hit", "words.rs"),
];

/// Every module file in the crate. Frozen so a new one cannot be added without
/// passing under the checks below.
const MODULE_FILES: [&str; 250] = [
    "asset.rs",
    "asset_kind.rs",
    // Who made a version, and the configuration file that names the explorer.
    "author.rs",
    // Blocks of steps and waits: their types and the rules on what a block may hold.
    "block.rs",
    // DuckDB table readers for lists and writing a list block's items table.
    "block_tables.rs",
    // A folder held open while a file in it is replaced. Private to the crate.
    "bound_dir.rs",
    "bridge.rs",
    "chart_check.rs",
    // Has Brightfield draw a chart or dashboard to a PNG. Private to the crate.
    "chart_render.rs",
    // Reads a check or measure step's file as one query. Private to the crate.
    "check.rs",
    "cli.rs",
    // The `arc assets` verbs. Private to the crate.
    "cli/assets.rs",
    // Clap CLI argument and subcommand definitions. Private to the crate.
    "cli/commands.rs",
    // How `arc run` and `arc registry run` start a run. Private to the crate.
    "cli/run.rs",
    "cli/tests.rs",
    // The `connections:` schema and its validation: named databases a Protocol reads
    // from, holding the names of credential variables and never their values.
    "connection.rs",
    // Which connections a SQL step, check, measure, or hook actually uses, and the
    // filtered prelude that attaches only those. Private to the crate.
    "connection/needs.rs",
    // Reads a passthrough step's query in its connection's dialect and writes the DuckDB
    // SQL that runs it there. Private to the crate.
    "connection/passthrough.rs",
    // The pure session prelude that attaches those connections in a DuckDB process.
    "connection/prelude.rs",
    // Snowflake browser OAuth (`SNOWFLAKE$LOCAL_APPLICATION`) sign-in and token refresh.
    // Private to the crate.
    "connection/snowflake_signin.rs",
    "contract.rs",
    // `arc database`: opens a database other than the Protocol's own, read-only, behind
    // one interface. Private to the crate.
    "database.rs",
    // Google BigQuery specifics for `arc database` and SQL view rewriting: catalogue
    // queries, dry-run byte budgets, sampling and quoting. Private to the crate.
    "database/bigquery.rs",
    // What each kind of database says of its tables, keys and kept statistics. Private
    // to the crate.
    "database/catalog.rs",
    // Databricks specifics for `arc database`: Unity Catalog queries, sampling and
    // Databricks SQL quoting. Private to the crate.
    "database/databricks.rs",
    // MongoDB browsing and shared pymongo runner under uv. Private to the crate.
    "database/mongodb.rs",
    // SQL Server (MSSQL) specifics for `arc database`: catalogue queries, sampling and
    // T-SQL quoting. Private to the crate.
    "database/mssql.rs",
    // A sample of one table to Parquet, with the parent rows its keys name. Private to
    // the crate.
    "database/sample.rs",
    // `arc database serve`: one long-lived JSON-lines browsing session. Private to the
    // crate.
    "database/serve.rs",
    // Snowflake specifics for `arc database`: SHOW-based metadata reads, SAMPLE sampling,
    // and Snowflake SQL quoting. Private to the crate.
    "database/snowflake.rs",
    // The answers `arc database` gives, as plain values.
    "database/types.rs",
    // Reads a DuckDB SQL step from DuckDB 2.0's own parse of it. Private to the crate.
    "duckdb_lineage.rs",
    // A SQL file's tokens, asked of the DuckDB command line that runs it. Private to the
    // crate.
    "duckdb_tokens.rs",
    "edit.rs",
    "engine.rs",
    // The pins of the DuckDB extensions a Protocol declares. Private to the crate.
    "engine/extension_pins.rs",
    // What a Protocol's SQL installs, read as DuckDB's command line reads it. Private to the crate.
    "engine/extension_scan.rs",
    "engine/extension_tests.rs",
    "engine/tests.rs",
    "error.rs",
    // Read-only vetted DuckDB extension metadata and Query.Farm pinned key fingerprints.
    "extension_meta.rs",
    // The shared fetch cache: one transfer per URL however many Protocols want it.
    // Private to the crate — a store is a run-time facility, not a schema.
    "fetch_cache.rs",
    // The `finetype` command line run behind its version floor, for the MCP tools
    // and `arc table profile`. Private to the crate.
    "finetype_cli.rs",
    "history.rs",
    "ingress_meta.rs",
    "inspect.rs",
    "introspect.rs",
    "introspect/tests.rs",
    "lake/check.rs",
    "lake/commit.rs",
    "lake/descriptor.rs",
    "lake/edge_check.rs",
    "lake/meta.rs",
    "lake/mod.rs",
    "lake/publish.rs",
    "lake/rebase.rs",
    "lake/reference_index.rs",
    "lake/row_counts.rs",
    "lake/store.rs",
    "lake/test_server.rs",
    "lib.rs",
    // Machine-level local downloaded assets: compiled-in pack catalogue, atomic store,
    // verified downloader, safe extraction, and integrity checks. Private to the crate
    // and kept free of `clap`.
    "local_assets/catalogue.rs",
    "local_assets/download.rs",
    "local_assets/inspect.rs",
    "local_assets/mod.rs",
    // The packs a run needs: staleness, preflight, the download policy. Private to the
    // crate.
    "local_assets/run_plan.rs",
    "local_assets/store.rs",
    "local_assets/verify.rs",
    "main.rs",
    "manifest.rs",
    // The `arc mcp` server (behind the `mcp` feature): a stdio JSON-RPC MCP
    // entry point that federates the FineType CLI and exposes protocol-run +
    // operator-describe. Private to the crate — it exports nothing at the root.
    "mcp/finetype.rs",
    "mcp/hero.rs",
    "mcp/mod.rs",
    // Makes a file new, following no link, for the steps that fetch or extract. Private to
    // the crate: it exports nothing.
    "new_file.rs",
    // The end-of-run summary, `arc runs show`, and the signed webhook. Private to the
    // crate: it exports nothing.
    "notify.rs",
    // `arc object`: a published object read from its URL and checked. Private to the
    // crate: it exports nothing.
    "object.rs",
    "operator.rs",
    // `analyse_text`, VADER sentiment and whatlang language detection. Private to the
    // crate: it exports nothing.
    "operator/analyse_text.rs",
    // `archive_create`, over `zip`, `tar` and `flate2`. Private to the crate: it exports
    // nothing.
    "operator/archive_create.rs",
    // `archive_extract`, and the zip half of it. Private to the crate: it exports nothing.
    "operator/archive_extract.rs",
    // The tar and gzip half of `archive_extract`. Private to the crate: it exports nothing.
    "operator/archive_stream.rs",
    // Works out a parameter's `x-at-most` bound on the data a step reads, for the run's
    // refusal and for a description. Private to the crate: it exports nothing.
    "operator/bound.rs",
    // Shared transactional DuckDB table-column rewrite helper for local column operators.
    // Private to the crate: it exports nothing.
    "operator/column_transform.rs",
    // `convert_charset`, character-set transcoding over `encoding_rs`. Private to the
    // crate: it exports nothing.
    "operator/convert_charset.rs",
    // `database_write`, a table written to a declared connection in one transaction.
    // Private to the crate: it exports nothing.
    "operator/database_write.rs",
    // `datapackage_describe`, over the `finetype` command. Private to the crate: it exports
    // nothing.
    "operator/datapackage_describe.rs",
    // `describe_write`, a table's dictionary and schema and the Protocol's lineage.
    // Private to the crate: it exports nothing.
    "operator/describe_write.rs",
    // Holds a describe step's descriptor to the Parquet it describes, as SQL. Private to
    // the crate: it exports nothing.
    "operator/descriptor_check.rs",
    // `dlt`, over an embedded Python script. Private to the crate: it exports nothing.
    "operator/dlt.rs",
    // `ducklake_publish`, split out of `operator.rs` because it is a module's worth of
    // code on its own. Private to the crate like every operator: it exports nothing.
    "operator/ducklake_publish.rs",
    // `ducklake_write`, the lake publish step over `lake/`, in a file of its own for the
    // same reason. Private to the crate: it exports nothing.
    "operator/ducklake_write.rs",
    // `encrypt_column`, deterministic AES-256-SIV column encryption over `aes-siv`.
    // Private to the crate: it exports nothing.
    "operator/encrypt_column.rs",
    // `evtx_read`, a Windows event log as a table. Private to the crate: it exports nothing.
    "operator/evtx_read.rs",
    // `find_topics`, over an embedded Python script. Private to the crate: it exports
    // nothing.
    "operator/find_topics.rs",
    // `finetype_validate`, and how arc finds FineType's DuckDB extension. Private to the
    // crate: it exports nothing.
    "operator/finetype_validate.rs",
    // `frictionless_validate`, over an embedded Python script. Private to the crate: it
    // exports nothing.
    "operator/frictionless_validate.rs",
    // `google_sheets_write`, over the Sheets API. Private to the crate: it exports nothing.
    "operator/google_sheets_write.rs",
    // Request headers a step takes from declared secrets. Private to the crate: it exports
    // nothing.
    "operator/headers_env.rs",
    // `highs`, over an embedded Python script. Private to the crate: it exports nothing.
    "operator/highs.rs",
    // `hmmlearn`, over an embedded Python script. Private to the crate: it exports nothing.
    "operator/hmmlearn.rs",
    // `html_link_discover`, over ureq. Private to the crate: it exports nothing.
    "operator/html_link_discover.rs",
    // `http_fetch`, over ureq. Private to the crate: it exports nothing.
    "operator/http_fetch.rs",
    // `image_embed`, image vectors from a CLIP model over `tract`. Private to the crate:
    // it exports nothing.
    "operator/image_embed.rs",
    // `lake_descriptor`, the step form of `arc lake descriptor` over `lake/descriptor.rs`.
    // Private to the crate: it exports nothing.
    "operator/lake_descriptor.rs",
    // `model_store`, a trained model table kept as a folder of files. Private to the
    // crate: it exports nothing.
    "operator/model_store.rs",
    // `mongodb_read`, reading a MongoDB collection or aggregation pipeline into a table.
    // Private to the crate: it exports nothing.
    "operator/mongodb_read.rs",
    // `opendal_fetch`, over OpenDAL. Private to the crate: it exports nothing.
    "operator/opendal_fetch.rs",
    "operator/opendal_list.rs",
    "operator/opendal_put.rs",
    // `pack_probe`, a test-only operator that requires the packs its `with:` names.
    // Compiled into debug builds only; it exports nothing.
    "operator/pack_probe.rs",
    // Writes the embedded Python scripts to disk for `uv run`, and checks their paths. Private
    // to the crate: it exports nothing.
    "operator/packaged_script.rs",
    // `parquet_export`, a table or view as a Parquet file. Private to the crate: it exports
    // nothing.
    "operator/parquet_export.rs",
    // `parse_international_address`, address parsing over libpostal. Private to the crate:
    // it exports nothing.
    "operator/parse_international_address.rs",
    // `pdf_read`, a PDF's text and metadata as a table. Private to the crate: it exports
    // nothing.
    "operator/pdf_read.rs",
    // `bun` and `uvr`, which run a script the Protocol carries, and the checks they share
    // with `uv`. Private to the crate: it exports nothing.
    "operator/pinned_script.rs",
    // Runs a child process for the operators that wrap one. Private to the crate: it exports
    // nothing.
    "operator/process.rs",
    // `reconcile`, matching against a reconciliation service over ureq. Private to the
    // crate: it exports nothing.
    "operator/reconcile.rs",
    // `reduce_columns`: the step's `with:`, refusals and assets, and the PCA, SVD and
    // t-SNE it runs, compiled only under `reduce-columns`. Private to the crate: they
    // export nothing.
    "operator/reduce_columns.rs",
    "operator/reduce_columns/solve.rs",
    // The generated Reference section of each operator's README, and the test that
    // holds the READMEs to it. Compiled only for tests; it exports nothing.
    "operator/reference.rs",
    // `rules`, rule induction and subgroup discovery under `uv`. Private to the crate:
    // it exports nothing.
    "operator/rules.rs",
    // `run_protocol`, subflow execution step in a file of its own. Private to the crate:
    // it exports nothing.
    "operator/run_protocol.rs",
    // `sklearn_linear`, a softmax regression or linear SVM trained with scikit-learn. Private
    // to the crate: it exports nothing.
    "operator/sklearn_linear.rs",
    // `sklearn_mlp`, neural network training with scikit-learn under `uv`. Private to the
    // crate: it exports nothing.
    "operator/sklearn_mlp.rs",
    // `splink`, over an embedded Python script. Private to the crate: it exports nothing.
    "operator/splink.rs",
    // `standardise_contact`, names and phone numbers over `human_name` and `phonenumber`.
    // Private to the crate: it exports nothing.
    "operator/standardise_contact.rs",
    // `stata_write`, over `polars-readstat-rs`. Private to the crate: it exports nothing.
    "operator/stata_write.rs",
    // `statistics_read`, a SAS, SPSS or Stata file as a table. Private to the crate: it
    // exports nothing.
    "operator/statistics_read.rs",
    // `statsforecast`, over an embedded Python script. Private to the crate: it exports
    // nothing.
    "operator/statsforecast.rs",
    "operator/store.rs",
    // `surprise`, over an embedded Python script. Private to the crate: it exports nothing.
    "operator/surprise.rs",
    // The rows of a table as the values `stata_write` and `google_sheets_write` can hold.
    // Private to the crate: it exports nothing.
    "operator/table_cells.rs",
    // Loads the rows of a file-reading operator into tables in one transaction. Private to
    // the crate: it exports nothing.
    "operator/table_load.rs",
    "operator/tests.rs",
    "operator/tests/datapackage_describe.rs",
    "operator/tests/fetch_cache.rs",
    "operator/tests/finetype_validate.rs",
    "operator/tests/packaged_scripts.rs",
    "operator/tests/parquet_export.rs",
    "operator/tests/processes.rs",
    "operator/tests/protected_writes.rs",
    "operator/tests/step_secrets.rs",
    "operator/tests/transport.rs",
    "operator/tests/umap_project.rs",
    "operator/tests/uv_scripts.rs",
    // `umap_project`, over an embedded Python script. Private to the crate: it exports
    // nothing.
    "operator/umap_project.rs",
    // `uv`, which runs a Python script the Protocol carries. Private to the crate: it exports
    // nothing.
    "operator/uv.rs",
    // The one request a wait makes to an address. Private to the crate; no operator.
    "operator/wait_address.rs",
    // Unit tests of the operators' `with:` schemas. Compiled only for tests; it exports
    // nothing.
    "operator/with_schema_tests.rs",
    // `ydf`, over an embedded Python script. Private to the crate: it exports nothing.
    "operator/ydf.rs",
    // `ydf_analyze`, explaining a forest `ydf` saved. Private to the crate: it exports
    // nothing.
    "operator/ydf_analyze.rs",
    // `ydf_apply`, scoring with a forest `ydf` saved. Private to the crate: it exports
    // nothing.
    "operator/ydf_apply.rs",
    "owned_folder.rs",
    "precondition.rs",
    "protocol_files.rs",
    // What an application reads from a Protocol it did not write.
    "protocol_read.rs",
    // Reading a Protocol without running it: steps, statements, declarations, and assets.
    "protocol_reading.rs",
    // `arc test`: a Protocol run against checked-in fixtures in place of its fetches.
    // Private to the crate.
    "protocol_test/fixture.rs",
    "protocol_test/mod.rs",
    "protocol_test/plan.rs",
    "protocol_test/report.rs",
    "protocol_test/run.rs",
    "protocol_test/served.rs",
    "protocol_test/spec.rs",
    "protocol_tree.rs",
    "record.rs",
    "record/acquire_ddl_ops.rs",
    "record/arguments.rs",
    "record/column_ops.rs",
    "record/database_ops.rs",
    "record/extension_ops.rs",
    "record/format_ops.rs",
    "record/join_ops.rs",
    "record/ml_ops.rs",
    "record/model_ops.rs",
    "record/reader_ops.rs",
    "record/row_ops.rs",
    "record/simulate_ops.rs",
    "record/sink_ops.rs",
    "record/spatial_ops.rs",
    "record/stats_ops.rs",
    "record/table_ops.rs",
    "record/tests.rs",
    "record/tests/arguments.rs",
    "record/tests/basic_operations.rs",
    "record/tests/catalogue.rs",
    "record/tests/column_operations.rs",
    "record/tests/extensions.rs",
    "record/tests/operator_steps.rs",
    "record/tests/recording.rs",
    "record/tests/recording_operations.rs",
    "record/tests/rewriting.rs",
    "record/tests/row_operations.rs",
    "record/tests/sinks.rs",
    "record/tests/step_details.rs",
    "record/tests/table_operations.rs",
    "record/text_ops.rs",
    "registry/cache.rs",
    "registry/index.rs",
    "registry/mod.rs",
    "registry/resolve.rs",
    "registry/run.rs",
    "registry/transport.rs",
    // Remote asset freshness checks (conditional HTTP HEAD and OpenDAL S3 stat). Private
    // to the crate.
    "remote_freshness.rs",
    // The report `arc report write` writes beside a Protocol. Private to the crate.
    "report.rs",
    // Parser and dependency extraction for Protocol-bound Markdown reports.
    "report_parse.rs",
    // Validator, offline RunSummary, and resolver for Protocol-bound Markdown reports.
    "report_resolve.rs",
    "runner.rs",
    // Runs a block of steps (its condition, and later its list and retries); private to
    // the crate.
    "runner/block_run.rs",
    "runner/run_log.rs",
    "runner/run_log_upload_tests.rs",
    "runner/staleness.rs",
    // Runs or skips one step of a Protocol; private to the crate.
    "runner/step_run.rs",
    "runner/tests.rs",
    "runner/tests/captures.rs",
    "runner/tests/child_runs.rs",
    "runner/tests/connections.rs",
    "runner/tests/directory_assets.rs",
    "runner/tests/engine_version.rs",
    "runner/tests/glob_patterns.rs",
    "runner/tests/hooks.rs",
    "runner/tests/loaded_extensions.rs",
    "runner/tests/outputs.rs",
    "runner/tests/parameters.rs",
    "runner/tests/preconditions.rs",
    "runner/tests/preflight.rs",
    "runner/tests/retries.rs",
    "runner/tests/run_log.rs",
    "runner/tests/run_secrets.rs",
    "runner/tests/staleness.rs",
    "runner/tests/step_kinds.rs",
    "runner/tests/steps.rs",
    "runner/tests/upstream.rs",
    // Runs a wait until what it waits for is there; private to the crate.
    "runner/wait_run.rs",
    // The in-memory DuckDB the DuckLake code opens, with scan read-ahead off.
    // Private to the crate.
    "scratch_duckdb.rs",
    // Local secrets management: service secret declarations, discovery, and DuckDB
    // CREATE TEMP SECRET prelude builder. Private runtime helpers stay pub(crate).
    "secrets.rs",
    "sftp.rs",
    // The shell every `command:` runs on (brush, pinned) and `arc shell`. Private to
    // the crate.
    "shell.rs",
    // `arc skills`: the agent skills embedded by `build.rs`, listed and installed.
    // Private to the crate.
    "skills.rs",
    "spec.rs",
    "sql_tree.rs",
    "state.rs",
    // What a step an operator makes is given: `arc step describe`. Private to the
    // crate, and compiled only with the CLI.
    "step_describe.rs",
    // Shared OpenDAL credential/operator builder and `arc storage ls` bridge. Private to
    // the crate.
    "storage.rs",
    // Subflow protocol resolution, workspace mirroring, transitive hashing, and zero-copy file exchange.
    // Private to the crate.
    "subflow.rs",
    // Native DuckDB JSON Schema validation and FineType extension fallback for `arc table validate`
    // and `finetype_validate@1`. Private to the crate.
    "table_validate.rs",
    // Stream-aware terminal output formatting, colour gating, and structured diagnostics.
    // Private to the crate.
    "terminal.rs",
    // The name of the program running arc, from `ARC_USER_AGENT`, put first in the
    // User-Agent of arc's requests. Private to the crate.
    "user_agent.rs",
    // What each operation is called: its title, its sentence and the words other
    // tools use for it, from Meridian's operation catalogue, and its stage. Published, and its
    // items frozen in `the_words_module_declares_only_contracted_items`.
    "words.rs",
    // Where a Protocol that names no `db:` keeps its working database: arc's data
    // folder, keyed to the Protocol directory. Private to the crate — the folder is a
    // run-time facility, as the fetch cache is, not a schema.
    "working_db.rs",
];

/// The derives on each exported schema type, frozen. A derive on an exported type is
/// public API — `Serialize` hands every consumer a round-trip, `PartialEq` a
/// comparison contract — so growing or shrinking a list here is a version-visible
/// change to the crate, reviewed like one.
///
/// `Serialize` is on the lists because *generated*-manifest emission — `create_spec`
/// in the write path, and `arc`'s own `arc init` scaffolding — serialises into a
/// place that has no manifest yet, the one case with no author bytes to lose. It is
/// explicitly **out of contract** for any other use — see the round-trip warning in
/// `src/spec.rs`: editing an existing spec goes through the write path, which splices
/// original bytes and never re-serialises. This freeze keeps any change to that
/// arrangement a deliberate, version-visible act instead of a silent drift.
const FROZEN_DERIVES: [(&str, &str, &[&str]); 131] = [
    (
        "block.rs",
        "ForEach",
        &["Debug", "Clone", "Serialize", "Deserialize"],
    ),
    (
        "block.rs",
        "NotFound",
        &["Debug", "Clone", "Copy", "PartialEq", "Eq"],
    ),
    (
        "block.rs",
        "Wait",
        &["Debug", "Clone", "Serialize", "Deserialize"],
    ),
    (
        "block.rs",
        "WaitFor",
        &["Debug", "Clone", "Serialize", "Deserialize"],
    ),
    (
        "block.rs",
        "JsonMatch",
        &["Debug", "Clone", "Serialize", "Deserialize"],
    ),
    (
        "words.rs",
        "Alias",
        &["Debug", "Clone", "PartialEq", "Eq", "Deserialize"],
    ),
    (
        "words.rs",
        "OperationKind",
        &[
            "Debug",
            "Clone",
            "Copy",
            "PartialEq",
            "Eq",
            "Hash",
            "Default",
            "Serialize",
            "Deserialize",
        ],
    ),
    (
        "words.rs",
        "OperationWords",
        &["Debug", "Clone", "PartialEq", "Eq", "Deserialize"],
    ),
    (
        "words.rs",
        "Stage",
        &["Debug", "Clone", "Copy", "PartialEq", "Eq", "Hash"],
    ),
    (
        "words.rs",
        "Matched",
        &["Debug", "Clone", "PartialEq", "Eq"],
    ),
    ("words.rs", "Rank", &["Debug", "Clone", "PartialEq", "Eq"]),
    ("words.rs", "Candidate", &["Debug", "Clone", "Copy"]),
    ("words.rs", "Hit", &["Debug", "Clone", "PartialEq", "Eq"]),
    (
        "manifest.rs",
        "Param",
        &["Debug", "Clone", "Serialize", "Deserialize"],
    ),
    (
        "manifest.rs",
        "RetryPolicy",
        &["Debug", "Clone", "Serialize", "Deserialize"],
    ),
    (
        "manifest.rs",
        "RetryOn",
        &[
            "Debug",
            "Clone",
            "Copy",
            "PartialEq",
            "Eq",
            "Serialize",
            "Deserialize",
        ],
    ),
    (
        "manifest.rs",
        "RetryClass",
        &[
            "Debug",
            "Clone",
            "Copy",
            "PartialEq",
            "Eq",
            "Serialize",
            "Deserialize",
        ],
    ),
    (
        "manifest.rs",
        "Defaults",
        &["Debug", "Clone", "Serialize", "Deserialize"],
    ),
    (
        "manifest.rs",
        "Manifest",
        &["Debug", "Clone", "Serialize", "Deserialize"],
    ),
    (
        "manifest.rs",
        "TargetConfig",
        &[
            "Debug",
            "Clone",
            "Default",
            "PartialEq",
            "Eq",
            "Serialize",
            "Deserialize",
        ],
    ),
    (
        "manifest.rs",
        "PublishMode",
        &[
            "Debug",
            "Clone",
            "Copy",
            "Default",
            "PartialEq",
            "Eq",
            "Serialize",
            "Deserialize",
        ],
    ),
    (
        "manifest.rs",
        "Notify",
        &[
            "Debug",
            "Clone",
            "PartialEq",
            "Eq",
            "Serialize",
            "Deserialize",
        ],
    ),
    (
        "manifest.rs",
        "NotifyOn",
        &[
            "Debug",
            "Clone",
            "Copy",
            "PartialEq",
            "Eq",
            "Serialize",
            "Deserialize",
        ],
    ),
    (
        "manifest.rs",
        "MeasureHistory",
        &["Debug", "Clone", "PartialEq", "Eq", "Default"],
    ),
    (
        "manifest.rs",
        "HistoryWindow",
        &["Debug", "Clone", "Copy", "PartialEq", "Eq"],
    ),
    (
        "manifest.rs",
        "Severity",
        &[
            "Debug",
            "Clone",
            "Copy",
            "PartialEq",
            "Eq",
            "Serialize",
            "Deserialize",
        ],
    ),
    (
        "manifest.rs",
        "Step",
        &["Debug", "Clone", "Serialize", "Deserialize"],
    ),
    (
        "manifest.rs",
        "Hooks",
        &["Debug", "Clone", "Default", "Serialize", "Deserialize"],
    ),
    (
        "manifest.rs",
        "AssetOverride",
        &["Debug", "Clone", "Serialize", "Deserialize"],
    ),
    (
        "manifest.rs",
        "PackPin",
        &[
            "Debug",
            "Clone",
            "PartialEq",
            "Eq",
            "Serialize",
            "Deserialize",
        ],
    ),
    (
        "manifest.rs",
        "InputKind",
        &[
            "Debug",
            "Clone",
            "Copy",
            "PartialEq",
            "Eq",
            "Default",
            "Serialize",
            "Deserialize",
        ],
    ),
    (
        "manifest.rs",
        "InputSpec",
        &[
            "Debug",
            "Clone",
            "PartialEq",
            "Eq",
            "Serialize",
            "Deserialize",
        ],
    ),
    (
        "precondition.rs",
        "ModifiedAfterConfig",
        &["Debug", "Clone", "Serialize", "Deserialize"],
    ),
    (
        "precondition.rs",
        "FreshConfig",
        &["Debug", "Clone", "Serialize", "Deserialize"],
    ),
    // `Default` is on the list because a tool declaration has five fields of which a
    // caller sets two: it exists so the other three can be named once, as
    // `..Default::default()`, and the empty default is a shape `validate` refuses.
    (
        "precondition.rs",
        "ToolConfig",
        &["Debug", "Clone", "Default", "Serialize", "Deserialize"],
    ),
    (
        "precondition.rs",
        "Precondition",
        &["Debug", "Clone", "Serialize", "Deserialize"],
    ),
    (
        "connection.rs",
        "ConnectionType",
        &[
            "Debug",
            "Clone",
            "Copy",
            "PartialEq",
            "Eq",
            "Serialize",
            "Deserialize",
        ],
    ),
    (
        "connection.rs",
        "Connection",
        &[
            "Debug",
            "Clone",
            "PartialEq",
            "Eq",
            "Serialize",
            "Deserialize",
        ],
    ),
    // The prelude's values are plain data a caller builds, inspects and runs. Only the
    // descriptor is serde: it is what a run records of a connection.
    (
        "connection/prelude.rs",
        "PreludeMode",
        &["Debug", "Clone", "Copy", "PartialEq", "Eq"],
    ),
    (
        "connection/prelude.rs",
        "PreludeOptions",
        &["Debug", "Clone", "PartialEq", "Eq"],
    ),
    (
        "connection/prelude.rs",
        "RequiredExtension",
        &["Debug", "Clone", "PartialEq", "Eq"],
    ),
    (
        "connection/prelude.rs",
        "ConnectionDescriptor",
        &[
            "Debug",
            "Clone",
            "PartialEq",
            "Eq",
            "Serialize",
            "Deserialize",
        ],
    ),
    // `PreludeTempFile` and `ConnectionPrelude` implement `Debug` by hand, so it never
    // prints a credential they carry.
    (
        "connection/prelude.rs",
        "PreludeTempFile",
        &["Clone", "PartialEq", "Eq"],
    ),
    (
        "connection/prelude.rs",
        "SkippedConnection",
        &["Debug", "Clone", "PartialEq", "Eq"],
    ),
    (
        "connection/prelude.rs",
        "ConnectionPrelude",
        &["Clone", "PartialEq", "Eq"],
    ),
    // What `arc database` answers with. Each is a value that crosses a process boundary
    // as JSON, so each is serde both ways; the ones holding a share or a count as a
    // float are not `Eq`.
    (
        "database/types.rs",
        "TableRef",
        &[
            "Debug",
            "Clone",
            "PartialEq",
            "Eq",
            "Hash",
            "PartialOrd",
            "Ord",
            "Serialize",
            "Deserialize",
        ],
    ),
    (
        "database/types.rs",
        "TableEntry",
        &[
            "Debug",
            "Clone",
            "PartialEq",
            "Eq",
            "Serialize",
            "Deserialize",
        ],
    ),
    (
        "database/types.rs",
        "TableKind",
        &[
            "Debug",
            "Clone",
            "Copy",
            "PartialEq",
            "Eq",
            "Serialize",
            "Deserialize",
        ],
    ),
    (
        "database/types.rs",
        "TableDescription",
        &["Debug", "Clone", "PartialEq", "Serialize", "Deserialize"],
    ),
    (
        "database/types.rs",
        "ColumnEntry",
        &["Debug", "Clone", "PartialEq", "Serialize", "Deserialize"],
    ),
    (
        "database/types.rs",
        "ColumnStats",
        &["Debug", "Clone", "PartialEq", "Serialize", "Deserialize"],
    ),
    (
        "database/types.rs",
        "ForeignKey",
        &[
            "Debug",
            "Clone",
            "PartialEq",
            "Eq",
            "Serialize",
            "Deserialize",
        ],
    ),
    (
        "database/types.rs",
        "Sample",
        &[
            "Debug",
            "Clone",
            "PartialEq",
            "Eq",
            "Serialize",
            "Deserialize",
        ],
    ),
    (
        "database/types.rs",
        "SampleFile",
        &[
            "Debug",
            "Clone",
            "PartialEq",
            "Eq",
            "Serialize",
            "Deserialize",
        ],
    ),
    (
        "database/types.rs",
        "Limit",
        &[
            "Debug",
            "Clone",
            "Copy",
            "PartialEq",
            "Eq",
            "Serialize",
            "Deserialize",
        ],
    ),
    (
        "database/types.rs",
        "QueryIn",
        &[
            "Debug",
            "Clone",
            "Copy",
            "PartialEq",
            "Eq",
            "Serialize",
            "Deserialize",
        ],
    ),
    (
        "database/types.rs",
        "Limits",
        &[
            "Debug",
            "Clone",
            "Copy",
            "PartialEq",
            "Eq",
            "Serialize",
            "Deserialize",
        ],
    ),
    (
        "database/types.rs",
        "DatabaseError",
        &[
            "Debug",
            "Clone",
            "PartialEq",
            "Eq",
            "Serialize",
            "Deserialize",
        ],
    ),
    (
        "database/types.rs",
        "DatabaseErrorCode",
        &[
            "Debug",
            "Clone",
            "Copy",
            "PartialEq",
            "Eq",
            "Serialize",
            "Deserialize",
        ],
    ),
    // The edit values are plain data — comparable and cloneable so a caller can
    // build, inspect and log a proposed edit. Deliberately NOT serde types: an
    // edit travels inside a process, not over a wire, and keeping serde off the
    // list means no one can mistake it for a persistence format.
    (
        "edit.rs",
        "PathPart",
        &["Debug", "Clone", "PartialEq", "Eq"],
    ),
    ("edit.rs", "Landing", &["Debug", "Clone", "PartialEq", "Eq"]),
    (
        "edit.rs",
        "SpecEdit",
        &["Debug", "Clone", "PartialEq", "Eq"],
    ),
    ("edit.rs", "ValidatedSpec", &["Debug", "Clone"]),
    // Plain data like the edit values, and NOT serde types for the same
    // reason: a promotion travels inside a process, not over a wire.
    (
        "record.rs",
        "RecordedStep",
        &["Debug", "Clone", "PartialEq", "Eq"],
    ),
    (
        "record.rs",
        "RecognisedOperation",
        &["Debug", "Clone", "PartialEq"],
    ),
    // A request borrows its parts, so it is `Copy`; like a recorded step it is
    // NOT a serde type, since the JSON it holds is the caller's to send.
    ("record.rs", "OperationRequest", &["Debug", "Clone", "Copy"]),
    (
        "record.rs",
        "DeclaredOutput",
        &[
            "Debug",
            "Clone",
            "PartialEq",
            "Eq",
            "Serialize",
            "Deserialize",
        ],
    ),
    (
        "record.rs",
        "OutputKind",
        &[
            "Debug",
            "Clone",
            "Copy",
            "PartialEq",
            "Eq",
            "Serialize",
            "Deserialize",
        ],
    ),
    (
        "record.rs",
        "OperationModel",
        &["Debug", "Clone", "PartialEq", "Eq"],
    ),
    // The history values are plain data like the edit values, and NOT serde
    // types for the same reason; the store handle is a root path, cloneable
    // so a tool can hold one per surface.
    (
        "history.rs",
        "HistoryKind",
        &["Debug", "Clone", "Copy", "PartialEq", "Eq"],
    ),
    // A way is a value a caller passes and compares, like the kind; not
    // `Copy`, because a caller's own word is owned text.
    (
        "history.rs",
        "HistoryWay",
        &["Debug", "Clone", "PartialEq", "Eq"],
    ),
    // An author is a value a caller passes and compares, like the way.
    (
        "author.rs",
        "HistoryAuthor",
        &["Debug", "Clone", "PartialEq", "Eq"],
    ),
    (
        "history.rs",
        "HistoryEntry",
        &["Debug", "Clone", "PartialEq", "Eq"],
    ),
    ("history.rs", "LocalHistory", &["Debug", "Clone"]),
    (
        "history.rs",
        "VersionPlace",
        &["Debug", "Clone", "PartialEq", "Eq"],
    ),
    (
        "history.rs",
        "VersionLine",
        &["Debug", "Clone", "PartialEq", "Eq"],
    ),
    (
        "chart_check.rs",
        "ChartFinding",
        &["Debug", "Clone", "PartialEq", "Eq"],
    ),
    (
        "protocol_read.rs",
        "RunTables",
        &["Debug", "Clone", "PartialEq", "Eq"],
    ),
    (
        "protocol_reading.rs",
        "ReadOptions",
        &["Debug", "Clone", "Default", "PartialEq", "Eq", "Serialize"],
    ),
    (
        "protocol_reading.rs",
        "ProtocolReading",
        &["Debug", "Clone", "PartialEq", "Eq", "Serialize"],
    ),
    (
        "protocol_reading.rs",
        "StepReading",
        &["Debug", "Clone", "PartialEq", "Eq", "Serialize"],
    ),
    (
        "protocol_reading.rs",
        "StepKind",
        &["Debug", "Clone", "Copy", "PartialEq", "Eq", "Serialize"],
    ),
    (
        "protocol_reading.rs",
        "OperatorRef",
        &["Debug", "Clone", "PartialEq", "Eq", "Serialize"],
    ),
    (
        "protocol_reading.rs",
        "OperatorRole",
        &["Debug", "Clone", "PartialEq", "Eq", "Serialize"],
    ),
    (
        "protocol_reading.rs",
        "OperatorRoles",
        &["Debug", "Clone", "PartialEq", "Eq", "Serialize"],
    ),
    (
        "protocol_reading.rs",
        "WithFault",
        &["Debug", "Clone", "PartialEq", "Eq", "Serialize"],
    ),
    (
        "protocol_reading.rs",
        "OperatorStepAsset",
        &["Debug", "Clone", "PartialEq", "Eq", "Serialize"],
    ),
    (
        "protocol_reading.rs",
        "OperatorStepAssets",
        &["Debug", "Clone", "PartialEq", "Eq", "Serialize"],
    ),
    (
        "protocol_reading.rs",
        "CheckWithResult",
        &["Debug", "Clone", "PartialEq", "Eq", "Serialize"],
    ),
    (
        "protocol_reading.rs",
        "StatementForm",
        &["Debug", "Clone", "Copy", "PartialEq", "Eq", "Serialize"],
    ),
    (
        "protocol_reading.rs",
        "StatementReading",
        &["Debug", "Clone", "PartialEq", "Eq", "Serialize"],
    ),
    (
        "protocol_reading.rs",
        "Declared",
        &["Debug", "Clone", "PartialEq", "Eq", "Serialize"],
    ),
    (
        "protocol_reading.rs",
        "AssetReading",
        &["Debug", "Clone", "PartialEq", "Eq", "Serialize"],
    ),
    (
        "report_parse.rs",
        "ReportFrontmatter",
        &["Debug", "Clone", "PartialEq", "Eq"],
    ),
    (
        "report_parse.rs",
        "ValueRef",
        &["Debug", "Clone", "PartialEq", "Eq"],
    ),
    (
        "report_parse.rs",
        "LookupLiteral",
        &["Debug", "Clone", "PartialEq", "Eq"],
    ),
    (
        "report_parse.rs",
        "RunField",
        &["Debug", "Clone", "Copy", "PartialEq", "Eq"],
    ),
    (
        "report_parse.rs",
        "ValueFormat",
        &["Debug", "Clone", "Copy", "PartialEq", "Eq"],
    ),
    (
        "report_parse.rs",
        "ValueBinding",
        &["Debug", "Clone", "PartialEq", "Eq"],
    ),
    (
        "report_parse.rs",
        "TableDirective",
        &["Debug", "Clone", "PartialEq", "Eq"],
    ),
    (
        "report_parse.rs",
        "ChartEmbed",
        &["Debug", "Clone", "PartialEq", "Eq"],
    ),
    (
        "report_parse.rs",
        "ReportNode",
        &["Debug", "Clone", "PartialEq", "Eq"],
    ),
    (
        "report_parse.rs",
        "ParsedReport",
        &["Debug", "Clone", "PartialEq", "Eq"],
    ),
    (
        "report_parse.rs",
        "ReportDependencies",
        &["Debug", "Clone", "PartialEq", "Eq", "Default"],
    ),
    (
        "report_resolve.rs",
        "SummaryStep",
        &["Debug", "Clone", "PartialEq", "Serialize", "Deserialize"],
    ),
    (
        "report_resolve.rs",
        "SummaryAsset",
        &["Debug", "Clone", "PartialEq", "Serialize", "Deserialize"],
    ),
    (
        "report_resolve.rs",
        "SummaryCheck",
        &["Debug", "Clone", "PartialEq", "Serialize", "Deserialize"],
    ),
    (
        "report_resolve.rs",
        "RunSummary",
        &["Debug", "Clone", "PartialEq", "Serialize", "Deserialize"],
    ),
    (
        "report_resolve.rs",
        "TableSource",
        &["Debug", "Clone", "PartialEq"],
    ),
    (
        "report_resolve.rs",
        "GuardStatus",
        &["Debug", "Clone", "PartialEq", "Eq"],
    ),
    (
        "report_resolve.rs",
        "ResolvedTable",
        &["Debug", "Clone", "PartialEq", "Eq"],
    ),
    (
        "report_resolve.rs",
        "ResolvedChart",
        &["Debug", "Clone", "PartialEq", "Eq"],
    ),
    (
        "report_resolve.rs",
        "ResolvedBlock",
        &["Debug", "Clone", "PartialEq", "Eq"],
    ),
    (
        "report_resolve.rs",
        "ResolvedReport",
        &["Debug", "Clone", "PartialEq"],
    ),
    (
        "report_resolve.rs",
        "DiagnosticSeverity",
        &["Debug", "Clone", "Copy", "PartialEq", "Eq"],
    ),
    (
        "report_resolve.rs",
        "ReportDiagnostic",
        &["Debug", "Clone", "PartialEq", "Eq"],
    ),
    (
        "report_resolve.rs",
        "ReportCheckResult",
        &["Debug", "Clone", "PartialEq", "Eq"],
    ),
    (
        "secrets.rs",
        "ServiceSecretType",
        &[
            "Debug",
            "Clone",
            "Copy",
            "PartialEq",
            "Eq",
            "Hash",
            "Serialize",
            "Deserialize",
        ],
    ),
    (
        "secrets.rs",
        "ServiceSecret",
        &[
            "Debug",
            "Clone",
            "PartialEq",
            "Eq",
            "Serialize",
            "Deserialize",
        ],
    ),
    (
        "secrets.rs",
        "SecretRequirement",
        &[
            "Debug",
            "Clone",
            "PartialEq",
            "Eq",
            "Serialize",
            "Deserialize",
        ],
    ),
    (
        "secrets.rs",
        "SecretConsumer",
        &[
            "Debug",
            "Clone",
            "PartialEq",
            "Eq",
            "Serialize",
            "Deserialize",
        ],
    ),
    (
        "secrets.rs",
        "DeclaredSecret",
        &[
            "Debug",
            "Clone",
            "PartialEq",
            "Eq",
            "Serialize",
            "Deserialize",
        ],
    ),
    (
        "secrets.rs",
        "SecretSourceKind",
        &[
            "Debug",
            "Clone",
            "Copy",
            "PartialEq",
            "Eq",
            "Hash",
            "Serialize",
            "Deserialize",
        ],
    ),
    (
        "secrets.rs",
        "RequiredSecretExtension",
        &[
            "Debug",
            "Clone",
            "PartialEq",
            "Eq",
            "Serialize",
            "Deserialize",
        ],
    ),
    (
        "secrets.rs",
        "SecretPreludeOptions",
        &["Debug", "Clone", "Default", "PartialEq", "Eq"],
    ),
    (
        "secrets.rs",
        "SecretPrelude",
        &["Debug", "Clone", "Default", "PartialEq", "Eq"],
    ),
    (
        "shell.rs",
        "CommandFault",
        &["Debug", "Clone", "PartialEq", "Eq", "Serialize"],
    ),
    (
        "error.rs",
        "Answer",
        &["Debug", "Clone", "Copy", "PartialEq", "Eq"],
    ),
    ("error.rs", "Error", &["Debug", "thiserror::Error"]),
    (
        "extension_meta.rs",
        "ExtensionSource",
        &["Debug", "Clone", "Copy", "PartialEq", "Eq", "Hash"],
    ),
    (
        "extension_meta.rs",
        "VettedExtensionInfo",
        &["Debug", "Clone", "Copy", "PartialEq", "Eq"],
    ),
];

// ------------------------------------------------------------------- reading

fn src_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("src")
}

fn src(file: &str) -> String {
    let path = src_root().join(file);
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()))
}

/// Every `.rs` file under `src/`, as a path relative to `src/`, sorted.
fn module_files() -> Vec<String> {
    fn walk(dir: &Path, base: &Path, out: &mut Vec<String>) {
        let entries = std::fs::read_dir(dir).unwrap_or_else(|e| panic!("read {dir:?}: {e}"));
        for entry in entries {
            let path = entry.expect("readable dir entry").path();
            if path.is_dir() {
                walk(&path, base, out);
            } else if path.extension().is_some_and(|e| e == "rs") {
                out.push(
                    path.strip_prefix(base)
                        .expect("under src/")
                        .to_string_lossy()
                        .into_owned(),
                );
            }
        }
    }
    let mut out = Vec::new();
    walk(&src_root(), &src_root(), &mut out);
    out.sort();
    out
}

// -------------------------------------------------------------- the scanner

/// A copy of `source` in which every byte belonging to a comment, a string literal
/// or a char literal is replaced by a space (newlines kept, so offsets and line
/// structure are preserved).
///
/// Everything else here scans the blanked copy and slices the original at the same
/// offsets. That is what makes brace matching trustworthy: a `{` inside a doc
/// comment or a YAML fixture string cannot throw the item boundaries off.
fn blank_non_code(source: &str) -> String {
    let bytes = source.as_bytes();
    let n = bytes.len();
    let mut out = bytes.to_vec();

    fn blank(out: &mut [u8], from: usize, to: usize) {
        let to = to.min(out.len());
        for b in out.iter_mut().take(to).skip(from) {
            if *b != b'\n' {
                *b = b' ';
            }
        }
    }

    let ident_byte = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
    let mut i = 0usize;
    while i < n {
        match bytes[i] {
            b'/' if i + 1 < n && bytes[i + 1] == b'/' => {
                let end = bytes[i..]
                    .iter()
                    .position(|b| *b == b'\n')
                    .map_or(n, |k| i + k);
                blank(&mut out, i, end);
                i = end;
            }
            b'/' if i + 1 < n && bytes[i + 1] == b'*' => {
                let mut depth = 1usize;
                let mut j = i + 2;
                while j < n && depth > 0 {
                    if bytes[j] == b'/' && j + 1 < n && bytes[j + 1] == b'*' {
                        depth += 1;
                        j += 2;
                    } else if bytes[j] == b'*' && j + 1 < n && bytes[j + 1] == b'/' {
                        depth -= 1;
                        j += 2;
                    } else {
                        j += 1;
                    }
                }
                blank(&mut out, i, j);
                i = j;
            }
            // Raw and byte strings: `r"…"`, `r#"…"#`, `b"…"`, `br#"…"#`.
            b'r' | b'b' if !(i > 0 && ident_byte(bytes[i - 1])) => {
                let raw = bytes[i] == b'r';
                let mut j = i + 1;
                if !raw && j < n && bytes[j] == b'r' {
                    j += 1;
                }
                let hash_start = j;
                while j < n && bytes[j] == b'#' {
                    j += 1;
                }
                let hashes = j - hash_start;
                if j < n && bytes[j] == b'"' {
                    let escapes = hashes == 0 && !raw && bytes[i] == b'b';
                    let mut k = j + 1;
                    let end = loop {
                        if k >= n {
                            break n;
                        }
                        if escapes && bytes[k] == b'\\' {
                            k += 2;
                            continue;
                        }
                        if bytes[k] == b'"'
                            && bytes[k + 1..].iter().take(hashes).all(|b| *b == b'#')
                        {
                            break (k + 1 + hashes).min(n);
                        }
                        k += 1;
                    };
                    blank(&mut out, i, end);
                    i = end;
                } else {
                    i += 1;
                }
            }
            b'"' => {
                let mut k = i + 1;
                while k < n {
                    match bytes[k] {
                        b'\\' => k += 2,
                        b'"' => break,
                        _ => k += 1,
                    }
                }
                blank(&mut out, i, (k + 1).min(n));
                i = (k + 1).min(n);
            }
            b'\'' => {
                // A char literal, or a lifetime. `'\n'` and `'a'` are literals;
                // `'a` on its own is a lifetime and must not open a "string".
                let is_char_literal =
                    (i + 1 < n && bytes[i + 1] == b'\\') || (i + 2 < n && bytes[i + 2] == b'\'');
                if is_char_literal {
                    let mut k = i + 1;
                    while k < n {
                        match bytes[k] {
                            b'\\' => k += 2,
                            b'\'' => break,
                            _ => k += 1,
                        }
                    }
                    blank(&mut out, i, (k + 1).min(n));
                    i = (k + 1).min(n);
                } else {
                    i += 1;
                }
            }
            _ => i += 1,
        }
    }

    String::from_utf8(out).expect("blanking only ever writes spaces over whole tokens")
}

/// `source` with every `#[cfg(test)]` item removed — the attribute and the item it
/// applies to, found by brace matching on the blanked copy rather than by chopping
/// the file at the first occurrence.
fn without_test_items(source: &str) -> String {
    const ATTR: &str = "#[cfg(test)]";
    let mut code = blank_non_code(source);
    let mut kept = source.to_string();

    while let Some(at) = code.find(ATTR) {
        let bytes = code.as_bytes();
        let mut i = at + ATTR.len();
        // Walk to the end of the attributed item: either `;` or a balanced `{…}`.
        let end = loop {
            if i >= bytes.len() {
                break bytes.len();
            }
            match bytes[i] {
                b';' => break i + 1,
                b'{' => {
                    let mut depth = 0usize;
                    let mut j = i;
                    while j < bytes.len() {
                        match bytes[j] {
                            b'{' => depth += 1,
                            b'}' => {
                                depth -= 1;
                                if depth == 0 {
                                    break;
                                }
                            }
                            _ => {}
                        }
                        j += 1;
                    }
                    break (j + 1).min(bytes.len());
                }
                _ => i += 1,
            }
        };
        kept.replace_range(at..end, "");
        code.replace_range(at..end, "");
    }
    kept
}

const ITEM_KEYWORDS: [&str; 8] = [
    "fn", "struct", "enum", "type", "const", "trait", "mod", "union",
];

/// Names of `pub` item declarations (not fields, not `pub(crate)`, not test helpers).
fn pub_items(source: &str) -> BTreeSet<String> {
    let code = blank_non_code(&without_test_items(source));
    let mut items = BTreeSet::new();
    for line in code.lines() {
        let line = line.trim_start();
        let Some(rest) = line.strip_prefix("pub ") else {
            continue;
        };
        let mut words = rest.split_whitespace();
        let Some(keyword) = words.next() else {
            continue;
        };
        if !ITEM_KEYWORDS.contains(&keyword) {
            continue;
        }
        let Some(raw) = words.next() else { continue };
        let name: String = raw
            .chars()
            .take_while(|c| c.is_alphanumeric() || *c == '_')
            .collect();
        if !name.is_empty() {
            items.insert(name);
        }
    }
    items
}

/// Names bound by `pub use` statements.
fn pub_use_names(source: &str) -> BTreeSet<String> {
    let body = blank_non_code(&without_test_items(source));
    let mut names = BTreeSet::new();
    let mut rest = body.as_str();
    while let Some(at) = rest.find("pub use ") {
        let tail = &rest[at + "pub use ".len()..];
        let end = tail.find(';').expect("a `pub use` must be terminated");
        let statement = &tail[..end];
        let listed = match (statement.find('{'), statement.rfind('}')) {
            (Some(open), Some(close)) => statement[open + 1..close].to_string(),
            _ => statement.rsplit("::").next().unwrap_or("").to_string(),
        };
        for name in listed.split(',') {
            let name = name.trim();
            if !name.is_empty() {
                names.insert(name.to_string());
            }
        }
        rest = &tail[end..];
    }
    names
}

/// The self type of every `impl` block in `source`: the name after `impl` for an
/// inherent impl, the name after `for` for a trait impl, in both cases reduced to
/// the last path segment with generics stripped.
fn impl_self_types(source: &str) -> Vec<String> {
    let body = blank_non_code(&without_test_items(source));
    let bytes = body.as_bytes();
    let mut found = Vec::new();
    let mut i = 0usize;
    while let Some(offset) = body[i..].find("impl") {
        let at = i + offset;
        i = at + 4;
        // `impl` must be the first token on its line, and a whole keyword.
        if !body[..at]
            .rsplit('\n')
            .next()
            .unwrap_or("")
            .trim()
            .is_empty()
        {
            continue;
        }
        if bytes
            .get(at + 4)
            .is_some_and(|b| b.is_ascii_alphanumeric() || *b == b'_')
        {
            continue;
        }
        let Some(brace) = body[at..].find('{') else {
            continue;
        };
        let header = &body[at + 4..at + brace];
        let header = header.split(" where ").next().unwrap_or(header);
        let header = strip_leading_generics(header);
        // A trait impl names the self type after `for`.
        let target = split_on_top_level_for(header).unwrap_or(header);
        let name = target
            .trim()
            .trim_start_matches('&')
            .split(['<', ' ', '\t'])
            .next()
            .unwrap_or("")
            .rsplit("::")
            .next()
            .unwrap_or("")
            .trim()
            .to_string();
        if !name.is_empty() {
            found.push(name);
        }
    }
    found
}

fn strip_leading_generics(header: &str) -> &str {
    let trimmed = header.trim_start();
    if !trimmed.starts_with('<') {
        return trimmed;
    }
    let mut depth = 0usize;
    for (idx, ch) in trimmed.char_indices() {
        match ch {
            '<' => depth += 1,
            '>' => {
                depth -= 1;
                if depth == 0 {
                    return &trimmed[idx + 1..];
                }
            }
            _ => {}
        }
    }
    trimmed
}

/// The text after a top-level ` for ` — i.e. one not nested inside `<…>` or `(…)`.
fn split_on_top_level_for(header: &str) -> Option<&str> {
    let bytes = header.as_bytes();
    let mut depth = 0usize;
    for idx in 0..bytes.len() {
        match bytes[idx] {
            b'<' | b'(' => depth += 1,
            b'>' | b')' => depth = depth.saturating_sub(1),
            b'f' if depth == 0
                && header[idx..].starts_with("for ")
                && (idx == 0 || !bytes[idx - 1].is_ascii_alphanumeric()) =>
            {
                return Some(&header[idx + 4..]);
            }
            _ => {}
        }
    }
    None
}

/// Every `#[derive(…)]` block that annotates a `pub struct` or `pub enum`, as
/// (type name, derive list) pairs in source order. Attributes between the derive
/// and the item (`#[serde(untagged)]`, `#[non_exhaustive]`, …) are skipped.
fn pub_type_derives(source: &str) -> Vec<(String, Vec<String>)> {
    let code = blank_non_code(&without_test_items(source));
    let bytes = code.as_bytes();
    let mut found = Vec::new();
    let mut i = 0usize;
    const MARK: &str = "#[derive(";
    while let Some(offset) = code[i..].find(MARK) {
        let start = i + offset + MARK.len();
        let Some(close) = code[start..].find(')') else {
            break;
        };
        let derives: Vec<String> = code[start..start + close]
            .split(',')
            .map(|d| d.trim().to_string())
            .filter(|d| !d.is_empty())
            .collect();
        // Walk past `)]`, any further attributes, and whitespace to the item.
        let mut j = start + close + 2;
        loop {
            while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                j += 1;
            }
            if code[j..].starts_with("#[") {
                let mut depth = 0usize;
                while j < bytes.len() {
                    match bytes[j] {
                        b'[' => depth += 1,
                        b']' => {
                            depth -= 1;
                            if depth == 0 {
                                j += 1;
                                break;
                            }
                        }
                        _ => {}
                    }
                    j += 1;
                }
            } else {
                break;
            }
        }
        let rest = &code[j..];
        for keyword in ["pub struct ", "pub enum "] {
            if let Some(tail) = rest.strip_prefix(keyword) {
                let name: String = tail
                    .chars()
                    .take_while(|c| c.is_alphanumeric() || *c == '_')
                    .collect();
                if !name.is_empty() {
                    found.push((name, derives.clone()));
                }
                break;
            }
        }
        i = start + close;
    }
    found
}

fn frozen(names: &[&str]) -> BTreeSet<String> {
    names.iter().map(|s| (*s).to_string()).collect()
}

fn exported_names() -> BTreeSet<String> {
    EXPORTED
        .iter()
        .map(|(name, _)| (*name).to_string())
        .collect()
}

// --------------------------------------------------------------------- tests

/// The scanner's own regression test: the two shapes that defeat a naive scan — an
/// `impl` added from an unrelated module, and a `pub fn` after an inline test
/// module — must be visible to it.
#[test]
fn the_scanner_sees_through_the_shapes_that_would_fool_a_naive_scan() {
    // A `pub fn` sitting after an inline test module, mid-file.
    let after_test_module = "\
pub fn kept_before() {}
#[cfg(test)]
mod probe_helpers { pub fn helper() {} }
impl Manifest {
    pub fn probe_invisible(&self) -> usize { 0 }
}
pub fn kept_after() {}
";
    let items = pub_items(after_test_module);
    assert!(
        items.contains("kept_before") && items.contains("kept_after"),
        "items either side of an inline test module must both be seen: {items:?}"
    );
    assert!(
        items.contains("probe_invisible"),
        "a `pub fn` after a `#[cfg(test)]` item must be seen: {items:?}"
    );
    assert!(
        !items.contains("helper"),
        "items inside a `#[cfg(test)]` module are not surface: {items:?}"
    );
    assert_eq!(impl_self_types(after_test_module), ["Manifest"]);

    // Braces inside comments and string literals must not move item boundaries.
    let noisy = r####"
// } } } {
/// A doc comment with { unbalanced braces.
#[cfg(test)]
mod tests {
    const YAML: &str = "steps: [{ a: b }]";
    const RAW: &str = r#"{{{"#;
    fn brace() { let c = '{'; let _ = c; }
}
pub fn still_visible() {}
"####;
    assert!(
        pub_items(noisy).contains("still_visible"),
        "brace matching must ignore comments, strings and char literals"
    );

    // A trait impl's self type is the name after `for`, not the trait.
    assert_eq!(
        impl_self_types("impl serde::Serialize for Manifest {\n}\n"),
        ["Manifest"]
    );
    assert_eq!(
        impl_self_types("impl<T: Clone> Wrapper<T> {\n}\n"),
        ["Wrapper"]
    );
    assert_eq!(
        impl_self_types("impl crate::manifest::Manifest {\n}\n"),
        ["Manifest"]
    );

    // Derive lists are read through intervening attributes, and only pub types count.
    let derived = "\
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Precondition { A }
#[derive(Debug)]
struct Internal;
";
    assert_eq!(
        pub_type_derives(derived),
        [(
            "Precondition".to_string(),
            vec![
                "Debug".to_string(),
                "Clone".to_string(),
                "Serialize".to_string(),
                "Deserialize".to_string()
            ]
        )]
    );
}

/// The set of modules is frozen. Every check below walks this list, so a module
/// added without updating it would be a module nothing here looks at.
#[test]
fn the_module_list_is_frozen() {
    assert_eq!(
        module_files(),
        MODULE_FILES,
        "a new module under `src/` is not scanned by this file until it is listed \
         here. Add it, then re-read the checks below to see what it now has to obey."
    );
}

/// The crate root exports two modules. Everything else is private, so nothing behind
/// it — the runner, the engine, introspection, the registry, the operator catalog —
/// is reachable from outside.
#[test]
fn the_crate_root_exports_only_spec_words_and_the_gated_binary_entry_point() {
    let lib = src("lib.rs");

    assert_eq!(
        pub_items(&lib),
        frozen(&["spec", "words", "cli_main"]),
        "the crate root exports `pub mod spec`, `pub mod words` and, under the `cli` \
         feature, the doc-hidden binary entry point. Adding to this list widens the \
         contract."
    );

    assert!(
        pub_use_names(&lib).is_empty(),
        "the crate root must not re-export anything; put it in `spec` deliberately or \
         leave it private"
    );

    // `cli_main` runs `clap` over the *caller's* argv and can exit the caller's
    // process, so a library consumer must be able to compile it out entirely.
    assert!(
        lib.contains("#[cfg(feature = \"cli\")]\n#[doc(hidden)]\npub fn cli_main()"),
        "`cli_main` must stay `#[cfg(feature = \"cli\")]` and `#[doc(hidden)]` — with \
         `default-features = false` the crate root is `spec` and `words` and nothing else"
    );
    assert!(
        lib.contains("#[cfg(feature = \"cli\")]\nmod cli;"),
        "the `cli` module goes with `cli_main`; leaving it in would pull `clap` and \
         the command dispatch into a library-only build for no reason"
    );
}

/// The feature that gates the binary entry point has to exist, be on by default (so
/// `cargo build` still produces `arc`) and be required by the binary target. `cli`
/// also pulls in `http-fetch` — the ureq-backed HTTP ingress path — so a
/// `default-features = false` library consumer sheds both the argv parser and the
/// HTTP client (with its rustls/ring TLS stack) from its dependency graph.
#[test]
fn cargo_toml_gates_the_binary_entry_point() {
    let manifest =
        std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml"))
            .expect("Cargo.toml is readable");

    assert!(
        manifest.contains("default = [\"cli\"]"),
        "`cli` must be a default feature or `cargo build` stops producing the binary"
    );
    assert!(
        manifest.contains(
            "\ncli = [\"dep:clap\", \"http-fetch\", \"file-readers\", \"file-writers\", \
             \"image-embed\", \"reduce-columns\", \"dep:brush-core\", \"dep:brush-builtins\", \
             \"dep:tokio\"]"
        ),
        "the `cli` feature must be declared and own `clap`; it also pulls in \
         `http-fetch`, `file-readers`, `file-writers`, `image-embed` and `reduce-columns` so the \
         CLI-driven engine always ships the ingress, file-reading, file-writing, image and \
         column-reducing operators, and the shell `arc shell` runs a command line on. With the \
         feature off, neither the argv parser, nor ureq, nor the file parsers, nor the image \
         model, nor the matrix crates, nor the shell and its runtime is in a library consumer's \
         dependency graph"
    );
    assert!(
        manifest.contains(
            "\nreduce-columns = [\"dep:linfa-linalg\", \"dep:bhtsne\", \"dep:ndarray\", \
             \"dep:rayon\"]"
        ),
        "`reduce-columns` must be declared and own the matrix and t-SNE crates, so \
         turning it off (which `default-features = false` does) drops them"
    );
    let readers = ["polars-readstat-rs", "polars-core", "pdf-extract", "evtx"];
    let owned = readers.map(|name| format!("\"dep:{name}\"")).join(", ");
    assert!(
        manifest.contains(&format!("\nfile-readers = [{owned}]")),
        "`file-readers` must own the parsers of `statistics_read`, `pdf_read` and `evtx_read`"
    );
    for name in readers {
        assert!(
            manifest.lines().any(|line| {
                line.starts_with(&format!("{name} = {{")) && line.contains("optional = true")
            }),
            "`{name}` must be optional, or turning `file-readers` off still builds it"
        );
    }
    assert!(
        manifest.contains("clap = { version = \"4\", features = [\"derive\"], optional = true }"),
        "`clap` must be optional, or turning `cli` off still builds it"
    );
    // The ureq-backed HTTP ingress path (`http_fetch` + `html_link_discover` operators
    // and the `fresh` precondition's HEAD probe) is gated so a no-CLI consumer drops
    // ureq and, as its sole runtime consumer, the whole rustls/ring TLS stack. See
    // src/operator/http_fetch.rs for the reachability rationale.
    assert!(
        manifest.contains("\nhttp-fetch = [\"dep:ureq\", \"dep:rusty-s3\", \"dep:ring\"]"),
        "`http-fetch` must be declared and own `ureq`, so turning it off (which \
         `default-features = false` does) drops the HTTP client and its TLS stack. \
         It also owns `rusty-s3`, the request signer the lake publish object store uses, \
         and `ring`, which signs a Google service account's request for a token"
    );
    assert!(
        manifest.contains("\nfile-writers = [\"dep:polars-readstat-rs\", \"dep:polars-core\"]"),
        "`file-writers` must own the data-frame crates `stata_write` runs on, so a \
         library consumer does not build them"
    );
    for owned in ["ring", "polars-readstat-rs", "polars-core"] {
        let line = manifest
            .lines()
            .find(|line| line.starts_with(&format!("{owned} = ")))
            .unwrap_or_else(|| panic!("Cargo.toml has no `{owned}`"));
        assert!(line.contains("optional = true"), "{line}");
    }
    assert!(
        manifest.contains(
            "ureq = { version = \"2\", default-features = false, features = [\"tls\"], optional = true }"
        ),
        "`ureq` must be optional, or turning `http-fetch` off still builds it"
    );
    // `image_embed`'s model runtime and image decoders, which a library consumer that
    // only reads specs has no use for.
    assert!(
        manifest.contains("\nimage-embed = [\"dep:tract-onnx\", \"dep:image\"]"),
        "`image-embed` must own `tract-onnx` and `image`, so turning it off drops both"
    );
    for dependency in ["tract-onnx", "image"] {
        assert!(
            manifest
                .lines()
                .any(|line| line.starts_with(&format!("{dependency} = {{"))
                    && line.contains("optional = true")),
            "`{dependency}` must be optional, or turning `image-embed` off still builds it"
        );
    }
    // `url` parses `ducklake_write`'s `public_base` when a manifest loads, which every
    // build does: it is pure Rust and carries no TLS, so it is not gated.
    assert!(
        manifest.contains("\nurl = \"2\"\n"),
        "`url` must be a plain dependency: a build without `http-fetch` still validates \
         `ducklake_write`'s `public_base` with it"
    );
    // The names a consumer types: the crate is published, and imported, as
    // `arcform`; the command it installs stays `arc`.
    assert!(
        manifest.contains("[package]\nname = \"arcform\"\n")
            && manifest.contains("[lib]\nname = \"arcform\"\n")
            && manifest.contains("[[bin]]\nname = \"arc\"\n"),
        "the package and library are `arcform` (`use arcform::spec`) and the binary is \
         `arc`; renaming either breaks every consumer's import or every user's command"
    );
    assert!(
        manifest.contains(
            "[[bin]]\nname = \"arc\"\npath = \"src/main.rs\"\nrequired-features = [\"cli\"]\n"
        ),
        "the `arc` binary must require `cli`, so `--no-default-features` builds the \
         library alone instead of failing on a missing `cli_main`"
    );
}

/// The contract itself: what `arcform::spec` re-exports.
#[test]
fn the_spec_module_exports_exactly_the_documented_contract() {
    let spec = src("spec.rs");

    assert_eq!(
        pub_use_names(&spec),
        exported_names(),
        "`arcform::spec` is the published contract. If this assertion fails, either the \
         export was unintended — revert it — or it is intended, in which case update \
         `EXPORTED` here and the contract doc at the top of `src/spec.rs` together."
    );

    assert!(
        pub_items(&spec).is_empty(),
        "`spec` is a re-export list, not a home for new items: define them in the \
         module that owns them so there is one place to review"
    );
}

/// An `impl` on an exported type is public API wherever it is written — Rust does
/// not care which module it sits in. Pin each exported type's impls to its own
/// module, which is the only place the item lists below freeze.
#[test]
fn impls_on_exported_types_live_only_in_their_own_module() {
    let owners: std::collections::BTreeMap<&str, &str> =
        EXPORTED.into_iter().chain(WORDS_EXPORTED).collect();
    for file in MODULE_FILES {
        for target in impl_self_types(&src(file)) {
            let Some(owner) = owners.get(target.as_str()) else {
                continue;
            };
            assert_eq!(
                &file, owner,
                "`impl … {target}` in src/{file} widens the published API from a module \
                 no list in this file freezes. Inherent methods and trait impls on an \
                 exported type both belong in src/{owner}."
            );
        }
    }
}

/// A rename would let an `impl` on an exported type wear a name the check above does
/// not recognise. There is no reason to alias the schema types internally.
#[test]
fn no_module_renames_an_exported_type() {
    let mut exported = exported_names();
    exported.extend(WORDS_EXPORTED.iter().map(|(name, _)| (*name).to_string()));
    for file in MODULE_FILES {
        let code = blank_non_code(&src(file));
        for (lineno, line) in code.lines().enumerate() {
            let line = line.trim();
            if !line.starts_with("use ") && !line.starts_with("pub use ") {
                continue;
            }
            let Some(alias_at) = line.find(" as ") else {
                continue;
            };
            let before = &line[..alias_at];
            for name in &exported {
                assert!(
                    !before
                        .split(|c: char| !c.is_alphanumeric() && c != '_')
                        .any(|word| word == name),
                    "src/{file}:{} renames the exported type `{name}`; an `impl` on the \
                     alias would slip past the impl-location check",
                    lineno + 1
                );
            }
        }
    }
}

/// `arcform::words` is published whole, so each of its `pub` items is contract.
/// It holds the words and the lookups over them, and nothing that runs a step.
#[test]
fn the_words_module_declares_only_contracted_items() {
    assert_eq!(
        pub_items(&src("words.rs")),
        frozen(&[
            "Alias",
            "OperationKind",
            "OperationWords",
            "Stage",
            "name",
            "operations",
            "of",
            "stage",
            "landscape_commit",
            // The matcher: how well a text matches one operation, and every
            // operation a text finds.
            "Matched",
            "Rank",
            "Candidate",
            "Hit",
            "normalise",
            "rank",
            "search",
            // The search as `arc operation search` and `operation_search` give
            // it: each hit's detail line and JSON, and the array of them.
            "detail",
            "to_json",
            "search_json",
        ]),
        "`arcform::words` is published. A new `pub` item there widens the contract: \
         add it here deliberately, or make it `pub(crate)`"
    );
}

/// Inherent `pub fn`s on exported types are exported too. Freeze them, or the surface
/// grows every time someone reaches for a convenience method.
#[test]
fn exported_modules_declare_only_contracted_items() {
    assert_eq!(
        pub_items(&src("manifest.rs")),
        frozen(&[
            // Re-exported types.
            "Manifest",
            "Step",
            "Severity",
            "MeasureHistory",
            "HistoryWindow",
            "Param",
            "Defaults",
            "RetryPolicy",
            "RetryOn",
            "RetryClass",
            "TargetConfig",
            "PublishMode",
            "Hooks",
            "AssetOverride",
            "PackPin",
            "InputKind",
            "InputSpec",
            "Notify",
            "NotifyOn",
            "MANIFEST_FILENAME",
            "protocol_declared_extensions",
            // Re-exported entry points. Everything else on these types —
            // `new_project`, `has_sql_steps`, `Step::new`, `Step::is_sql` —
            // is `pub(crate)` on purpose: authoring and execution are not the contract.
            "load",
            "from_yaml_str",
            // Where the Protocol's database is, so an application that opens one
            // asks arc rather than spelling the rule a second time.
            "db_path",
            // The Protocol's steps. `steps:` may hold a block, so the list is read through
            // a method that says which steps are meant: the entries as written, each step
            // that runs something, or both in run order; and a block is found by itself
            // or by a step it holds.
            "top_level_steps",
            "top_level_steps_mut",
            "leaves",
            "in_run_order",
            "blocks",
            "block_of",
            "is_block",
        ]),
        "a `pub` item in `manifest.rs` is public API once its type is re-exported; \
         use `pub(crate)` unless you mean to promise it"
    );

    assert_eq!(
        pub_items(&src("block.rs")),
        frozen(&["ForEach", "NotFound", "Wait", "WaitFor", "JsonMatch"]),
        "a `pub` item in `block.rs` is public API once its types are re-exported; \
         use `pub(crate)` unless you mean to promise it"
    );

    assert_eq!(
        pub_items(&src("connection.rs")),
        frozen(&[
            // Re-exported types.
            "ConnectionType",
            "Connection",
            // `ConnectionType`'s reading of an `engine:` name and its three answers:
            // the name it is written as, the dialect its SQL is read in, and whether a
            // path it is given is a file on this machine. Validation is `pub(crate)`.
            "from_engine_name",
            "canonical_name",
            "dialect_name",
            "is_local_file",
            // Whether a connection type requires Apple silicon on macOS.
            "needs_apple_silicon",
        ]),
        "a `pub` item in `connection.rs` is public API once its types are re-exported; \
         use `pub(crate)` unless you mean to promise it"
    );

    assert_eq!(
        pub_items(&src("connection/prelude.rs")),
        frozen(&[
            // The session prelude: its builder, its options and what it returns.
            "connection_prelude",
            "PreludeMode",
            "PreludeOptions",
            "ConnectionPrelude",
            "PreludeTempFile",
            "RequiredExtension",
            "SkippedConnection",
            "ConnectionDescriptor",
            "IMPLICIT_ENGINE_ALIAS",
        ]),
        "a `pub` item in `connection/prelude.rs` is public API once its types are \
         re-exported; use `pub(crate)` unless you mean to promise it"
    );

    assert_eq!(
        pub_items(&src("database/types.rs")),
        frozen(&[
            // Re-exported types.
            "TableRef",
            "TableEntry",
            "TableKind",
            "TableDescription",
            "ColumnEntry",
            "ColumnStats",
            "ForeignKey",
            "Sample",
            "SampleFile",
            "Limit",
            "Limits",
            "QueryIn",
            "DatabaseError",
            "DatabaseErrorCode",
            // A table's name from its two parts, and an error's code as it is written.
            "new",
            "as_str",
        ]),
        "a `pub` item in `database/types.rs` is public API once its types are \
         re-exported; use `pub(crate)` unless you mean to promise it"
    );

    assert_eq!(
        pub_items(&src("precondition.rs")),
        frozen(&[
            "Precondition",
            "ModifiedAfterConfig",
            "FreshConfig",
            "ToolConfig",
            // `validate` is validation; `evaluate` and `evaluate_all` run commands and
            // stat files, so they are `pub(crate)` — this surface does not execute.
            "validate",
        ]),
        "a `pub` item in `precondition.rs` is public API once its type is re-exported"
    );

    assert_eq!(
        pub_items(&src("error.rs")),
        frozen(&["Answer", "Error", "Result"]),
        "`error.rs` contributes exactly the error type, the answer it carries and its alias"
    );

    assert_eq!(
        pub_items(&src("extension_meta.rs")),
        frozen(&[
            "ExtensionSource",
            "VettedExtensionInfo",
            "vetted_extensions",
            "QUERY_FARM_PREFIX",
            "QUERY_FARM_KEY_FINGERPRINTS",
        ]),
        "a `pub` item in `extension_meta.rs` is public API once re-exported; \
         use `pub(crate)` unless you mean to promise it"
    );

    assert_eq!(
        pub_items(&src("edit.rs")),
        frozen(&[
            // Re-exported types.
            "PathPart",
            "Landing",
            "SpecEdit",
            "ValidatedSpec",
            // Re-exported entry points.
            "apply_edits",
            "apply_yaml_edits",
            "create_spec",
            "edit_spec",
            "ensure_manifest_secret",
            // `ValidatedSpec`'s accessors and its atomic write. The splicing
            // internals — span resolution, extent derivation, the temp-file
            // dance — are private: the contract is the ops, not the mechanism.
            "text",
            "manifest",
            "write_to",
        ]),
        "a `pub` item in `edit.rs` is public API once its types are re-exported; \
         use `pub(crate)` unless you mean to promise it"
    );

    assert_eq!(
        pub_items(&src("history.rs")),
        frozen(&[
            // Re-exported types and the policy constants.
            "LocalHistory",
            "HistoryEntry",
            "HistoryKind",
            "HistoryWay",
            "HISTORY_MAX_ENTRIES",
            "HISTORY_MERGE_WINDOW",
            "VERSIONS_FILENAME",
            "VersionLine",
            "VersionPlace",
            "version_place",
            "HISTORY_WAY_ENV",
            // `HistoryKind` wire words on version history lines and snapshot names.
            "tag",
            "from_tag",
            // The way: arc's two words, the one constructor a caller's own
            // word passes through — which refuses what cannot be stored, and
            // arc's own words spelt by a caller — and the word to print.
            "TERMINAL",
            "MCP",
            "new",
            "as_str",
            // Re-exported entry points: the store handle's surface and the
            // checkpointed roads. The internals — the key hash, the entry
            // naming, the debounce mechanics — are private: the contract is
            // the tiers and the ordering, not the store format.
            //
            // Exactly two checkpointed roads, and no third for the model
            // rewrite: regenerating a marker-carrying model under `models/`
            // is a recorded non-goal for local history (a generated model is
            // a derivative of the manifest the net already snapshots — see
            // the `checkpoint` seam in `record.rs`). This frozen list is what
            // keeps that decision honest: an `amend_step_sql_with_history`
            // added on a whim would fail here.
            "open_default",
            "at_root",
            // The way travels on the handle, set once where a process opens
            // the store, so every recording call keeps its signature and a
            // checkpoint and the save after it cannot name different ways.
            "reached_by",
            // The author travels on the handle as the way does.
            "authored_by",
            "root",
            "record_save",
            // A save with the merge off: kind `Save`, an entry of its own
            // inside the merge window.
            "record_save_unmerged",
            "record_checkpoint",
            "entries",
            "read",
            "restore",
            // The same five on one file rather than a protocol directory:
            // a file beside the spec keeps a history of its own.
            "record_save_for_file",
            "record_save_unmerged_for_file",
            "record_checkpoint_for_file",
            // A text never written to its file, recorded in the store with a
            // line in the folder's log;
            // a call on a file with no directory twin.
            "record_unsaved_for_file",
            "entries_for_file",
            "read_for_file",
            "restore_for_file",
            "edit_spec_with_history",
            "record_step_with_history",
        ]),
        "a `pub` item in `history.rs` is public API once its types are re-exported; \
         use `pub(crate)` unless you mean to promise it"
    );

    assert_eq!(
        pub_items(&src("author.rs")),
        frozen(&[
            // Re-exported type, constants and entry points.
            "HistoryAuthor",
            "AUTHOR_ENV",
            "AUTHOR_MAX_CHARS",
            "CONFIG_ENV",
            "config_path",
            "configured_author",
            "set_configured_author",
            // The one constructor, which refuses what cannot be kept; the name to
            // print; and the order the process's author is found in.
            "new",
            "as_str",
            "resolve",
        ]),
        "a `pub` item in `author.rs` is public API once its types are re-exported; \
         use `pub(crate)` unless you mean to promise it"
    );

    assert_eq!(
        pub_items(&src("chart_check.rs")),
        frozen(&[
            // Re-exported types and entry points.
            "ChartFinding",
            "CheckedCharts",
            "chart_tables",
            "check_chart",
            "check_charts",
            "check_charts_for_target",
        ]),
        "a `pub` item in `chart_check.rs` is public API once its types are re-exported; \
         use `pub(crate)` unless you mean to promise it"
    );

    assert_eq!(
        pub_items(&src("protocol_read.rs")),
        frozen(&[
            // Re-exported type and entry points.
            "RunTables",
            "protocol_db_path",
            "protocol_db_path_for_target",
            "runs_dir",
            "run_tables",
            "report_run",
            "read_versions",
        ]),
        "a `pub` item in `protocol_read.rs` is public API once its types are re-exported; \
         use `pub(crate)` unless you mean to promise it"
    );

    assert_eq!(
        pub_items(&src("protocol_reading.rs")),
        frozen(&[
            "ReadOptions",
            "read_protocol",
            "read_sql_statements",
            "ProtocolReading",
            "StepReading",
            "StepKind",
            "OperatorRef",
            "OperatorRole",
            "OperatorRoles",
            "operator_roles",
            "WithFault",
            "OperatorStepAsset",
            "OperatorStepAssets",
            "CheckWithResult",
            "check_operator_with",
            "operator_catalog_names",
            "operator_preview_sql",
            "default_stage_for_operator",
            "StatementForm",
            "StatementReading",
            "Declared",
            "AssetReading",
        ]),
        "a `pub` item in `protocol_reading.rs` is public API once its types are re-exported; \
         use `pub(crate)` unless you mean to promise it"
    );

    assert_eq!(
        pub_items(&src("record.rs")),
        frozen(&[
            // Re-exported types and the ownership marker.
            "RecordedStep",
            "GENERATED_MARKER",
            // Re-exported entry points. The internals — the slug, the model
            // numbering, the checkpoint seam — are private: the contract is
            // the promotion and the ownership rule, not the mechanism.
            "record_step",
            "amend_step_sql",
            "sql_is_generated",
            // An operation's model without a Protocol, and the request and the
            // answer it takes and gives.
            "OperationRequest",
            "DeclaredOutput",
            "OutputKind",
            "OperationModel",
            "operation_model",
            // What a SQL statement is read as.
            "RecognisedOperation",
            "recognise_statement",
        ]),
        "a `pub` item in `record.rs` is public API once its type is re-exported; \
         use `pub(crate)` unless you mean to promise it"
    );

    assert_eq!(
        pub_items(&src("report_parse.rs")),
        frozen(&[
            "DEFAULT_REPORT_FILENAME",
            "report_path",
            "ReportFrontmatter",
            "ValueRef",
            "LookupLiteral",
            "RunField",
            "ValueFormat",
            "ValueBinding",
            "TableDirective",
            "ChartEmbed",
            "ReportNode",
            "ParsedReport",
            "ReportDependencies",
            "parse_report",
            "report_dependencies",
        ]),
        "a `pub` item in `report_parse.rs` is public API once its types are re-exported; \
         use `pub(crate)` unless you mean to promise it"
    );

    assert_eq!(
        pub_items(&src("report_resolve.rs")),
        frozen(&[
            "SummaryStep",
            "SummaryAsset",
            "SummaryCheck",
            "RunSummary",
            "run_summary",
            "TableSource",
            "GuardStatus",
            "ResolvedTable",
            "ResolvedChart",
            "ResolvedBlock",
            "ResolvedReport",
            "DiagnosticSeverity",
            "ReportDiagnostic",
            "ReportCheckResult",
            "has_errors",
            "check_report",
            "check_report_markdown",
            "resolve_report",
        ]),
        "a `pub` item in `report_resolve.rs` is public API once its types are re-exported; \
         use `pub(crate)` unless you mean to promise it"
    );

    assert_eq!(
        pub_items(&src("secrets.rs")),
        frozen(&[
            "ServiceSecretType",
            "ServiceSecret",
            "SecretRequirement",
            "SecretConsumer",
            "DeclaredSecret",
            "SecretSourceKind",
            "RequiredSecretExtension",
            "SecretPreludeOptions",
            "SecretPrelude",
            "required_secrets",
            "build_secret_prelude",
        ]),
        "a `pub` item in `secrets.rs` is public API once its types are re-exported; \
         use `pub(crate)` unless you mean to promise it"
    );

    assert_eq!(
        pub_items(&src("shell.rs")),
        frozen(&["CommandFault", "check_step_commands"]),
        "a `pub` item in `shell.rs` is public API once its types are re-exported; \
         use `pub(crate)` unless you mean to promise it"
    );
}

/// A derive on an exported type is part of the surface. Freeze the lists so neither
/// a new derive (`PartialEq`, another serde trait) nor a silent removal ships
/// without being reviewed as the API change it is. The `Serialize` entries carry a
/// health warning — see `FROZEN_DERIVES` and the round-trip note in `src/spec.rs`.
#[test]
fn the_schema_types_derive_exactly_what_is_recorded() {
    for owner in [
        "manifest.rs",
        "block.rs",
        "connection.rs",
        "connection/prelude.rs",
        "database/types.rs",
        "precondition.rs",
        "edit.rs",
        "record.rs",
        "history.rs",
        "chart_check.rs",
        "protocol_read.rs",
        "protocol_reading.rs",
        "report_parse.rs",
        "report_resolve.rs",
        "secrets.rs",
        "shell.rs",
        "error.rs",
        "extension_meta.rs",
        "words.rs",
    ] {
        let found = pub_type_derives(&src(owner));
        let expected: Vec<(String, Vec<String>)> = FROZEN_DERIVES
            .iter()
            .filter(|(file, _, _)| *file == owner)
            .map(|(_, name, derives)| {
                (
                    (*name).to_string(),
                    derives.iter().map(|d| (*d).to_string()).collect(),
                )
            })
            .collect();
        assert_eq!(
            found, expected,
            "src/{owner}: the derives on its pub types must match FROZEN_DERIVES — \
             changing a derive on an exported type is a version-visible API change"
        );
    }
}

/// The exported error type must stay `#[non_exhaustive]`: the engine behind the
/// private line keeps adding failure modes, and that must not break consumers.
#[test]
fn the_error_type_stays_non_exhaustive() {
    assert!(
        src("error.rs").contains("#[non_exhaustive]\npub enum Error"),
        "removing `#[non_exhaustive]` from `Error` makes every new engine failure a \
         breaking change for consumers"
    );
}

/// The library snippet in `docs/ARCHITECTURE.md` and the crate docs pins this crate's
/// version exactly, so one a release forgets to bump tells every reader of the published
/// docs to stay on the previous release.
#[test]
fn the_library_snippets_pin_this_version() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let pin = format!(
        "arcform = {{ version = \"={}\", default-features = false }}",
        env!("CARGO_PKG_VERSION")
    );
    for file in ["docs/ARCHITECTURE.md", "src/lib.rs", "src/spec.rs"] {
        let text =
            std::fs::read_to_string(root.join(file)).unwrap_or_else(|e| panic!("read {file}: {e}"));
        let snippets: Vec<&str> = text.lines().filter(|l| l.contains("arcform = {")).collect();
        assert!(
            !snippets.is_empty(),
            "{file} has no `arcform = {{ … }}` snippet"
        );
        for line in snippets {
            assert!(
                line.contains(&pin),
                "{file}: `{}` should pin the crate's version, as `{pin}`",
                line.trim()
            );
        }
    }
}
