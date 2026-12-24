use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use clap::{Parser, Subcommand, ValueEnum};

use crate::edit::{
    ATTRIBUTES_FILENAME, IGNORE_FILENAME, IgnoreList, MergeRule, write_ignore_list,
    write_merge_rule,
};
use crate::engine::{DuckDbEngine, Engine};
use crate::error::{Error, Result};
use crate::manifest::Manifest;
use crate::registry::transport::GitTarballTransport;
use crate::registry::{RunOptions, cache_root};
use crate::spec::{HistoryKind, HistoryWay, Landing, LocalHistory, PathPart, SpecEdit};
use crate::state::DuckDbStateBackend;
use crate::terminal::{self, VerbTone};

/// Default index URL — points to the (future) meridian-online/registry repo.
/// Override via `$ARCFORM_REGISTRY_INDEX` for testing or contributor mirrors.
const DEFAULT_INDEX_URL: &str =
    "https://raw.githubusercontent.com/meridian-online/registry/main/registry.yaml";

const INDEX_URL_ENV: &str = "ARCFORM_REGISTRY_INDEX";
const VERBOSE_ENV: &str = "ARCFORM_VERBOSE";

/// Colour output policy for `--color`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, ValueEnum)]
pub enum ColorArg {
    /// Emit colour only when writing to a terminal and NO_COLOR is unset.
    #[default]
    Auto,
    /// Always emit ANSI colour codes.
    Always,
    /// Never emit ANSI colour codes.
    Never,
}

impl From<ColorArg> for crate::terminal::ColorChoice {
    fn from(arg: ColorArg) -> Self {
        match arg {
            ColorArg::Auto => Self::Auto,
            ColorArg::Always => Self::Always,
            ColorArg::Never => Self::Never,
        }
    }
}

#[derive(Parser)]
#[command(
    name = "arc",
    version = env!("ARCFORM_VERSION_LINE"),
    about = "Local-first data pipeline engine"
)]
pub struct Cli {
    /// Verbose output (firehose). Also enabled via $ARCFORM_VERBOSE.
    #[arg(long, global = true)]
    pub verbose: bool,

    /// Control coloured terminal output: auto, always, or never.
    #[arg(long, value_enum, default_value_t = ColorArg::Auto, global = true)]
    pub color: ColorArg,

    /// Who is making the change: the name each version this command writes
    /// carries in the Protocol's version log, beside the way arc was reached.
    /// An agent declares its own name here. Also read from $ARCFORM_AUTHOR;
    /// without either, the name in arc's configuration, else the account's.
    #[arg(long, global = true, value_name = "NAME")]
    pub author: Option<String>,

    #[command(subcommand)]
    pub command: Commands,
}

#[derive(Subcommand)]
pub enum Commands {
    /// Initialize a new ArcForm project.
    Init {
        /// Project name, also used as the directory name: a lowercase letter, then
        /// lowercase letters, digits or underscores ([a-z][a-z0-9_]*).
        name: String,

        /// Generate a runnable Protocol from a Frictionless Data Package
        /// descriptor (semantic-typed fields + discovered foreignKeys) instead
        /// of an empty scaffold. `arc run` then runs the GENERATED manifest.
        #[arg(long = "from-descriptor", value_name = "DATAPACKAGE_JSON")]
        from_descriptor: Option<PathBuf>,
    },
    /// Create a new protocol: write `<DIR>/arcform.yaml` from scratch,
    /// through the same validation gate `arc run` loads with. Refuses if a
    /// spec already exists there — an existing spec may be hand-authored,
    /// and changes to it go through `edit-protocol`.
    CreateProtocol {
        /// Directory the protocol lives in (created if absent).
        dir: PathBuf,

        /// Protocol name: a lowercase letter, then lowercase letters, digits or
        /// underscores ([a-z][a-z0-9_]*). Defaults to the directory's file name.
        #[arg(long)]
        name: Option<String>,

        /// Engine CLI identifier (default: duckdb).
        #[arg(long)]
        engine: Option<String>,

        /// Database file path, relative to the protocol directory. Written to
        /// `arcform.yaml` as `db:` only when passed; without it the database is
        /// `<name>.duckdb` in arc's data folder (`$ARCFORM_DB_DIR`, else
        /// `~/.arcform/db`), keyed to the protocol directory, and not in the directory.
        #[arg(long)]
        db: Option<String>,
    },

    /// Edit an existing protocol's arcform.yaml in place. The edit is applied
    /// to the original bytes, validated by the same loader `arc run` uses,
    /// and written atomically — or refused with the reason, leaving the file
    /// untouched. Every byte the edit does not target is preserved verbatim:
    /// comments, key order, blank lines and quote style all survive, and no
    /// verb reformats the document as a side effect.
    ///
    /// Every VALUE (`replace` and `add`) is spliced verbatim as YAML, so a
    /// string containing YAML syntax (such as `: `, `#`, a leading `-`, or
    /// surrounding spaces) must carry YAML quotes inside the shell argument
    /// (for example `'"Sorted: biggest first"'` or `"'Sorted: biggest first'"`).
    EditProtocol {
        /// Protocol directory (where arcform.yaml lives).
        #[arg(long, default_value = ".")]
        dir: PathBuf,

        #[command(subcommand)]
        op: EditOp,
    },

    /// Local history for a protocol's spec, or for one file beside it: list,
    /// inspect and restore earlier states of `arcform.yaml`, or with
    /// `--file <FILE>` of that one file — no git repository or account
    /// required.
    ///
    /// The middle tier between editor undo and version control: saving
    /// records an entry and every machine edit checkpoints the state it is
    /// about to replace. The snapshots go into `$ARCFORM_HISTORY_DIR`
    /// (default `~/.arcform/history`) — outside the protocol directory,
    /// invisible to `git status`, keyed to the protocol's path — and each
    /// version gets one line, with no contents, in `protocol-versions.jsonl` in the
    /// protocol's folder, which goes with the folder and which `git add`
    /// stages. A folder renamed, moved or copied on this machine finds its
    /// snapshots again through that log. Each file keeps a history
    /// of its own: `--file charts/a.yaml` lists, shows and restores that
    /// file's entries and no other's, and a relative `--file` is read from
    /// `--dir`. At most 50 snapshots are kept per spec and per file, oldest
    /// pruned first, and saves within 10 seconds of the newest save merge
    /// into it. No snapshot is ever promoted to git.
    History {
        #[command(subcommand)]
        cmd: HistoryCmd,
    },

    /// Read the record of a run: what it did, how its checks fared, what it measured.
    Runs {
        #[command(subcommand)]
        cmd: RunsCmd,
    },

    /// Run one command line on the shell arc runs every `command:` on: brush, a
    /// bash-compatible shell built into arc at a pinned version. No profile or rc file is
    /// read. Exits with the line's own status. Use it to try a step's command as `arc run`
    /// will run it.
    Shell {
        /// The command line to run.
        #[arg(short = 'c', value_name = "LINE")]
        command: String,

        /// Internal: shell variables to mark read-only before executing `command`.
        #[arg(long = "readonly-var", value_name = "NAME", hide = true)]
        readonly_vars: Vec<String>,
    },

    /// Run the pipeline defined in arcform.yaml.
    Run {
        /// Protocol directory (where arcform.yaml lives).
        #[arg(long, default_value = ".")]
        dir: PathBuf,

        /// Force re-execution of all steps, ignoring staleness.
        #[arg(long)]
        force: bool,

        /// Set a runtime parameter (repeatable). Format: KEY=VALUE.
        /// Overrides dotenv and manifest defaults.
        #[arg(long = "param", value_name = "KEY=VALUE")]
        params: Vec<String>,

        /// Require the publish steps to publish live; fail if a write credential is missing
        #[arg(long)]
        publish: bool,

        /// Run on a target that arcform.yaml's `targets:` declares, such as `dev` or `prod`:
        /// its dotenv files, parameter values and database, and `--publish` when it
        /// requires publishing. Default: ARC_TARGET when set, else no target.
        #[arg(long, value_name = "NAME")]
        target: Option<String>,

        /// Exit 2, as a failed run does, when a check warned. Without it a run whose checks
        /// only warned exits 0; either way its record says it succeeded.
        #[arg(long)]
        fail_on_warn: bool,

        /// Report the local asset packs the steps that would run need, without running a
        /// step or downloading anything: installed, to download without asking (below
        /// the auto-download threshold), to confirm (at or above it), or pinned at a
        /// revision this arc does not know.
        #[arg(long)]
        preflight_assets: bool,

        /// With --preflight-assets, print the report as JSON.
        #[arg(long, requires = "preflight_assets")]
        json: bool,

        /// Download missing packs at or above the auto-download threshold (100 MB, or
        /// ARCFORM_AUTO_DOWNLOAD_MAX_BYTES) without asking.
        #[arg(long, conflicts_with_all = ["no_download_assets", "offline"])]
        download_assets: bool,

        /// Download no pack: a run that needs a missing pack fails, naming it.
        #[arg(long)]
        no_download_assets: bool,

        /// Touch no network for packs or declared DuckDB extensions (the same as
        /// ARCFORM_OFFLINE=1).
        #[arg(long)]
        offline: bool,

        /// Re-hash every byte of each pack the run loads before any step runs, rather
        /// than checking each file's presence and length.
        #[arg(long)]
        verify_assets: bool,

        /// Supply a declared input slot (repeatable). Format: NAME=PATH.
        #[arg(long = "input", value_name = "NAME=PATH")]
        inputs: Vec<String>,

        /// Internal: skip publishing steps and suppress ARC_PUBLISH.
        #[arg(long, hide = true)]
        no_publish: bool,

        /// Internal: skip end-of-run notify webhook delivery.
        #[arg(long, hide = true)]
        no_notify: bool,

        /// Internal: source directory override plumbed here for the `run_protocol` operator
        /// (passes the original child source directory so nested child runs resolve relative paths).
        #[arg(long, hide = true, value_name = "PATH")]
        source_dir: Option<PathBuf>,

        /// Internal: override the database path (used for isolated child runs).
        #[arg(long, hide = true, value_name = "PATH")]
        db: Option<PathBuf>,

        /// Read a JSON object of secret environment variables (UTF-8, max 1 MiB) from stdin
        /// before running. Mutually exclusive with --secrets-file.
        #[arg(long, conflicts_with = "secrets_file")]
        secrets_stdin: bool,

        /// Read secret environment variables from a JSON or dotenv file (must be mode 0600
        /// or stricter on Unix). Mutually exclusive with --secrets-stdin.
        #[arg(long, value_name = "PATH", conflicts_with = "secrets_stdin")]
        secrets_file: Option<PathBuf>,

        /// Internal: names of secrets forwarded by a parent `run_protocol` step via
        /// `--secrets-stdin` (carries only variable names, never values).
        #[arg(long = "forwarded-secret", hide = true, value_name = "NAME")]
        forwarded_secrets: Vec<String>,

        /// Record that this is the published Protocol at NAMESPACE/NAME@COMMIT, the commit in
        /// full: the run log keeps it as `run.protocol.reference`. arc fetches nothing and
        /// takes the caller's word for it; `arc registry run` records its own.
        #[arg(long, value_name = "REF", value_parser = crate::contract::published_protocol_ref)]
        protocol_ref: Option<String>,
    },

    /// Run the Protocol's tests in tests.yaml against their fixture files, in a temporary copy
    ///
    /// Each test runs in a copy of the Protocol beside it, with checked-in fixture files in
    /// place of its fetches and its publishing steps left out. Prints `ok <name>` for a
    /// passing test, and for a failing one its name, its risk and what happened against what
    /// was expected, then `<n> passed, <m> failed`. Exits 1 when any test fails.
    Test {
        /// Run only the test with this name; an unknown name lists the tests.
        name: Option<String>,

        /// Protocol directory (where arcform.yaml and tests.yaml live).
        #[arg(long, default_value = ".")]
        dir: PathBuf,

        /// Also write the results to this file as JUnit XML.
        #[arg(long, value_name = "FILE")]
        junit: Option<PathBuf>,
    },

    /// Pin the build of a community extension on the vetted list that the community
    /// registry serves, for this machine's DuckDB version and platform. arc installs that
    /// build over any file DuckDB holds for the extension, loads it, and writes the
    /// installed file's SHA-256 under the `extensions:` key of arcform.yaml, replacing the
    /// pin there was for this version and platform. Every other byte of the file is kept,
    /// and the file as it was is a checkpoint in `arc history`. A Protocol that runs on
    /// several platforms is upgraded on each.
    Upgrade {
        /// The extension, as the vetted list names it: `zipfs`.
        name: String,

        /// Protocol directory (where arcform.yaml lives).
        #[arg(long, default_value = ".")]
        dir: PathBuf,
    },

    /// Discover, fetch, and run curated registry pipelines.
    Registry {
        #[command(subcommand)]
        cmd: RegistryCmd,
    },

    /// Maintain a DuckLake lake.
    Lake {
        #[command(subcommand)]
        cmd: LakeCmd,
    },

    /// Read a published object from its URL, as a reader holding only that URL does:
    /// check its bytes and hash, name the Run that made it, print its descriptor.
    ///
    /// Each verb exits 0 when the object is what was declared, 1 when it is not (an
    /// object no longer served among them), and 2 when the check could not be made (an
    /// address unreachable or redirected, a download cut short, a descriptor or lake
    /// that cannot be read). No credential is sent. The object is requested first by
    /// arc itself, which follows no redirect and reports where one points; the
    /// catalogue and run logs are then read as `arc lake descriptor` reads them.
    Object {
        #[command(subcommand)]
        cmd: ObjectCmd,
    },

    /// List the SQL operations arc holds, describe what one takes, and record
    /// one as a step of a protocol.
    Operation {
        #[command(subcommand)]
        cmd: OperationCmd,
    },

    /// List the operators arc holds and print one's `with:` schema, and record an
    /// operator step (a fetch, an entity resolution, an embedding, an export) with
    /// its `with:` checked against that schema.
    Operator {
        #[command(subcommand)]
        cmd: OperatorCmd,
    },

    /// Describe a step of a protocol: for a step an operator makes, what the
    /// operator takes and what the step gives it.
    Step {
        #[command(subcommand)]
        cmd: StepCmd,
    },

    /// Read SQL as arc reads it, record a statement as a step, rewrite a SQL
    /// step's model in place, and query a protocol's database read-only: whether
    /// a statement is an operation arc holds, the step that records it, and what
    /// a SELECT returns.
    Sql {
        #[command(subcommand)]
        cmd: SqlCmd,
    },

    /// Serve a Model Context Protocol server over stdio, for AI-agent and editor
    /// integration. Federates the `finetype` CLI as tools (infer / profile / taxonomy
    /// / validate / generate) and adds `protocol_run` (run a Protocol, return its
    /// Protocol+Run contract), `operator_describe` (an operator's `with:` schema),
    /// `operator_check` (validate an operator's `with:` block without writing or running),
    /// `step_describe` (what an operator step is given beside its operator's
    /// description and data bounds),
    /// `operation_describe` (the SQL operations and explorer-facing operators arc holds, and what one takes),
    /// `operation_search` (the SQL operations and explorer-facing operators a word finds, with each hit's `kind` and how it matched),
    /// `operation_record` (record an operation as a step of a Protocol),
    /// `operation_update` (update an existing generated SQL operation step in place, refusing hand-edited models),
    /// `operation_read` (what a recorded step's operation and arguments were),
    /// `operator_record` (record an operator step, supporting `op@ver`, its
    /// `with:` checked against schema and typed config), `operator_update`
    /// (update an existing operator step's `with:` and optional `description:`
    /// in place, preserving surrounding manifest comments), `sql_recognise` (what arc reads a SQL statement as),
    /// `sql_record` (record a SQL statement as a step of a Protocol),
    /// `sql_rewrite` (rewrite an existing SQL, check or measure step's file in place),
    /// `protocol_create` (make a new Protocol, as `arc create-protocol` does),
    /// `protocol_read` (read a Protocol without running it),
    /// `protocol_spec` (read a Protocol's `arcform.yaml` and optionally its SQL models without running it),
    /// `protocol_edit` (one edit to a Protocol's spec, as `arc edit-protocol` does),
    /// `history_list`, `history_show` and `history_restore` (list, read and roll back the recorded states
    /// of a spec or of a file beside it), `protocol_write_file` (write a Protocol's
    /// schema, chart, dashboard, check query or README file), `chart_check` (find charts and
    /// dashboards that name a table, column or chart the Protocol does not make),
    /// `chart_render` (draw a chart or dashboard with Brightfield and return the pictures),
    /// `chart_move_panels` (move the files of an old `panels/` folder to
    /// `dashboards/`), `report_write` (validate and write a Protocol's bound
    /// Markdown report), `report_check` (validate a Protocol's bound Markdown
    /// report against its run, database and charts), `table_describe` (what a table
    /// in a Protocol's database holds, read-only), `table_profile` (a table's column
    /// types, or a JSON Schema, from FineType), `table_validate` (check a table
    /// against a schema file with FineType's DuckDB extension) and `sql_query` (run
    /// read-only SELECTs against a Protocol's database).
    #[cfg(feature = "mcp")]
    Mcp,

    /// Read a protocol without running it, load and check a tree of manifests,
    /// check or rewrite each README's step block, or write one of its files:
    /// table schemas, charts, dashboards, check queries and README.
    Protocol {
        #[command(subcommand)]
        cmd: ProtocolCmd,
    },

    /// Check the protocol's charts and dashboards against what the protocol
    /// makes.
    #[command(alias = "panel")]
    Chart {
        #[command(subcommand)]
        cmd: ChartCmd,
    },

    /// Write or check the protocol's bound Markdown report.
    Report {
        #[command(subcommand)]
        cmd: ReportCmd,
    },

    /// Look at a table in a protocol's database, read-only.
    Table {
        #[command(subcommand)]
        cmd: TableCmd,
    },

    /// The agent skills this arc carries: list them, or install them into an
    /// agent's skills folder at this arc's version.
    Skills {
        #[command(subcommand)]
        cmd: SkillsCmd,
    },

    /// Manage machine-level local downloaded assets: operator packs, cached remote
    /// datasets, and runtime artefacts.
    Assets {
        #[command(subcommand)]
        cmd: AssetsCmd,
    },

    /// Inspect declared secret environment variables for a Protocol.
    Secrets {
        #[command(subcommand)]
        cmd: SecretsCmd,
    },

    /// Validate, install, and pin-check DuckDB extensions outside step SQL.
    Extensions {
        #[command(subcommand)]
        cmd: ExtensionsCmd,
    },

    /// Inspect remote object storage through Apache OpenDAL.
    Storage {
        #[command(subcommand)]
        cmd: StorageCmd,
    },

    /// Look inside a database other than the protocol's own, read-only: list its
    /// tables, describe one, and write a sample of one to Parquet.
    ///
    /// Reaches PostgreSQL, MySQL, SQLite and DuckDB files. The database is named
    /// either by a connection the protocol declares (`--connection`) or by one
    /// handed over as JSON (`--connection-json`). It is always attached read-only,
    /// whatever the connection's `read_only:` says. Each request stops after ten
    /// seconds unless `sample` is given another limit.
    Database {
        #[command(subcommand)]
        cmd: DatabaseCmd,
    },
}

/// Which database an `arc database` verb opens, and how its answer is printed.
#[derive(clap::Args)]
pub struct DatabaseTarget {
    /// The connection to open, by its name under `connections:` in arcform.yaml.
    #[arg(
        long,
        value_name = "NAME",
        conflicts_with = "connection_json",
        required_unless_present = "connection_json"
    )]
    connection: Option<String>,

    /// The connection to open, as the JSON body of one `connections:` entry: its
    /// type and non-secret settings, with `credentials` naming the environment
    /// variable that holds each secret, never the secret itself.
    #[arg(long = "connection-json", value_name = "JSON")]
    connection_json: Option<String>,

    /// With --connection, the protocol directory (where arcform.yaml lives), whose
    /// `dotenv:` files credentials are also read from. With --connection-json, the
    /// folder a relative database file path is read against. Default: this folder.
    #[arg(long, value_name = "DIR")]
    dir: Option<PathBuf>,

    /// Read a JSON object of secret environment variables (UTF-8, max 1 MiB) from stdin.
    #[arg(long)]
    secrets_stdin: bool,

    /// Print the answer as JSON on stdout, and an error as
    /// `{"error": "<code>", "message": "..."}` with exit 1.
    #[arg(long)]
    json: bool,
}

/// The `arc database` verbs.
#[derive(Subcommand)]
pub enum DatabaseCmd {
    /// List the database's tables and views, each with its column names and, where
    /// the database keeps them, its row count and size. A PostgreSQL or MySQL count
    /// is the server's estimate; a file's tables are counted.
    Tables {
        #[command(flatten)]
        target: DatabaseTarget,
    },

    /// Describe one table: its columns and types, its primary and unique keys, the
    /// foreign keys that leave it and arrive at it, its triggers, and any column
    /// statistics the database already keeps. Reads no row of the table.
    Describe {
        /// The table, as `name` or `schema.name`; quote a part that holds a space
        /// or a dot: `sales."Order Items"`.
        table: String,

        #[command(flatten)]
        target: DatabaseTarget,
    },

    /// Write a sample of one table to a Parquet file, and beside it the rows of
    /// each parent table that the sample's foreign keys name.
    Sample {
        /// The table, as `name` or `schema.name`.
        table: String,

        /// The folder the Parquet files are written to; made if it is not there.
        #[arg(long, value_name = "DIR")]
        into: PathBuf,

        /// Another table to fetch matching rows from where no foreign key is
        /// declared: tried where a column of the sampled table is named as this
        /// table's key is, or as `<table>_<key>` (repeatable).
        #[arg(long = "with", value_name = "TABLE")]
        also: Vec<String>,

        /// The most rows to sample.
        #[arg(long, value_name = "N", default_value_t = crate::spec::Limits::default().rows)]
        rows: u64,

        /// Stop after this many seconds, keeping the files finished by then.
        #[arg(long, value_name = "N", default_value_t = crate::spec::Limits::default().seconds)]
        seconds: u64,

        /// The most bytes a database that bills by bytes read may bill for.
        #[arg(long, value_name = "N", default_value_t = crate::spec::Limits::default().bytes)]
        bytes: u64,

        #[command(flatten)]
        target: DatabaseTarget,
    },
}

/// The `arc storage` verbs.
#[derive(Subcommand)]
pub enum StorageCmd {
    /// List one directory level of a remote object-store URI (`s3://`, `r2://`,
    /// `gcs://` / `gs://`, `azblob://` / `az://` / `azure://`).
    Ls {
        /// Object-store URI (for example `s3://my-bucket/exports/`).
        uri: String,

        /// Optional Protocol directory whose `arcform.yaml` `dotenv:` files participate
        /// in secret resolution (Process env > `--secrets-stdin` > `dotenv:`).
        #[arg(long, value_name = "DIR")]
        dir: Option<PathBuf>,

        /// JSON object matching `OpendalCredential` (service type, non-secret metadata,
        /// and logical environment-variable names — never literal secret values).
        #[arg(long = "credential-json", value_name = "JSON")]
        credential_json: Option<String>,

        /// Read a JSON object of secret environment variables (UTF-8, max 1 MiB) from stdin.
        #[arg(long)]
        secrets_stdin: bool,

        /// Maximum entries to return (default 200, max 1000).
        #[arg(long, default_value_t = crate::storage::DEFAULT_LIST_LIMIT, value_name = "N")]
        limit: usize,

        /// Opaque pagination cursor returned as `next_cursor` by an earlier truncated listing.
        #[arg(long, value_name = "TOKEN")]
        cursor: Option<String>,

        /// Emit structured JSON on stdout for both listings (exit 0) and errors (exit 1).
        #[arg(long)]
        json: bool,
    },
}

/// The `arc extensions` verbs.
#[derive(Subcommand)]
pub enum ExtensionsCmd {
    /// Ensure DuckDB extensions declared by a Protocol or named with `--ext` are vetted,
    /// installed, and match any top-level `extensions:` SHA-256 pins in `arcform.yaml`.
    ///
    /// Never modifies `arcform.yaml` and never opens or creates a Protocol database.
    /// Exits 0 when every requested extension is ready, 2 when an extension is unvetted
    /// or fails a pin check, and 1 on offline, install, engine, or input failures.
    Ensure {
        /// Optional Protocol directory (where `arcform.yaml` lives). When omitted and no
        /// `--ext` is given, defaults to the current directory.
        #[arg(long, value_name = "DIR")]
        dir: Option<PathBuf>,

        /// Extension name to ensure (repeatable). When omitted, ensures every extension
        /// declared under step or hook `extensions:` in `arcform.yaml`.
        #[arg(long = "ext", value_name = "NAME")]
        ext: Vec<String>,

        /// Verify local readiness without touching the network (same as ARCFORM_OFFLINE=1).
        #[arg(long)]
        offline: bool,

        /// Stream lifecycle events as newline-delimited JSON (NDJSON) on stdout.
        #[arg(long)]
        json: bool,
    },
}

/// The `arc secrets` verbs.
#[derive(Subcommand)]
pub enum SecretsCmd {
    /// Check whether secret environment variables declared in arcform.yaml are set in
    /// the environment or declared dotenv files. Never prints secret values. Exits 0
    /// when every required secret is present, 1 when any required secret is missing.
    Check {
        /// Protocol directory (where arcform.yaml lives).
        #[arg(long, default_value = ".")]
        dir: PathBuf,

        /// Evaluate for a named target declared in arcform.yaml's `targets:`.
        /// Default: ARC_TARGET when set, else no target.
        #[arg(long, value_name = "NAME")]
        target: Option<String>,

        /// Set a runtime parameter (repeatable). Format: KEY=VALUE.
        /// Used with --runnable when evaluating step staleness.
        #[arg(long = "param", value_name = "KEY=VALUE")]
        params: Vec<String>,

        /// Require publish steps to publish live (as `arc run --publish`), marking
        /// publish credentials as required.
        #[arg(long)]
        publish: bool,

        /// Check only secrets needed by steps that would run (skipping fresh steps,
        /// matching `arc run --preflight-assets`).
        #[arg(long)]
        runnable: bool,

        /// Treat all steps as runnable (as `arc run --force`), overriding --runnable staleness.
        #[arg(long)]
        force: bool,

        /// Print the report as JSON.
        #[arg(long)]
        json: bool,
    },
}

/// Disposable storage categories accepted by `arc assets clear --category`.
#[derive(Clone, Copy, Debug, ValueEnum)]
pub enum ClearCategoryArg {
    /// Shared HTTP fetch cache ($ARCFORM_FETCH_CACHE / ~/.arcform/fetch-cache).
    #[value(name = "cached-datasets")]
    CachedDatasets,
    /// Protocol working databases ($ARCFORM_DB_DIR / ~/.arcform/db).
    #[value(name = "working-dbs")]
    WorkingDbs,
}

/// The `arc object` verbs.
#[derive(Subcommand)]
pub enum ObjectCmd {
    /// Download the object at URL and hold its length and SHA-256 to a descriptor.
    ///
    /// With `--descriptor`, the resource of that `datapackage.json` (a file or a URL)
    /// whose `path` is URL declares them as `bytes` and `hash` (`sha256:<hex>`). With
    /// `--catalog`, the lake's own record does: the run log of the publish that served
    /// the copy, as `arc lake descriptor` reads it. That command reads only the
    /// served copy's length; this one hashes every byte, so a copy rewritten to other
    /// bytes of the same length is caught.
    Verify {
        /// The published object's address.
        url: String,

        /// The Data Package descriptor to hold the object to: a file or an http(s) URL.
        #[arg(
            long,
            value_name = "FILE_OR_URL",
            conflicts_with = "catalog",
            required_unless_present = "catalog"
        )]
        descriptor: Option<String>,

        /// The lake whose publish of the object to hold it to: a catalogue file or an
        /// http(s) URL.
        #[arg(
            long,
            value_name = "FILE_OR_URL",
            required_unless_present = "descriptor"
        )]
        catalog: Option<String>,
    },
    /// Download the object at URL and name the Run that made it, from the lake.
    ///
    /// Finds the table whose stored descriptor's resource `path` is URL, the snapshot
    /// whose run uploaded its readable copy, and that run's published run log, then
    /// prints the run with its Protocol, the manifest's SHA-256, the engine, the
    /// target, its times and its outcome. Refused when no table's copy is at URL, when
    /// the bytes served are not the bytes that run uploaded, or when its run log is
    /// not served.
    Trace {
        /// The published object's address.
        url: String,

        /// The lake's catalogue: a file or an http(s) URL.
        #[arg(long, value_name = "FILE_OR_URL")]
        catalog: String,
    },
    /// Print the Data Package descriptor stamped in a Parquet's footer under
    /// `datapackage.json`, reading only the footer.
    ///
    /// Refused when the footer has no such entry, has more than one, or holds one
    /// that is not a JSON object.
    Descriptor {
        /// The published object's address, or a Parquet file.
        url: String,
    },
}

/// The `arc assets` verbs.
#[derive(Subcommand)]
pub enum AssetsCmd {
    /// List operator packs, cached datasets, runtime artefacts, and free disk space.
    List {
        /// Optional Protocol directory to check pack pin status against (read-only).
        #[arg(long, value_name = "DIR")]
        protocol: Option<PathBuf>,

        /// Print the storage summary as JSON.
        #[arg(long)]
        json: bool,
    },

    /// Download, SHA-256 verify, and install a local asset pack.
    Pull {
        /// Pack slug, optionally with an explicit revision (`<pack-id>` or `<pack-id>@<rev>`).
        #[arg(value_name = "PACK[@REV]")]
        pack: String,

        /// Re-download and replace an existing installed revision even if present.
        #[arg(long)]
        force: bool,

        /// Stream progress events as newline-delimited JSON (NDJSON).
        #[arg(long)]
        json: bool,
    },

    /// Update one installed pack, or all installed packs with a newer catalogue revision.
    Update {
        /// Pack slug to update (omit when using --all).
        #[arg(
            value_name = "PACK_ID",
            conflicts_with = "all",
            required_unless_present = "all"
        )]
        pack_id: Option<String>,

        /// Update every installed pack that has a newer revision in this arc catalogue.
        #[arg(long)]
        all: bool,

        /// Stream progress events as newline-delimited JSON (NDJSON).
        #[arg(long)]
        json: bool,
    },

    /// Remove one installed revision (`<pack-id>@<rev>`) or all revisions (`<pack-id>`).
    Remove {
        /// Pack slug, optionally with a revision or SHA-256 (`<pack-id>` or `<pack-id>@<rev>`).
        #[arg(value_name = "PACK[@REV]")]
        pack: String,

        /// Print the removal summary as JSON.
        #[arg(long)]
        json: bool,
    },

    /// Inspect one pack's installed revisions, paths, digests, licence, and upstream URLs.
    Inspect {
        /// Pack slug to inspect.
        #[arg(value_name = "PACK_ID")]
        pack_id: String,

        /// Print the inspection report as JSON.
        #[arg(long)]
        json: bool,
    },

    /// Clear a disposable cache category without touching installed operator packs.
    Clear {
        /// Storage category to clear (`cached-datasets` or `working-dbs`).
        #[arg(long, value_enum)]
        category: ClearCategoryArg,

        /// Print the reclaimed-bytes summary as JSON.
        #[arg(long)]
        json: bool,
    },

    /// Re-hash installed pack payloads against their verified `pack.json` manifests.
    Verify {
        /// Optional pack slug to verify (verifies all installed packs when omitted).
        #[arg(value_name = "PACK_ID")]
        pack_id: Option<String>,

        /// Print per-revision verification results as JSON.
        #[arg(long)]
        json: bool,
    },
}

/// The `arc skills` verbs.
#[derive(Subcommand)]
pub enum SkillsCmd {
    /// Install the skills into each agent found under the home directory (Claude
    /// Code, and the shared `~/.agents/skills` for Codex, Cursor and Gemini CLI), or into
    /// the agents and folders named. Prints each folder written. A folder of the
    /// same name that arc did not write (it has no `.arc-skill` marker) is refused,
    /// and nothing is written into that agent's skills folder (other agents still
    /// install, and the command exits 1); one arc wrote is replaced whole.
    Install {
        /// Install for this agent, whether or not it is found (repeatable).
        #[arg(long = "agent", value_name = "NAME",
              value_parser = clap::builder::PossibleValuesParser::new(crate::skills::AGENT_NAMES))]
        agents: Vec<String>,

        /// Install into this skills folder instead.
        #[arg(long, value_name = "DIR")]
        target: Option<PathBuf>,
    },
    /// List the skills this arc carries and the arc version each was written for.
    List,
}

/// The `arc protocol` verbs.
#[derive(Subcommand)]
pub enum ProtocolCmd {
    /// Read a protocol without running it: each step's kind, resolved operator,
    /// SQL statements, reads, creates and changes, its declared dependencies, and
    /// the assets in the graph. Runs no step, opens no database and writes
    /// nothing.
    Read {
        /// Protocol directory (where arcform.yaml lives).
        #[arg(long, default_value = ".")]
        dir: PathBuf,

        /// Print the reading as JSON instead of a summary.
        #[arg(long)]
        json: bool,
    },
    /// Read a protocol's `arcform.yaml` (and optionally its referenced SQL models)
    /// without running it or opening a database.
    Spec {
        /// Protocol directory (where arcform.yaml lives).
        #[arg(long, default_value = ".")]
        dir: PathBuf,

        /// Include the SQL text of every model, check, measure and hook file referenced
        /// by `arcform.yaml`.
        #[arg(long)]
        models: bool,

        /// Print JSON (`path`, `yaml`, parsed `spec`, and optional `models`) instead of
        /// raw YAML.
        #[arg(long)]
        json: bool,
    },
    /// Load and validate one protocol's arcform.yaml or every manifest under one
    /// or more directories, reporting each refusal with arc's own error message.
    ///
    /// Runs no step, opens no database, reads no SQL file and writes nothing.
    /// Each directory given must exist and hold at least one `arcform.yaml`; a
    /// directory holding `arcform.yaml` itself is checked as one protocol without
    /// descending into its subdirectories. Exits 0 when every manifest loads and
    /// every floor is met, 1 when at least one manifest is refused, or 2 when the
    /// walk itself is refused.
    Check {
        /// Protocol directories or trees to load (defaults to the current directory).
        #[arg(value_name = "DIR")]
        dirs: Vec<PathBuf>,

        /// Refuse the walk when fewer than N manifests are found in total.
        #[arg(long, value_name = "N")]
        min: Option<usize>,

        /// Require at least N manifests under a specific directory (repeatable,
        /// format `DIR=N`, for example `--floor datasets=15 --floor examples=11`).
        /// Every `--floor` directory is walked even when not listed positionally.
        #[arg(long = "floor", value_name = "DIR=N")]
        floors: Vec<String>,
    },
    /// Check or write the generated step-list block in a protocol's README.md, or
    /// in every protocol under one or more directories.
    ///
    /// Reads each `arcform.yaml` through arc's loader, renders the step-list block
    /// (the shell-step summary sentence and the table of steps in declared order,
    /// with a SHA-256 fingerprint for any `command:` step), and compares it byte
    /// for byte with the block between `<!-- protocol-steps:... -->` and
    /// `<!-- /protocol-steps -->` in the `README.md` beside it. With `--write`,
    /// regenerates each block in place (appending `## The step list` when no
    /// markers exist yet); ambiguous marker layouts are refused in both modes.
    ///
    /// Exits 0 when every README matches (or was rewritten), 1 when a README
    /// disagrees with its manifest, or 2 when the walk or an input is refused.
    Readme {
        /// Protocol directories or trees to check (defaults to the current directory).
        #[arg(value_name = "DIR")]
        dirs: Vec<PathBuf>,

        /// Regenerate each README's step block in place instead of checking it.
        #[arg(long)]
        write: bool,

        /// Refuse the walk when fewer than N manifests are found in total.
        #[arg(long, value_name = "N")]
        min: Option<usize>,
    },
    /// Write a file of the protocol from standard input: `schemas/<name>.json`
    /// (JSON), `charts/<name>.yaml` (a chart: YAML with one `plot` at its top
    /// level), `dashboards/<name>.yaml` (a dashboard: YAML holding a `plot` or
    /// naming charts with `chart: <name>` in a `hconcat` or `vconcat` list),
    /// `checks/<name>.sql` (a check: one SQL query returning failing rows, in
    /// DuckDB SQL or a non-DuckDB dialect declared in `arcform.yaml`) or `README.md`. `panels/` is kept for the Panel and refused.
    /// The file is written whole, replacing one already there, and recorded in
    /// its own history. A path outside the protocol's folder, any other place,
    /// and content that does not read as its kind are refused with nothing
    /// written.
    WriteFile {
        /// The file's path, relative to the protocol directory.
        path: PathBuf,

        /// Protocol directory (where arcform.yaml lives).
        #[arg(long, default_value = ".")]
        dir: PathBuf,
    },
}

/// The `arc report` verbs.
#[derive(Subcommand)]
pub enum ReportCmd {
    /// Write the protocol's bound Markdown report (`report.md`, or the path in
    /// `arcform.yaml`'s `report:` field) from `--file`, `--prose`, or standard
    /// input. Validates syntax, value bindings, table directives, chart embeds,
    /// and guards against the latest green run and database before writing;
    /// refuses errors with nothing written and keeps replaced versions in local
    /// history. Failing `severity: warn` guards write the report and surface a
    /// warning.
    Write {
        /// Protocol directory (where arcform.yaml lives).
        #[arg(long, default_value = ".")]
        dir: PathBuf,

        /// Read the Markdown report from this file instead of standard input.
        #[arg(long, value_name = "PATH", conflicts_with = "prose")]
        file: Option<PathBuf>,

        /// Inline Markdown report text instead of reading standard input.
        #[arg(
            long,
            value_name = "TEXT",
            conflicts_with = "file",
            allow_hyphen_values = true
        )]
        prose: Option<String>,

        /// Validate against this target's database and newest run, as `arc run --target`
        /// names one. Default: ARC_TARGET when set, else the newest run.
        #[arg(long, value_name = "NAME")]
        target: Option<String>,
    },
    /// Validate the protocol's bound Markdown report (`report.md`, or the path in
    /// `arcform.yaml`'s `report:` field) against its run, database, and charts.
    /// Exits 0 when valid with no failed guards, or non-zero otherwise.
    Check {
        /// Protocol directory (where arcform.yaml lives).
        #[arg(long, default_value = ".")]
        dir: PathBuf,

        /// Validate against this target's database and newest run, as `arc run --target`
        /// names one. Default: ARC_TARGET when set, else the newest run.
        #[arg(long, value_name = "NAME")]
        target: Option<String>,
    },
}

/// The theme `arc chart render` draws in.
#[derive(Clone, Copy, ValueEnum)]
pub enum ThemeArg {
    Light,
    Dark,
}

/// The `arc chart` verbs.
#[derive(Subcommand)]
pub enum ChartCmd {
    /// Report each chart under charts/ and each dashboard under dashboards/
    /// whose marks read a table or a column the protocol does not make, and
    /// each dashboard that names a chart with no file under charts/, one line
    /// per finding, and exit 1 when there is any. A table is one in the
    /// protocol's database, or the file's own `data:`; before the first run it
    /// is one a step produces, and columns are not checked. Not checked:
    /// object-valued channels, a bare-string `data:`, and three-part
    /// `catalog.schema.table` names. Files under panels/, from a protocol
    /// written before charts/ and dashboards/, are checked as dashboards, and a
    /// note on standard error offers `arc chart move-panels`.
    Check {
        /// Directory the protocol lives in.
        #[arg(long, default_value = ".")]
        dir: PathBuf,

        /// Read the database a run on this target uses, as `arc run --target` names one
        /// from arcform.yaml's `targets:`. Default: ARC_TARGET when set, else the
        /// database a run on no target uses.
        #[arg(long, value_name = "NAME")]
        target: Option<String>,
    },
    /// Draw a chart or dashboard with Brightfield, once in light and once in
    /// dark, and print the path of each PNG, so it can be looked at. The
    /// pictures go under build/.arcform/renders/, replacing the last ones, and
    /// what Brightfield warns of goes to standard error. The protocol must have
    /// run; the picture reads the database a run on no target uses. Needs a
    /// Brightfield release after v0.1.10 on PATH, or at BRIGHTFIELD_BIN.
    Render {
        /// The file to draw, relative to the protocol: charts/<name>.yaml or
        /// dashboards/<name>.yaml.
        file: PathBuf,

        /// Directory the protocol lives in.
        #[arg(long, default_value = ".")]
        dir: PathBuf,

        /// Draw in this theme only. Default: both.
        #[arg(long, value_enum)]
        theme: Option<ThemeArg>,
    },
    /// Move each file under panels/, from a protocol written before charts/ and
    /// dashboards/, to dashboards/ under the same name, recording each in its
    /// history. Refused with nothing moved when a name is taken in dashboards/.
    MovePanels {
        /// Directory the protocol lives in.
        #[arg(long, default_value = ".")]
        dir: PathBuf,
    },
}

/// The `arc table` verbs.
#[derive(Subcommand)]
pub enum TableCmd {
    /// Describe a table or view in the protocol's database: its row count, each
    /// column's name, type and null count, and up to five rows (each an array of values in column order), as JSON. Opens
    /// the database read-only; a database that does not exist yet is refused.
    Describe {
        /// The table or view to describe.
        table: String,

        /// Directory the protocol lives in.
        #[arg(long, default_value = ".")]
        dir: PathBuf,

        /// Read the database a run on this target uses, as `arc run --target` names one
        /// from arcform.yaml's `targets:`. Default: ARC_TARGET when set, else the
        /// database a run on no target uses.
        #[arg(long, value_name = "NAME")]
        target: Option<String>,
    },

    /// Profile a table or view in the protocol's database with FineType: the type of
    /// each column, as JSON, or a JSON Schema its rows pass. Copies up to
    /// --sample-size rows (100 by default) to a temporary CSV outside the protocol and
    /// runs `finetype profile` over it. For json, `table` and `rows_profiled` are added to
    /// what FineType gives; json-schema prints FineType's schema with an `$id` naming
    /// the table. A table with no rows is said so for json, and refused for json-schema.
    Profile {
        /// The table or view to profile.
        table: String,

        /// What to print: each column's type, or a JSON Schema.
        #[arg(long, value_enum, default_value = "json")]
        format: ProfileFormatArg,

        /// The most rows to copy and profile.
        #[arg(long, value_parser = parse_sample_size)]
        sample_size: Option<usize>,

        /// Directory the protocol lives in.
        #[arg(long, default_value = ".")]
        dir: PathBuf,

        /// Read the database a run on this target uses, as `arc run --target` names one
        /// from arcform.yaml's `targets:`. Default: ARC_TARGET when set, else the
        /// database a run on no target uses.
        #[arg(long, value_name = "NAME")]
        target: Option<String>,
    },

    /// Validate a table or view in the protocol's database against a JSON Schema
    /// file inside the protocol, in DuckDB with FineType's extension (loaded from
    /// FINETYPE_DUCKDB_EXT when set, else DuckDB's community finetype extension).
    /// Prints `valid` and each column's rejects as JSON, and exits 1 when any row
    /// is rejected.
    Validate {
        /// The table or view to validate.
        table: String,

        /// The JSON Schema file, relative to the protocol directory.
        #[arg(long)]
        schema: PathBuf,

        /// Directory the protocol lives in.
        #[arg(long, default_value = ".")]
        dir: PathBuf,

        /// Read the database a run on this target uses, as `arc run --target` names one
        /// from arcform.yaml's `targets:`. Default: ARC_TARGET when set, else the
        /// database a run on no target uses.
        #[arg(long, value_name = "NAME")]
        target: Option<String>,
    },
}

/// A sample size of at least one row.
fn parse_sample_size(text: &str) -> std::result::Result<usize, String> {
    match text.parse::<usize>() {
        Ok(0) => Err("a sample of no rows profiles nothing; give at least 1".to_string()),
        Ok(n) => Ok(n),
        Err(e) => Err(e.to_string()),
    }
}

/// The formats `arc table profile` prints.
#[derive(Clone, Copy, ValueEnum)]
pub enum ProfileFormatArg {
    /// Each column's type, confidence and transform.
    Json,
    /// A table-level JSON Schema.
    #[value(name = "json-schema")]
    JsonSchema,
}

impl From<ProfileFormatArg> for crate::inspect::ProfileFormat {
    fn from(format: ProfileFormatArg) -> Self {
        match format {
            ProfileFormatArg::Json => Self::Json,
            ProfileFormatArg::JsonSchema => Self::JsonSchema,
        }
    }
}

/// The verbs that take SQL as it is typed.
#[derive(Subcommand)]
pub enum SqlCmd {
    /// Print what arc reads a SQL statement as, as JSON: the operation arc holds
    /// that it is, with `operation`, `on` and `arguments` as `arc operation record`
    /// takes them, or `operation` `null` when it is none. `SELECT *` from one table
    /// with a `WHERE` and no other clause is `filter-rows` on that table, its
    /// condition as typed. The statement is read by the DuckDB library arc is
    /// linked with, so no `duckdb` executable is needed. Reads no protocol, does
    /// not run the statement, and writes no file.
    Recognise {
        /// One SQL statement, as typed.
        #[arg(allow_hyphen_values = true)]
        sql: String,
    },
    /// Record a SQL statement as a new step at the end of a protocol: a model
    /// under `models/` and a step in arcform.yaml naming it. A statement `arc sql
    /// recognise` reads as an operation is recorded as the step `arc operation
    /// record` writes for it, a generated model. Any other statement DuckDB parses
    /// is recorded as a SQL step whose model has no `-- generated:` line, so arc
    /// does not rewrite it: where `CREATE OR REPLACE TABLE "<name>" AS` in front
    /// of the statement is text DuckDB parses, as it is for a `SELECT`, that line
    /// is the first line of the model and the statement as typed follows it, so
    /// the step makes a table of its name when it runs; any other statement is
    /// written as typed. Runs nothing; `arc run` runs the step.
    Record {
        /// One SQL statement, as typed.
        #[arg(allow_hyphen_values = true)]
        sql: String,

        /// The new step's name, which is also the name of the table it makes
        /// when the statement is a `SELECT` or a filter.
        #[arg(long)]
        name: String,

        /// One line saying what the step does and why, for whoever reads the
        /// protocol next. Written on the step as `description:`; without it the
        /// step carries none.
        #[arg(long, value_name = "TEXT", allow_hyphen_values = true)]
        description: Option<String>,

        /// The step's analytical stage: `acquire`, `shape`, `join`, `model` or
        /// `publish`, or another one-line name. Written on the step as `stage:`;
        /// without it the step carries none.
        #[arg(long, value_name = "STAGE", allow_hyphen_values = true)]
        stage: Option<String>,

        /// A name bundling the step with related steps inside its stage, such as
        /// `ingest/countries`. Written on the step as `group:`; without it the step
        /// carries none.
        #[arg(long, value_name = "GROUP", allow_hyphen_values = true)]
        group: Option<String>,

        /// A short label on the step, such as `plumbing` (repeatable). Written on
        /// the step under `tags:`, each once; without it the step carries none.
        #[arg(long = "tag", value_name = "TAG", allow_hyphen_values = true)]
        tags: Vec<String>,

        /// Protocol directory (where arcform.yaml lives).
        #[arg(long, default_value = ".")]
        dir: PathBuf,
    },
    /// Rewrite the model of an existing SQL step in place from new SQL: the step
    /// keeps its name, its place in arcform.yaml and its file. A statement `arc
    /// sql recognise` reads as an operation (including one preceded by leading
    /// `LOAD` lines matching the operation's own extensions) is written as that
    /// operation's generated model, header and operation record included, and
    /// syncs the operation's own `extensions:` on the step in arcform.yaml while
    /// keeping any user-declared extensions. Any other statement, an edit past
    /// what the step's operation covers among them, makes the file your own SQL
    /// with no `-- generated:` line: a `SELECT` behind `CREATE OR REPLACE TABLE
    /// "<step>" AS`, anything else as typed, leaving `step.extensions` intact.
    /// Any other script of several statements (including one with unrelated
    /// leading `LOAD` lines) is written as typed. The SQL may be the model's
    /// current text, edited: arc's header, its operation-emitted `LOAD` lines
    /// and its `CREATE OR REPLACE TABLE` line are read off first. DuckDB parses
    /// the SQL before anything is written; the file is replaced atomically and
    /// the text it held is kept in its history. A `check:` or `measure:` step's
    /// file is rewritten in place too, as typed, once it parses as one query.
    /// Runs nothing; `arc run` runs the step.
    Rewrite {
        /// The new SQL: one statement or a script of several, as typed.
        #[arg(allow_hyphen_values = true)]
        sql: String,

        /// The name of the SQL, check or measure step whose file is rewritten.
        #[arg(long)]
        step: String,

        /// Protocol directory (where arcform.yaml lives).
        #[arg(long, default_value = ".")]
        dir: PathBuf,
    },
    /// Run read-only SELECT statements against the protocol's database and print
    /// what they return, as JSON: for each statement its columns and types, and up
    /// to `--limit` rows, each an array of values in column order, with `capped`,
    /// `rows_held_back` and `rows_held_back_exact` saying when more rows were
    /// there. Each statement runs once in a bounded pass, counting up to 100000
    /// rows past `--limit` (`rows_held_back_exact` is false when the count hits
    /// that bound, making `rows_held_back` a lower bound, or when counting fails
    /// after the returned rows were fetched, leaving `rows_held_back` null with
    /// `rows_held_back_error` explaining why while keeping the rows). Before
    /// anything runs, DuckDB reads the whole text, and a text holding anything but
    /// SELECTs is refused whole. A statement that fails while fetching its rows
    /// gives its error in its place and the others are kept; the command then
    /// exits 1. A SELECT may read the files and URLs it names; the database is
    /// opened read-only, so nothing here changes it.
    Query {
        /// One or more SELECT statements, as typed.
        #[arg(allow_hyphen_values = true)]
        sql: String,

        /// Protocol directory (where arcform.yaml lives).
        #[arg(long, default_value = ".")]
        dir: PathBuf,

        /// The most rows printed for each statement, at most 100000.
        #[arg(long, default_value_t = 100)]
        limit: usize,

        /// Read the database a run on this target uses, as `arc run --target` names one
        /// from arcform.yaml's `targets:`. Default: ARC_TARGET when set, else the
        /// database a run on no target uses.
        #[arg(long, value_name = "NAME")]
        target: Option<String>,
    },
}

/// The operation-catalogue verbs. Long names come from `arc operation list`.
#[derive(Subcommand)]
pub enum OperationCmd {
    /// Print the long name of each SQL operation and explorer-facing operator arc
    /// holds, with one line saying what it does.
    List {
        /// Print a JSON array of `long_name`, `kind`, `summary`, `stage`, `title`,
        /// `sentence` and `aliases` instead of text.
        #[arg(long)]
        json: bool,
    },
    /// Print what an operation or an operator takes, as JSON: its name, what it
    /// does, what its step reads and writes, and a JSON Schema of its parameters.
    Describe {
        /// The operation's long name, as listed by `arc operation list`, or an
        /// operator's name, as a step's `op:` names it.
        long_name: String,
    },
    /// Print the SQL operations and explorer-facing operators a text finds, best
    /// first, each with how it matched: its title, its long name, another tool's
    /// word for it, or its sentence. Each JSON hit carries `kind` (`operation`
    /// for `arc operation record`, `operator` for `arc operator record`).
    Search {
        /// The text to search for, such as `keep only`, `fill_null` or `write_parquet`.
        text: String,

        /// Print a JSON array of `long_name`, `kind`, `title`, `tier`, `matched`
        /// and, for an alias, `word` and `source`, instead of text.
        #[arg(long)]
        json: bool,
    },
    /// Record a SQL operation as a new step at the end of a protocol: a generated
    /// model under `models/` and a step in arcform.yaml naming it. Accepts entries
    /// with `kind: "operation"` from `arc operation list --json` (record operators
    /// with `arc operator record`). Runs nothing; `arc run` runs the step.
    Record {
        /// The SQL operation's long name (entries with `kind: "operation"` in
        /// `arc operation list --json`; record operators with `arc operator record`).
        long_name: String,

        /// The table the operation is applied to, one a step of the protocol makes:
        /// shorthand for `--read table=TABLE`.
        #[arg(long)]
        on: Option<String>,

        /// A table the operation reads, by the role it plays (repeatable), as `arc
        /// operation describe` lists them. Repeated for a list role, each table is
        /// added in order. Format: ROLE=TABLE.
        #[arg(long = "read", value_name = "ROLE=TABLE")]
        reads: Vec<String>,

        /// The new step's name, which is also the name of the table it makes.
        #[arg(long)]
        name: String,

        /// An argument of the operation (repeatable), as `arc operation describe`
        /// lists them. Format: KEY=VALUE. A list argument takes its items
        /// comma-separated (`using=a,b`), or as a JSON list of strings
        /// (`using='["north, south","region"]'`) for an item holding a comma.
        #[arg(long = "arg", value_name = "KEY=VALUE")]
        args: Vec<String>,

        /// One line saying what the step does and why, for whoever reads the
        /// protocol next. Written on the step as `description:`; without it the
        /// step carries none.
        #[arg(long, value_name = "TEXT", allow_hyphen_values = true)]
        description: Option<String>,

        /// The step's analytical stage: `acquire`, `shape`, `join`, `model` or
        /// `publish`, or another one-line name. Written on the step as `stage:`;
        /// without it the step carries none.
        #[arg(long, value_name = "STAGE", allow_hyphen_values = true)]
        stage: Option<String>,

        /// A name bundling the step with related steps inside its stage, such as
        /// `ingest/countries`. Written on the step as `group:`; without it the step
        /// carries none.
        #[arg(long, value_name = "GROUP", allow_hyphen_values = true)]
        group: Option<String>,

        /// A short label on the step, such as `plumbing` (repeatable). Written on
        /// the step under `tags:`, each once; without it the step carries none.
        #[arg(long = "tag", value_name = "TAG", allow_hyphen_values = true)]
        tags: Vec<String>,

        /// A top-level secret declared under `secrets:` in arcform.yaml that the
        /// step needs at run time (repeatable). Written on the step under
        /// `secrets:`; refused if not declared under top-level `secrets:`.
        #[arg(long = "secret", value_name = "NAME")]
        secrets: Vec<String>,

        /// Protocol directory (where arcform.yaml lives).
        #[arg(long, default_value = ".")]
        dir: PathBuf,

        /// Print the recorded step (`step`, `model`, `notes`, and `extensions` /
        /// `secrets` when non-empty) as JSON instead of text.
        #[arg(long)]
        json: bool,
    },
    /// Update an existing generated SQL operation step in place: rewrites its
    /// model file and updates `extensions:`, `secrets:`, and `description:` in
    /// arcform.yaml without moving the step or disturbing surrounding comments.
    /// Refuses hand-edited models (`as_recorded == false`). Runs nothing;
    /// `arc run` runs the step.
    Update {
        /// The existing SQL operation step's name.
        #[arg(long)]
        step: String,

        /// The SQL operation's long name. Pass `--operation` to replace the
        /// full operation specification (`--on`/`--read` and `--arg`); omit it
        /// to keep the recorded operation and update only the supplied fields.
        #[arg(long)]
        operation: Option<String>,

        /// The table the operation is applied to, one a step ahead of `--step`
        /// makes: shorthand for `--read table=TABLE`. Required when
        /// `--operation` is given and reads a `table` role; when `--operation`
        /// is omitted, omitting both `--on` and `--read` keeps the recorded
        /// reads.
        #[arg(long)]
        on: Option<String>,

        /// A table the operation reads, by the role it plays (repeatable).
        /// Format: ROLE=TABLE. When `--operation` is omitted, omitting both
        /// `--on` and `--read` keeps the recorded reads.
        #[arg(long = "read", value_name = "ROLE=TABLE")]
        reads: Vec<String>,

        /// An argument of the operation (repeatable). Format: KEY=VALUE. When
        /// `--operation` is given, replaces the recorded arguments in full;
        /// when `--operation` is omitted, overlays these keys onto the
        /// recorded arguments.
        #[arg(long = "arg", value_name = "KEY=VALUE")]
        args: Vec<String>,

        /// Replace the step's `secrets:` with these top-level secrets declared
        /// in arcform.yaml (repeatable). Omit both `--secret` and
        /// `--clear-secrets` to preserve any existing secrets.
        #[arg(long = "secret", value_name = "NAME", conflicts_with = "clear_secrets")]
        secrets: Vec<String>,

        /// Clear the step's `secrets:`: deletes the key in a block-mapping step
        /// (or sets `[]` in flow or dash-line layouts).
        #[arg(long, conflicts_with = "secrets")]
        clear_secrets: bool,

        /// Replace or add the step's one-line `description:`. Omit both
        /// `--description` and `--clear-description` to preserve any existing
        /// description.
        #[arg(
            long,
            value_name = "TEXT",
            allow_hyphen_values = true,
            conflicts_with = "clear_description"
        )]
        description: Option<String>,

        /// Clear the step's description: deletes the `description:` key when it
        /// occupies its own line in a block-mapping step, and otherwise sets it
        /// to `null` (which loads as no description).
        #[arg(long, conflicts_with = "description")]
        clear_description: bool,

        /// Protocol directory (where arcform.yaml lives).
        #[arg(long, default_value = ".")]
        dir: PathBuf,

        /// Print the updated step (`step`, `operation`, `model`, `notes`,
        /// `changed`, and `extensions` / `secrets` when non-empty) as JSON
        /// instead of text.
        #[arg(long)]
        json: bool,
    },
    /// Print what a step was recorded as, as JSON: the operation, the tables it
    /// reads and the arguments it was recorded with, read from the record its
    /// generated model carries, and `as_recorded`, whether the model is still
    /// what arc writes for that record; or `operation` null for a step not
    /// recorded as an operation. Reads the protocol's files and runs nothing.
    Read {
        /// The step's name, as arcform.yaml names it.
        step: String,

        /// Protocol directory (where arcform.yaml lives).
        #[arg(long, default_value = ".")]
        dir: PathBuf,
    },
}

/// The `arc step` verbs.
#[derive(Subcommand)]
pub enum StepCmd {
    /// Print, as JSON, what a step an operator makes is given: the operator's
    /// description, the path or columns the step names for each role, and for each
    /// value the operator takes, the value the step sets, the value in force when it
    /// runs and any bound worked out on the data the step reads. Runs nothing and
    /// writes nothing.
    Describe {
        /// The step's name, as arcform.yaml gives it.
        step: String,

        /// Protocol directory (where arcform.yaml lives).
        #[arg(long, default_value = ".")]
        dir: PathBuf,

        /// Describe the step as a run on this target would see it: the target's
        /// parameter values, dotenv files and run state, as `arc run --target` names one
        /// from arcform.yaml's `targets:`. Default: ARC_TARGET when set, else no target.
        #[arg(long, value_name = "NAME")]
        target: Option<String>,
    },
}

/// The operator verbs. Operator names come from `arc operator describe` with no
/// operator.
#[derive(Subcommand)]
pub enum OperatorCmd {
    /// Print, as JSON, the operators arc holds, or with an operator's name, the
    /// JSON Schema of the `with:` block its step takes. `arc mcp`'s
    /// `operator_describe` answers the same.
    Describe {
        /// The operator's name, as a step's `op:` names it (for example
        /// `http_fetch`). Omit to list every operator.
        operator: Option<String>,
    },
    /// Validate an operator's `with:` block against its JSON Schema and typed
    /// config parser without writing or running anything. Accepts `name` or
    /// `name@<semver>`. Exits 0 when valid (printing resolved reads/produces
    /// assets), or exit 1 with structured faults when invalid.
    Check {
        /// The operator's name or versioned reference (for example `parquet_export`
        /// or `parquet_export@1`).
        operator: String,

        /// The step's `with:` block, as a JSON object.
        #[arg(long = "with", value_name = "JSON", allow_hyphen_values = true)]
        with: String,

        /// Print the validation result (`valid`, `faults`, `assets`) as JSON
        /// instead of text.
        #[arg(long)]
        json: bool,
    },
    /// Record an operator as a new step at the end of a protocol: a step in
    /// arcform.yaml with the operator's name or versioned reference as `op:`
    /// and `--with` as its `with:`. The `with:` is checked against both the
    /// operator's JSON Schema and its typed config parser first, and a block
    /// that does not fit is refused naming the fault. Runs nothing; `arc run`
    /// runs the step.
    Record {
        /// The operator's name or versioned reference, as a step's `op:` names
        /// it (for example `http_fetch` or `parquet_export@1`).
        operator: String,

        /// The new step's name.
        #[arg(long)]
        name: String,

        /// The step's `with:` block, as a JSON object.
        #[arg(long = "with", value_name = "JSON", allow_hyphen_values = true)]
        with: String,

        /// One line saying what the step does and why, for whoever reads the
        /// protocol next. Written on the step as `description:`; without it the
        /// step carries none.
        #[arg(long, value_name = "TEXT", allow_hyphen_values = true)]
        description: Option<String>,

        /// The step's analytical stage: `acquire`, `shape`, `join`, `model` or
        /// `publish`, or another one-line name. Written on the step as `stage:`;
        /// without it the step carries none.
        #[arg(long, value_name = "STAGE", allow_hyphen_values = true)]
        stage: Option<String>,

        /// A name bundling the step with related steps inside its stage, such as
        /// `ingest/countries`. Written on the step as `group:`; without it the step
        /// carries none.
        #[arg(long, value_name = "GROUP", allow_hyphen_values = true)]
        group: Option<String>,

        /// A short label on the step, such as `plumbing` (repeatable). Written on
        /// the step under `tags:`, each once; without it the step carries none.
        #[arg(long = "tag", value_name = "TAG", allow_hyphen_values = true)]
        tags: Vec<String>,

        /// Protocol directory (where arcform.yaml lives).
        #[arg(long, default_value = ".")]
        dir: PathBuf,
    },
    /// Update an existing operator step's `with:` block (and optionally its
    /// `description:`) in place, preserving surrounding manifest comments and
    /// sibling steps. The replacement `with:` is checked against the step's
    /// operator schema and typed config parser before anything is written.
    /// Runs nothing; `arc run` runs the step.
    Update {
        /// The existing operator step's name.
        #[arg(long)]
        step: String,

        /// The replacement `with:` block, as a JSON object.
        #[arg(long = "with", value_name = "JSON", allow_hyphen_values = true)]
        with: String,

        /// Replace or add the step's one-line `description:`. Omit both
        /// `--description` and `--clear-description` to preserve any existing
        /// description.
        #[arg(
            long,
            value_name = "TEXT",
            allow_hyphen_values = true,
            conflicts_with = "clear_description"
        )]
        description: Option<String>,

        /// Clear the step's description: deletes the `description:` key when it
        /// occupies its own line in a block-mapping step, and otherwise sets it
        /// to `null` (which loads as no description).
        #[arg(long, conflicts_with = "description")]
        clear_description: bool,

        /// Protocol directory (where arcform.yaml lives).
        #[arg(long, default_value = ".")]
        dir: PathBuf,
    },
}

#[derive(Subcommand)]
pub enum LakeCmd {
    /// Move a lake onto a new catalogue with a different data path.
    ///
    /// DuckLake cannot change a catalogue's persisted data path, so this builds
    /// a new catalogue with `--data-path`, creates each table of the old one in
    /// it, registers each table's current data files by address (the files stay
    /// where they are) and recreates its views, in one snapshot. A table with
    /// deleted rows is refused. The `meta` schema is not carried, and of each table
    /// only its column names and types are: no NOT NULL, defaults or partitioning.
    ///
    /// With `--upload` the new catalogue is also written to the object store,
    /// only if nothing is there yet. `--credential-env` names the environment
    /// variables that hold the store's credentials, as
    /// `<type>:<param>=<VAR>,...`: `r2:account_id=VAR,key_id=VAR,secret=VAR`, or
    /// `s3:endpoint=VAR,key_id=VAR,secret=VAR[,region=VAR]`. The values are read
    /// from the environment and never printed.
    Rebase {
        /// The old catalogue: a file, or an https URL to download.
        #[arg(long)]
        from: String,

        /// Where to write the new catalogue file. Must not exist.
        #[arg(long)]
        out: PathBuf,

        /// The new catalogue's persisted data path, an https URL.
        #[arg(long = "data-path")]
        data_path: String,

        /// Also upload the result to this catalogue URL's key, if absent.
        #[arg(long, requires_all = ["bucket", "credential_env"])]
        upload: Option<String>,

        /// The bucket to upload into.
        #[arg(long, requires = "upload")]
        bucket: Option<String>,

        /// Credentials by environment variable name: `<type>:<param>=<VAR>,...`.
        #[arg(long = "credential-env", value_name = "SPEC", requires = "upload")]
        credential_env: Option<String>,
    },
    /// Write a table's full Data Package descriptor, or every table's, from a lake.
    ///
    /// The lake's `meta.descriptors` holds each table's descriptor without the
    /// package's `created` and its resource's `bytes` and `hash`, which change on
    /// every republish. This fills them from the table's publication: `created` from
    /// the newest catalogue snapshot that published the readable copy, `hash` from
    /// that publish's run log, or from its snapshot's commit info when the publish
    /// failed after the snapshot landed, and `bytes` from the readable copy itself. It writes the
    /// descriptor a reader downloads, as JSON with sorted keys. With `--all` it writes
    /// one JSON object mapping each table to its descriptor. The catalogue may be a
    /// file or an http(s) URL; nothing needs a credential.
    Descriptor {
        /// The table, as `schema.table`.
        #[arg(required_unless_present = "all", conflicts_with = "all")]
        table: Option<String>,

        /// Every table the lake stores a descriptor for.
        #[arg(long)]
        all: bool,

        /// The catalogue: a file, or an http(s) URL.
        #[arg(long)]
        catalog: String,

        /// Write to this file instead of standard output.
        #[arg(long)]
        out: Option<PathBuf>,
    },
    /// Hold a published lake to itself, as a reader holding its addresses reads it.
    ///
    /// Downloads every table's readable copy once, past any cache in front of the lake,
    /// and holds it to what the lake says of it: its length and SHA-256 against its
    /// publish (verify); the descriptor in its footer against the one the lake stores,
    /// apart from `bytes`, `hash` and `created` (footer); its rows against that
    /// descriptor's fields, types, constraints and keys (data); the DuckDB that wrote
    /// its footer against the one its publishing run wrote with, from that run's log
    /// (engine); with `--readme`, each README catalogue row's row count against the copy
    /// it links (row_counts); and, with `--protocols`, the checks each Protocol runs
    /// before it publishes, run again on the tables served, fetching and publishing
    /// nothing (protocol_checks).
    ///
    /// Each finding is sorted. Drift is the lake contradicting itself, or a check that
    /// could not be made, and fails the check. A finding against a repository file (a
    /// README row, or a Protocol's `engine_version` when a run log names no pin) is
    /// awaiting publish when that file changed in git after the table was published,
    /// or the table is not published yet, and main disagrees otherwise; neither fails. A
    /// Protocol's check that reads only its own tables and folder is drift otherwise.
    /// Dating needs a full git checkout.
    ///
    /// Exits 0 with no drift, 1 with drift, 2 when the check cannot run.
    Check {
        /// The catalogue: a file, or an http(s) URL.
        #[arg(long)]
        catalog: String,

        /// A folder of Protocols that publish into the lake (repeatable): each table
        /// their `ducklake_write` steps publish is tied to its Protocol, whose own checks
        /// run on it.
        #[arg(long = "protocols", value_name = "DIR")]
        protocols: Vec<PathBuf>,

        /// A README whose tables with a `rows` column state each table's size.
        #[arg(long)]
        readme: Option<PathBuf>,

        /// Write every finding, sorted, as JSON.
        #[arg(long)]
        json: Option<PathBuf>,

        /// Write the drift as Markdown, an alert's body.
        #[arg(long)]
        alert: Option<PathBuf>,

        /// Write the other findings as Markdown, a report's body.
        #[arg(long)]
        report: Option<PathBuf>,
    },
    /// Hold a README catalogue's row counts to the lake's readable copies, and with
    /// `--write` rewrite each stale figure from the counted rows.
    ///
    /// A figure is read at the precision it is written to: `10,415` must be the count
    /// exactly, and `3.38M` the count rounded half-up to two decimal places of a
    /// million. A stale figure is rewritten in the form it was written in, and every
    /// other byte of the README is kept. A row linking a copy the lake does not serve,
    /// such as a table not published yet, is reported and left as it is. Exits 1 when
    /// a figure cannot be read, or is stale and `--write` was not given; 2 when the
    /// README or the lake, or a table's copy, cannot be read.
    RowCounts {
        /// The catalogue: a file, or an http(s) URL.
        #[arg(long)]
        catalog: String,

        /// The README to read, and with `--write` to rewrite.
        #[arg(long)]
        readme: PathBuf,

        /// Rewrite each stale figure in place.
        #[arg(long)]
        write: bool,
    },
}

#[derive(Subcommand)]
pub enum RegistryCmd {
    /// List the entries available in the registry, grouped by pillar.
    List {
        /// Force a fresh fetch of the index regardless of TTL.
        #[arg(long)]
        refresh: bool,
    },
    /// Show metadata + README for a single entry.
    Show {
        name: String,
        #[arg(long)]
        refresh: bool,
    },
    /// Fetch an entry into the local cache without running it.
    Fetch {
        name: String,
        #[arg(long, conflicts_with = "latest")]
        version: Option<String>,
        #[arg(long, conflicts_with = "version")]
        latest: bool,
        #[arg(long)]
        refresh: bool,
    },
    /// Fetch (if needed) and run an entry's pipeline.
    Run {
        name: String,
        #[arg(long, conflicts_with = "latest")]
        version: Option<String>,
        #[arg(long, conflicts_with = "version")]
        latest: bool,
        #[arg(long)]
        refresh: bool,
        #[arg(long)]
        force: bool,
        #[arg(long = "param", value_name = "KEY=VALUE")]
        params: Vec<String>,
    },
}

/// One edit to a protocol spec, addressed by PATH: dot-separated mapping keys
/// with zero-based `[N]` sequence indices — `steps[2].command`,
/// `params.port.default` — and `.` alone for the manifest root. `[name=NAME]`
/// in place of an index is the sequence item whose `name` key is NAME, such as
/// `steps[name=load].command`: it stays on that step when another writer adds
/// or moves steps, where an index would not.
///
/// Replacement text is spliced verbatim, exactly as the library's write path
/// takes it: multi-line values must arrive already indented for the position
/// they land in, and a sequence item carries its own `- ` line(s). Nothing
/// here reformats on the caller's behalf — that is what keeps the rest of the
/// document byte-identical.
#[derive(Subcommand)]
pub enum EditOp {
    /// Replace the value at PATH with VALUE. For `key: value` pairs the key,
    /// separator and any trailing same-line comment are untouched. VALUE is
    /// spliced verbatim as YAML, so a string containing YAML syntax (such as
    /// `: `, `#`, a leading `-`, or surrounding spaces) must carry YAML quotes
    /// inside the shell argument (for example `'"Sorted: biggest first"'` or
    /// `"'Sorted: biggest first'"`).
    Replace {
        path: String,
        /// The YAML value to splice verbatim; YAML-quote strings containing
        /// `: `, `#`, a leading indicator, or surrounding spaces.
        #[arg(allow_hyphen_values = true)]
        value: String,
    },
    /// Rewrite one occurrence of FROM to TO inside the value at PATH — the
    /// way to touch three characters of a 20-line `command: |` block without
    /// owning the other lines. Refused unless FROM occurs exactly once there.
    Rewrite {
        path: String,
        #[arg(allow_hyphen_values = true)]
        from: String,
        #[arg(allow_hyphen_values = true)]
        to: String,
    },
    /// Add `KEY: VALUE` to the mapping at PATH (`.` for the manifest root).
    /// VALUE is spliced verbatim as YAML, so a string containing YAML syntax
    /// (such as `: `, `#`, a leading `-`, or surrounding spaces) must carry
    /// YAML quotes inside the shell argument (for example `'"Sorted: biggest first"'`
    /// or `"'Sorted: biggest first'"`).
    Add {
        path: String,
        key: String,
        /// The YAML value to splice after `KEY: `, verbatim; YAML-quote
        /// strings containing `: `, `#`, a leading indicator, or surrounding
        /// spaces.
        #[arg(allow_hyphen_values = true)]
        value: String,
    },
    /// Append ITEM to the sequence at PATH. For a block sequence the item
    /// text carries its own pre-indented `- ` line(s).
    Append {
        path: String,
        #[arg(allow_hyphen_values = true)]
        item: String,
    },
    /// Delete the element at PATH, along with its flush comment header.
    /// `steps[name=load]` deletes the step named `load` wherever it stands,
    /// so a step moved or added by another writer since the file was read
    /// cannot turn the delete onto a different step.
    Delete { path: String },
    /// Move an item of the block sequence at PATH: by index, the item at
    /// FROM so it ends up at index TO (`reorder steps 3 0`); or by name, the
    /// item named in FROM to just before or just after the one named in TO
    /// (`reorder steps name=load before=clean`, or `after=clean`). Names are
    /// looked up as the file is edited, so a step another writer added or
    /// moved since the file was read cannot turn the move onto a different
    /// step or land it somewhere else, as indices can.
    Reorder {
        path: String,
        /// The item to move: its index, or `name=<name>`.
        from: String,
        /// Where it goes: an index (with an index FROM), or `before=<name>`
        /// or `after=<name>` (with a named FROM).
        to: String,
    },
    /// Insert or update a pack revision pin under top-level `packs:`.
    SetPackPin {
        pack_id: String,
        rev: String,
        sha256: String,
    },
    /// Remove a pack revision pin from top-level `packs:` (dropping `packs:` if it was the last entry).
    RemovePackPin { pack_id: String },
}

/// The run-record verbs.
#[derive(Subcommand)]
pub enum RunsCmd {
    /// Print a run's outcome, its check counts and how its webhook went; with `--checks`,
    /// every check with its risk and sample rows, and every measure.
    Show {
        /// The run's id, as its record under build/.arcform/runs/ is named; the newest run
        /// when left out.
        run: Option<String>,

        /// Protocol directory (where arcform.yaml lives).
        #[arg(long, default_value = ".")]
        dir: PathBuf,

        /// Print every check with its risk and sample rows, and every measure.
        #[arg(long)]
        checks: bool,

        /// Print the run's checks and measures as JSON, as the run_checks MCP tool returns
        /// them, and nothing else.
        #[arg(long)]
        json: bool,

        /// Only a run on this target, as `arc run --target` names one: the newest run on
        /// it, and a run id of another target's run is refused. Default: ARC_TARGET when
        /// set, else a run on any target.
        #[arg(long, value_name = "NAME")]
        target: Option<String>,
    },
}

/// The local-history verbs. Entry ids come from `arc history list`, and a
/// file's ids from `arc history list --file` for that same file.
#[derive(Subcommand)]
pub enum HistoryCmd {
    /// List the recorded states of the protocol's spec, or with `--file` of
    /// that one file, oldest first, with the retention policy that governs
    /// them.
    List {
        /// Protocol directory (where arcform.yaml lives).
        #[arg(long, default_value = ".")]
        dir: PathBuf,

        /// List this file's own history instead of the spec's — a chart file
        /// beside the spec, say. The path is relative to the Protocol folder (`--dir`) and must stay inside it; absolute paths and `..` are refused.
        #[arg(long)]
        file: Option<PathBuf>,

        /// Print the entries as a JSON array — `id`, `kind`, `at`, `bytes` and
        /// `way` for each, oldest first — and nothing else.
        #[arg(long)]
        json: bool,
    },
    /// Print the exact bytes an entry recorded, to stdout.
    Show {
        /// The entry id, as listed by `arc history list`.
        id: String,

        /// Protocol directory (where arcform.yaml lives).
        #[arg(long, default_value = ".")]
        dir: PathBuf,

        /// Read the entry from this file's own history instead of the
        /// spec's. The path is relative to the Protocol folder (`--dir`) and must stay inside it; absolute paths and `..` are refused.
        #[arg(long)]
        file: Option<PathBuf>,
    },
    /// Roll the spec, or with `--file` that one file, back to the state an
    /// entry recorded. The state being replaced is checkpointed first, so a
    /// restore can itself be undone.
    Restore {
        /// The entry id, as listed by `arc history list`.
        id: String,

        /// Protocol directory (where arcform.yaml lives).
        #[arg(long, default_value = ".")]
        dir: PathBuf,

        /// Restore this file from its own history instead of the spec; no
        /// other file is written. The path is relative to the Protocol folder (`--dir`) and must stay inside it; absolute paths and `..` are refused.
        #[arg(long)]
        file: Option<PathBuf>,
    },
}

/// What [`create_protocol_files`] wrote: the manifest's path, and what became of the
/// ignore list and the attributes file beside it.
#[derive(Debug)]
pub(crate) struct CreatedProtocol {
    pub manifest: PathBuf,
    pub ignore: IgnoreList,
    pub merge_rule: MergeRule,
}

/// Write a new Protocol into `dir`: assemble the manifest value the arguments
/// describe and hand it to the library's creation path — the same gate and the
/// same atomic write every other caller gets. Nothing is written unless the
/// result loads; an existing spec is refused, never overwritten. Prints nothing,
/// so a caller whose standard output is a protocol channel (`arc mcp`) can use it.
pub(crate) fn create_protocol_files(
    dir: &Path,
    name: Option<String>,
    engine: Option<String>,
    db: Option<String>,
    history: &LocalHistory,
) -> Result<CreatedProtocol> {
    let name = match name {
        Some(name) => name,
        None => {
            let name = dir
                .file_name()
                .and_then(|n| n.to_str())
                .map(str::to_string)
                .ok_or_else(|| {
                    Error::ManifestValidation(
                        "cannot derive a protocol name from that directory; pass --name"
                            .to_string(),
                    )
                })?;
            // A name taken from the folder says so, and that --name sets another.
            crate::manifest::check_protocol_name(&name).map_err(|e| match e {
                Error::ManifestValidation(msg) => Error::ManifestValidation(format!(
                    "{msg}; the name was taken from the directory, so pass --name to set one"
                )),
                other => other,
            })?;
            name
        }
    };

    let mut manifest = Manifest::new_project(&name);
    if let Some(engine) = engine {
        manifest.engine = engine;
    }
    if let Some(db) = db {
        manifest.db = Some(db);
    }
    let validated = crate::spec::create_spec(dir, &manifest)?;

    // The new spec's first durable state enters local history at its save
    // boundary. Best-effort by design: the state is also the file itself, so
    // a store that cannot record costs nothing here — and creation, which
    // replaces nothing, must not fail on the safety net's account.
    let _ = history.record_save(dir, validated.text());

    // Written after the spec, so a refused or invalid manifest leaves nothing beside
    // it, and an ignore list the author wrote first is kept. The merge rule joins the
    // attributes file the author may have written first.
    let ignore = write_ignore_list(dir, manifest.db.as_deref(), &[])?;
    let merge_rule = write_merge_rule(dir)?;
    Ok(CreatedProtocol {
        manifest: dir.join(crate::spec::MANIFEST_FILENAME),
        ignore,
        merge_rule,
    })
}

/// Execute the `arc create-protocol` command: [`create_protocol_files`], then say
/// what it wrote.
pub fn create_protocol(
    dir: &Path,
    name: Option<String>,
    engine: Option<String>,
    db: Option<String>,
    history: &LocalHistory,
) -> Result<()> {
    let created = create_protocol_files(dir, name, engine, db, history)?;
    println!(
        "created {} — record steps with `arc sql record`, or edit it with `arc edit-protocol`",
        created.manifest.display()
    );
    if created.ignore == IgnoreList::Written {
        println!("created {}", dir.join(IGNORE_FILENAME).display());
    }
    match created.merge_rule {
        MergeRule::Written => println!("created {}", dir.join(ATTRIBUTES_FILENAME).display()),
        MergeRule::Added => println!(
            "added the log's merge rule to {}",
            dir.join(ATTRIBUTES_FILENAME).display()
        ),
        MergeRule::Kept => {}
    }
    Ok(())
}

/// Execute the `arc edit-protocol` command: turn the op into the library's
/// edit value and hand it to the whole write path on its checkpointed road —
/// apply, validate, checkpoint the state being replaced, write atomically.
/// The CLI's job ends at argument parsing; a refusal (an edit that does not
/// apply, a result the loader rejects, or a checkpoint that cannot land)
/// surfaces here as the error, before the file is touched.
pub fn edit_protocol(dir: &Path, op: EditOp, history: &LocalHistory) -> Result<()> {
    edit_protocol_files(dir, op, history)?;
    println!(
        "edited {}",
        dir.join(crate::spec::MANIFEST_FILENAME).display()
    );
    Ok(())
}

/// The write [`edit_protocol`] makes, without saying anything: a caller whose
/// standard output is a protocol channel (`arc mcp`) uses this one.
pub(crate) fn edit_protocol_files(dir: &Path, op: EditOp, history: &LocalHistory) -> Result<()> {
    let edit = spec_edit_of(op)?;
    crate::spec::edit_spec_with_history(dir, &[edit], history)?;
    Ok(())
}

/// The op as the library's edit value. Pure argument handling: PATH parsing
/// plus a field-for-field mapping — no edit logic lives on this side.
fn spec_edit_of(op: EditOp) -> Result<SpecEdit> {
    Ok(match op {
        EditOp::Replace { path, value } => SpecEdit::Replace {
            path: parse_path(&path)?,
            value,
        },
        EditOp::Rewrite { path, from, to } => SpecEdit::RewriteFragment {
            path: parse_path(&path)?,
            from,
            to,
        },
        EditOp::Add { path, key, value } => SpecEdit::Add {
            path: parse_path(&path)?,
            key,
            value,
        },
        EditOp::Append { path, item } => SpecEdit::Append {
            path: parse_path(&path)?,
            item,
        },
        EditOp::Delete { path } => SpecEdit::Delete {
            path: parse_path(&path)?,
        },
        EditOp::Reorder { path, from, to } => reorder_edit(parse_path(&path)?, &path, &from, &to)?,
        EditOp::SetPackPin {
            pack_id,
            rev,
            sha256,
        } => SpecEdit::SetPackPin {
            pack_id,
            rev,
            sha256,
        },
        EditOp::RemovePackPin { pack_id } => SpecEdit::RemovePackPin { pack_id },
    })
}

/// `reorder`'s FROM and TO as an edit: two indices make a
/// [`SpecEdit::Reorder`], `name=<name>` with `before=<name>` or `after=<name>`
/// a [`SpecEdit::Move`]. A name with an index is refused: an index destination
/// shifts when another writer moves a step, which naming the step to move was
/// meant to rule out, and an index to move cannot be pinned by a name.
fn reorder_edit(path: Vec<PathPart>, raw: &str, from: &str, to: &str) -> Result<SpecEdit> {
    let refused = |detail: String| Error::EditTarget {
        path: raw.to_string(),
        detail,
    };
    let named = |value: &str, prefix: &str| -> Result<Option<String>> {
        match value.strip_prefix(prefix) {
            Some("") => Err(refused(format!("`{prefix}` names no item"))),
            Some(name) => Ok(Some(name.to_string())),
            None => Ok(None),
        }
    };
    if let Some(name) = named(from, "name=")? {
        let landing = if let Some(anchor) = named(to, "before=")? {
            Landing::Before(anchor)
        } else if let Some(anchor) = named(to, "after=")? {
            Landing::After(anchor)
        } else {
            return Err(refused(format!(
                "a step moved by name lands `before=<name>` or `after=<name>`, not {to:?}"
            )));
        };
        return Ok(SpecEdit::Move {
            path,
            name,
            to: landing,
        });
    }
    let from = from.parse().map_err(|_| {
        refused(format!(
            "the item to move {from:?} is not an index or `name=<name>`"
        ))
    })?;
    let to = to.parse().map_err(|_| {
        refused(format!(
            "an item moved by index goes to an index, not {to:?}; name the item to move \
             (`name=<name>`) to place it `before=<name>` or `after=<name>`"
        ))
    })?;
    Ok(SpecEdit::Reorder { path, from, to })
}

/// `steps[2].command` → the write path's address parts; `.` alone is the
/// manifest root (an empty path — only `add` accepts one). `steps[name=load]`
/// is the step named `load`, whatever its index; the name runs to the first
/// `]`, so it may hold a `.`. A path whose syntax does not parse is refused
/// here, before any file is read.
fn parse_path(raw: &str) -> Result<Vec<PathPart>> {
    let syntax = |detail: String| Error::EditTarget {
        path: raw.to_string(),
        detail,
    };
    if raw == "." {
        return Ok(Vec::new());
    }
    if raw.is_empty() {
        return Err(syntax(
            "empty path (use `.` for the manifest root)".to_string(),
        ));
    }
    let mut parts = Vec::new();
    let mut rest = raw;
    loop {
        // One segment: a key, then any number of `[...]`, or brackets alone.
        let key_end = rest.find(['.', '[']).unwrap_or(rest.len());
        let key = &rest[..key_end];
        rest = &rest[key_end..];
        if !key.is_empty() {
            parts.push(PathPart::Key(key.to_string()));
        }
        let mut bracketed = false;
        while let Some(open) = rest.strip_prefix('[') {
            let (inside, tail) = open
                .split_once(']')
                .ok_or_else(|| syntax(format!("unclosed `[` in {rest:?}")))?;
            parts.push(match inside.strip_prefix("name=") {
                Some("") => return Err(syntax("`[name=]` names no item".to_string())),
                Some(name) => PathPart::Named(name.to_string()),
                None => PathPart::Index(inside.parse().map_err(|_| {
                    syntax(format!("index {inside:?} is not a number or `name=<name>`"))
                })?),
            });
            rest = tail;
            bracketed = true;
        }
        if key.is_empty() && !bracketed {
            return Err(syntax("empty path segment".to_string()));
        }
        if rest.is_empty() {
            break;
        }
        rest = rest
            .strip_prefix('.')
            .ok_or_else(|| syntax(format!("unexpected {rest:?} after `]`")))?;
    }
    Ok(parts)
}

/// The path `--file` names: a relative path read from the protocol directory,
/// the way `--dir` scopes everything else a history verb touches. A file outside
/// the Protocol's folder is refused: an absolute path, one with a `..`
/// component, and one that reaches out through a symbolic link.
fn history_file(dir: &Path, file: &Path) -> Result<PathBuf> {
    let outside = || {
        crate::record::refused(format!(
            "--file {} is outside the Protocol folder {}; name a file inside it",
            file.display(),
            dir.display()
        ))
    };
    if !crate::protocol_files::stays_inside_by_name(file) {
        return Err(outside());
    }
    let path = dir.join(file);
    if !crate::protocol_files::resolves_inside(dir, &path)? {
        return Err(outside());
    }
    Ok(path)
}

/// Execute `arc history list`: the recorded states of the spec in `dir`, or
/// given `file` of that one file, oldest first (the newest lands beside the
/// prompt), with the retention policy printed under the entries it governs —
/// a user should never have to hunt for the rules deciding what this command
/// shows. Each state's line ends with the way arc was reached when it was
/// written, or `not recorded` for a state written without one; last, so the
/// columns before it stand where they always have. The policy line says where
/// the snapshots are, and the line after it where the folder's log is.
pub fn history_list(
    dir: &Path,
    file: Option<&Path>,
    history: &LocalHistory,
    out: &mut impl Write,
) -> Result<()> {
    let (subject, noun, entries, restore) = match file {
        None => (
            dir.join(crate::spec::MANIFEST_FILENAME),
            "spec",
            history.entries(dir)?,
            "`arc history restore <id>`".to_string(),
        ),
        Some(file) => {
            let path = history_file(dir, file)?;
            let entries = history.entries_for_file(&path)?;
            let restore = format!("`arc history restore <id> --file {}`", file.display());
            (path, "file", entries, restore)
        }
    };
    if entries.is_empty() {
        writeln!(
            out,
            "no local history for {} yet — entries are recorded as the {noun} is saved or machine-edited",
            subject.display()
        )?;
    } else {
        for entry in &entries {
            writeln!(
                out,
                "{}  {:<10}  {}  {:>7} bytes  {}",
                entry.id,
                kind_word(entry.kind),
                humantime::format_rfc3339_seconds(entry.at),
                entry.bytes,
                entry
                    .way
                    .as_ref()
                    .map_or("not recorded", HistoryWay::as_str),
            )?;
        }
        writeln!(
            out,
            "({} recorded state(s), newest last — {restore} rolls back)",
            entries.len()
        )?;
    }
    writeln!(out, "{}", crate::history::policy_line(history.root()))?;
    writeln!(out, "{}", crate::history::log_place_line(&subject))?;
    Ok(())
}

/// The entries `arc history list --json` prints, and `arc mcp`'s `history_list`
/// returns: a JSON array, oldest first, of `id`, `kind`, `at` (RFC 3339),
/// `bytes` and `way` (`null` for a state written without one) — the spec's, or
/// given `file` that one file's.
pub(crate) fn history_entries_json(
    dir: &Path,
    file: Option<&Path>,
    history: &LocalHistory,
) -> Result<serde_json::Value> {
    let entries = match file {
        None => history.entries(dir)?,
        Some(file) => history.entries_for_file(&history_file(dir, file)?)?,
    };
    Ok(serde_json::Value::Array(
        entries
            .iter()
            .map(|entry| {
                serde_json::json!({
                    "id": entry.id,
                    "kind": kind_word(entry.kind),
                    "at": humantime::format_rfc3339_seconds(entry.at).to_string(),
                    "bytes": entry.bytes,
                    "way": entry.way.as_ref().map(HistoryWay::as_str),
                })
            })
            .collect(),
    ))
}

/// Execute `arc history show`: the exact recorded bytes and nothing else —
/// the output is the historical spec, or given `file` that file's historical
/// text, fit for a diff or a redirect.
pub fn history_show(
    dir: &Path,
    file: Option<&Path>,
    id: &str,
    history: &LocalHistory,
    out: &mut impl Write,
) -> Result<()> {
    let text = history_show_text(dir, file, id, history)?;
    write!(out, "{text}")?;
    Ok(())
}

/// The exact recorded text [`history_show`] prints, without writing to a
/// stream: `arc mcp`'s `history_show` reads through this one so both forms
/// enforce the same `--file` containment rules and entry lookup.
pub(crate) fn history_show_text(
    dir: &Path,
    file: Option<&Path>,
    id: &str,
    history: &LocalHistory,
) -> Result<String> {
    match file {
        None => history.read(dir, id),
        Some(file) => history.read_for_file(&history_file(dir, file)?, id),
    }
}

/// Execute `arc history restore`: roll the spec, or given `file` that one
/// file, back to a recorded state. The library checkpoints the state being
/// replaced first — a restore is a machine write like any other — and the
/// command says so only when there was a file to replace; restoring onto a
/// missing file says the file was created instead. Recovery is byte-faithful rather than gated, so the one thing left to
/// check is whether a restored spec still loads; when it does not, that is
/// said out loud instead of silently handing back a spec `arc run` will
/// refuse. A file that is not the spec is not a spec, and is not asked to
/// load as one.
pub fn history_restore(
    dir: &Path,
    file: Option<&Path>,
    id: &str,
    history: &LocalHistory,
    out: &mut impl Write,
) -> Result<()> {
    let restored = history_restore_files(dir, file, id, history)?;
    let what_happened = if restored.replaced {
        "the replaced state was checkpointed first"
    } else {
        "the file did not exist, so it was created and nothing was checkpointed"
    };
    writeln!(
        out,
        "restored {} to {id} — {what_happened}",
        restored.target.display()
    )?;
    if let Some(e) = restored.load_fault {
        writeln!(out, "note: the restored state does not load as a spec: {e}")?;
    }
    Ok(())
}

/// What [`history_restore_files`] wrote: the file, whether it replaced a file
/// already there (whose text the library checkpointed first), and for a spec
/// that no longer loads, why.
pub(crate) struct Restored {
    pub target: PathBuf,
    pub replaced: bool,
    pub load_fault: Option<Error>,
}

/// The write [`history_restore`] makes, without saying anything: a caller whose
/// standard output is a protocol channel (`arc mcp`) uses this one.
pub(crate) fn history_restore_files(
    dir: &Path,
    file: Option<&Path>,
    id: &str,
    history: &LocalHistory,
) -> Result<Restored> {
    // The library checkpoints the target only when it exists: a restore onto
    // a missing file (an unsaved entry makes that ordinary) replaces nothing.
    let (target, replaced, text) = match file {
        None => {
            let path = dir.join(crate::spec::MANIFEST_FILENAME);
            let replaced = path.exists();
            (path, replaced, history.restore(dir, id)?)
        }
        Some(file) => {
            let path = history_file(dir, file)?;
            let replaced = path.exists();
            let text = history.restore_for_file(&path, id)?;
            (path, replaced, text)
        }
    };
    let is_spec = target.file_name() == Some(crate::spec::MANIFEST_FILENAME.as_ref());
    let load_fault = if is_spec {
        Manifest::from_yaml_str(&text).err()
    } else {
        None
    };
    Ok(Restored {
        target,
        replaced,
        load_fault,
    })
}

fn kind_word(kind: HistoryKind) -> &'static str {
    match kind {
        HistoryKind::Save => "save",
        HistoryKind::Checkpoint => "checkpoint",
        HistoryKind::Unsaved => "unsaved",
    }
}

/// Execute the `arc init` command in the current directory.
pub fn init(name: &str) -> Result<()> {
    init_at(name, &PathBuf::from("."))
}

/// Execute the `arc init` command in a given base directory.
/// Separated from `init` for testability — tests pass a tempdir as `base`.
pub fn init_at(name: &str, base: &std::path::Path) -> Result<()> {
    crate::manifest::check_protocol_name(name)?;

    let project_dir = base.join(name);
    if project_dir.exists() {
        return Err(Error::ProjectExists(project_dir));
    }

    fs::create_dir_all(project_dir.join("models"))?;
    fs::create_dir_all(project_dir.join("sources"))?;

    let manifest = Manifest::new_project(name);
    let yaml = serde_yaml::to_string(&manifest).expect("failed to serialize manifest");
    fs::write(project_dir.join("arcform.yaml"), yaml)?;
    write_ignore_list(&project_dir, manifest.db.as_deref(), &[])?;
    write_merge_rule(&project_dir)?;

    println!("Initialized project '{}' with:", name);
    println!("  arcform.yaml");
    println!("  models/");
    println!("  sources/");
    println!("  {IGNORE_FILENAME}");
    println!("  {ATTRIBUTES_FILENAME}");
    println!();
    println!("For a complete, runnable example — SQL + command steps, preconditions,");
    println!("retries, and parameters — see examples/brewtrend in the arcform repo.");

    Ok(())
}

/// Write `arc run --preflight-assets`'s report: JSON, or a line per pack.
fn print_preflight(
    report: &crate::local_assets::run_plan::PreflightReport,
    json: bool,
    out: &mut impl Write,
) -> Result<()> {
    use crate::local_assets::format_bytes;
    if json {
        serde_json::to_writer_pretty(&mut *out, report)
            .map_err(|e| Error::Io(std::io::Error::other(e)))?;
        writeln!(out)?;
        return Ok(());
    }
    let groups = [
        ("installed", &report.satisfied),
        ("downloads without asking", &report.auto_download),
        ("needs confirmation to download", &report.confirm_required),
        ("corrupt", &report.corrupt),
    ];
    let mut any = false;
    for (label, packs) in groups {
        for pack in packs {
            any = true;
            let repair = if label == "corrupt" {
                format!(" (run `arc assets pull --force {}`)", pack.pull)
            } else {
                String::new()
            };
            writeln!(
                out,
                "{} (rev {}, {}): {label}{repair}",
                pack.pack_id,
                pack.rev,
                format_bytes(pack.download_bytes)
            )?;
        }
    }
    for pin in &report.unknown_pins {
        any = true;
        writeln!(
            out,
            "{} (rev {}): pinned at a revision this arc does not know; upgrade arc",
            pin.pack_id, pin.rev
        )?;
    }
    if !any {
        writeln!(out, "The steps that would run need no local asset pack.")?;
    }
    writeln!(
        out,
        "asset store: {} ({} free; auto-download up to {})",
        report.assets_root.display(),
        format_bytes(report.free_bytes),
        format_bytes(report.threshold_bytes)
    )?;
    Ok(())
}

/// Resolve `--input`, `--source-dir`, `--db`, `--no-publish`, `--no-notify`, and
/// `--forwarded-secret` relative to `base_dir` (startup cwd) before `enter_protocol_dir`
/// changes the working directory.
fn resolve_run_overrides_at(
    base_dir: &Path,
    raw_inputs: &[String],
    no_publish: bool,
    no_notify: bool,
    source_dir: Option<PathBuf>,
    db: Option<PathBuf>,
    forwarded_secret_names: Vec<String>,
) -> Result<crate::runner::RunOverrides> {
    let absolutise = |p: PathBuf| {
        if p.is_relative() { base_dir.join(p) } else { p }
    };
    let inputs = crate::runner::parse_inputs(raw_inputs)?
        .into_iter()
        .map(|(name, path)| (name, absolutise(path)))
        .collect();
    Ok(crate::runner::RunOverrides {
        inputs,
        no_publish,
        no_notify,
        source_dir: source_dir.map(absolutise),
        db_override: db.map(absolutise),
        forwarded_secret_names,
        // Not a path to resolve: the caller keeps the one it was given.
        reference: None,
    })
}

/// Construct the state backend for `arc run`: an explicit `--db` override uses that single
/// database directly without touching `manifest.db` or `ARCFORM_DB_DIR`.
fn state_backend_for_run(
    manifest: &Manifest,
    dir: &Path,
    db_override: Option<&Path>,
) -> Result<DuckDbStateBackend> {
    match db_override {
        Some(db_path) => Ok(DuckDbStateBackend::new(db_path)),
        None => DuckDbStateBackend::for_protocol(manifest, dir),
    }
}

/// Build the early-failure scrubber for `arc run` from an explicit `--secrets-stdin`
/// or `--secrets-file` payload plus any non-secret-named `--forwarded-secret` keys.
fn early_scrubber_for_run(
    input: &crate::secrets::SecretInput,
    forwarded_secrets: &[String],
) -> crate::secrets::SecretScrubber {
    let early = crate::secrets::SecretScrubber::from_secret_input(input);
    let extra = input.values_for(forwarded_secrets);
    early.merged_with(&extra)
}

/// Execute the `arc run` command.
#[allow(clippy::too_many_arguments)]
fn run_pipeline_with_scrubber(
    dir: &Path,
    force: bool,
    publish: bool,
    fail_on_warn: bool,
    raw_params: &[String],
    assets: crate::runner::AssetRunOptions,
    target: Option<&str>,
    raw_inputs: &[String],
    mut overrides: crate::runner::RunOverrides,
    secrets_input: Option<crate::secrets::SecretInput>,
    scrubber_out: Option<&mut Option<crate::secrets::SecretScrubber>>,
) -> Result<()> {
    let cli_params = crate::runner::parse_params(raw_params)?;
    let startup_cwd = std::env::current_dir()?;
    let cli_overrides = resolve_run_overrides_at(
        &startup_cwd,
        raw_inputs,
        overrides.no_publish,
        overrides.no_notify,
        overrides.source_dir.take(),
        overrides.db_override.take(),
        std::mem::take(&mut overrides.forwarded_secret_names),
    )?;
    let mut resolved_inputs =
        Vec::with_capacity(overrides.inputs.len() + cli_overrides.inputs.len());
    for (name, path) in overrides.inputs {
        let abs = if path.is_relative() {
            startup_cwd.join(path)
        } else {
            path
        };
        resolved_inputs.push((name, abs));
    }
    resolved_inputs.extend(cli_overrides.inputs);
    overrides.inputs = resolved_inputs;
    overrides.source_dir = cli_overrides.source_dir;
    overrides.db_override = cli_overrides.db_override;
    overrides.forwarded_secret_names = cli_overrides.forwarded_secret_names;

    enter_protocol_dir(dir)?;
    let dir = std::env::current_dir()?;
    let dir = dir.as_path();
    let mut manifest = Manifest::load(dir)?;
    manifest.select_target(dir, target)?;
    let engine = DuckDbEngine;
    let state = state_backend_for_run(&manifest, dir, overrides.db_override.as_deref())?;
    crate::runner::run_with_overrides_and_scrubber(
        dir,
        &engine,
        &state,
        force,
        &cli_params,
        publish,
        fail_on_warn,
        assets,
        target,
        overrides,
        secrets_input,
        scrubber_out,
    )
}

/// Make `dir` the working directory, as `arc run` always ran in the Protocol folder: SQL
/// steps, `command:` steps, hooks and checks read and write paths relative to it, and a step's
/// environment and the paths a run records name the folder in full (callers read it back with
/// `current_dir`). A path-valued environment variable arc reads that is relative is made absolute
/// first, so it keeps meaning the folder `arc` was started in.
fn enter_protocol_dir(dir: &Path) -> Result<()> {
    let abs = std::path::absolute(dir)?;
    for var in [
        "ARCFORM_DB_DIR",
        "ARCFORM_HISTORY_DIR",
        "ARCFORM_ASSETS_DIR",
        "ARCFORM_ASSETS_CATALOGUE",
        "ARCFORM_FETCH_CACHE",
        "ARCFORM_REGISTRY_CACHE",
        "FINETYPE_DUCKDB_EXT",
        "ARC_DUCKDB_BIN",
    ] {
        if let Some(value) = std::env::var_os(var)
            && let Some(absolute) = absolute_env_path(var, &value)?
        {
            // SAFETY: this runs before `arc run` or `arc registry run` starts its Protocol, and
            // no thread is running yet.
            unsafe { std::env::set_var(var, absolute) };
        }
    }
    std::env::set_current_dir(&abs).map_err(|e| {
        std::io::Error::new(e.kind(), format!("cannot enter {}: {e}", abs.display()))
    })?;
    Ok(())
}

/// What the path-valued variable `var` should be set to so it keeps meaning the folder `arc`
/// was started in, or `None` when it is to stay as it is: already absolute, empty or blank, or
/// the fetch cache's `off` switch, none of which is a relative path.
fn absolute_env_path(var: &str, value: &std::ffi::OsStr) -> Result<Option<PathBuf>> {
    let text = value.to_string_lossy();
    let not_a_path = text.trim().is_empty()
        || (var == "ARCFORM_FETCH_CACHE" && text.eq_ignore_ascii_case("off"));
    let path = Path::new(value);
    if not_a_path || !path.is_relative() {
        return Ok(None);
    }
    Ok(Some(std::path::absolute(path)?))
}

/// Execute `arc test`: run every test (or the one `name`), writing each result to `out` as it
/// finishes, and fail when any test failed.
fn test_protocol(
    dir: &Path,
    name: Option<&str>,
    junit: Option<&Path>,
    out: &mut impl Write,
) -> Result<()> {
    use crate::protocol_test::{Outcome, junit as junit_xml, print_result_styled, run_tests};
    let style = terminal::Style::stdout();
    let start = std::time::Instant::now();
    let mut written = Ok(());
    let (protocol, results) = run_tests(dir, name, |result| {
        if written.is_ok() {
            written = print_result_styled(out, style, result).and_then(|()| out.flush());
        }
    })?;
    written?;
    let failed = results
        .iter()
        .filter(|r| r.outcome != Outcome::Passed)
        .count();
    let passed = results.len() - failed;
    let total = results.len();
    let count_text = format!("{total} {}", if total == 1 { "test" } else { "tests" });
    let extra = format!("{passed} passed, {failed} failed");
    writeln!(
        out,
        "{}",
        terminal::format_summary_line(
            style,
            "Finished",
            &count_text,
            Some(&extra),
            start.elapsed()
        )
    )?;
    if let Some(path) = junit {
        std::fs::write(path, junit_xml(&protocol, &results)).map_err(|e| {
            std::io::Error::new(
                e.kind(),
                format!("cannot write the JUnit file {}: {e}", path.display()),
            )
        })?;
    }
    if failed > 0 {
        return Err(Error::TestsFailed {
            failed,
            total: results.len(),
        });
    }
    Ok(())
}

/// Execute `arc upgrade <name>`: refuse a name off the vetted list before DuckDB is asked
/// anything, check the engine's version as `arc run` does, install and load the build of
/// `name` the community registry serves, and write its SHA-256 as the pin for this DuckDB
/// version and platform through the checkpointed write path. Each refusal comes before the
/// write, so arcform.yaml is as it was; a pin that holds the hash already is not rewritten.
pub fn upgrade_extension(
    dir: &Path,
    name: &str,
    engine: &dyn Engine,
    history: &LocalHistory,
) -> Result<()> {
    let start = std::time::Instant::now();
    let manifest = Manifest::load(dir)?;
    let entry = crate::engine::vetted_extensions()
        .iter()
        .find(|entry| entry.name == name)
        .ok_or_else(|| Error::ExtensionNotVetted {
            name: name.to_string(),
        })?;
    let failed = |reason: String| Error::ExtensionUpgradeFailed {
        name: name.to_string(),
        reason,
    };
    let Some(found) = engine.preflight()?.version else {
        return Err(failed(
            "arc could not read this engine's DuckDB version, which a pin is for".to_string(),
        ));
    };
    let allow_untested = crate::engine::untested_engine_allowed();
    let warnings = crate::runner::check_engine_version(
        Some(&found),
        manifest.engine_version.as_deref(),
        allow_untested,
    )?;
    let vetted_on = crate::engine::unvetted_version_warning(entry, Some(&found));
    for warning in warnings.iter().chain(vetted_on.iter()) {
        terminal::eprintln_warning(warning);
    }
    let platform = engine
        .extension_platform()
        .map_err(|e| failed(e.to_string()))?;
    let served_by = entry.source.description();
    let path = engine
        .force_install_vetted_extension(name, entry.source)
        .map_err(|e| failed(e.to_string()))?
        .ok_or_else(|| {
            failed(format!(
                "DuckDB named no installed file for {name} after installing it"
            ))
        })?;
    let hash = crate::fetch_cache::hash_file(&path).map_err(|e| {
        failed(format!(
            "arc could not read the installed file {}: {e}",
            path.display()
        ))
    })?;

    let version = format!("v{found}");
    let at = format!("{name} on DuckDB {version}, {platform}");
    let spec = dir.join(crate::spec::MANIFEST_FILENAME);
    let old = manifest
        .extensions
        .get(name)
        .and_then(|versions| versions.get(&version))
        .and_then(|platforms| platforms.get(&platform));
    let style = terminal::Style::stdout();
    if old == Some(&hash) {
        let detail = format!(
            "pinned {hash} already, the build {served_by} serves; {} is unchanged",
            spec.display()
        );
        println!(
            "{}",
            terminal::format_verb_line(
                style,
                VerbTone::Skipped,
                "Kept",
                &at,
                Some(&detail),
                Some(start.elapsed()),
            )
        );
        return Ok(());
    }
    let text = fs::read_to_string(&spec).map_err(|e| Error::FileRead {
        path: spec.clone(),
        source: e,
    })?;
    let edits = crate::edit::scalar_edits(&text, &["extensions", name, &version, &platform], &hash);
    crate::spec::edit_spec_with_history(dir, &edits, history)?;
    let detail = match old {
        Some(old) => format!(
            "replaced the pin {old} with {hash}, the build {served_by} serves, in {}",
            spec.display()
        ),
        None => format!(
            "pinned {hash}, the build {served_by} serves, in {}",
            spec.display()
        ),
    };
    println!(
        "{}",
        terminal::format_verb_line(
            style,
            VerbTone::Done,
            "Pinned",
            &at,
            Some(&detail),
            Some(start.elapsed()),
        )
    );
    Ok(())
}

/// The local-history store as every verb of the command line opens it: the
/// conventional root, reached by [`HistoryWay::TERMINAL`], or by the word in
/// `$ARCFORM_HISTORY_WAY` when a caller that runs `arc` sets one. Every version a
/// verb writes — `create-protocol`'s first save, `edit-protocol`'s and
/// `upgrade`'s checkpoint and save, a recording's two, and the checkpoint a
/// restore takes — carries the way from here, so none can name another.
///
/// The handle names the author [`HistoryAuthor::resolve`] finds, starting from the
/// `--author` this process was given. A verb that only reads opens the store with
/// [`open_history_to_read`], so an author setting arc cannot use stops no listing.
///
/// [`HistoryAuthor::resolve`]: crate::author::HistoryAuthor::resolve
fn open_history() -> Result<LocalHistory> {
    let history = open_history_to_read()?;
    Ok(
        match crate::author::HistoryAuthor::resolve(declared_author(), None)? {
            Some(author) => history.authored_by(author),
            None => history,
        },
    )
}

/// The store as [`open_history`] opens it, naming no author: for a verb that
/// writes no version.
fn open_history_to_read() -> Result<LocalHistory> {
    let way = match std::env::var(crate::history::HISTORY_WAY_ENV) {
        Ok(word) if !word.is_empty() => HistoryWay::new(&word).map_err(|e| match e {
            Error::HistoryWay { way, detail } => Error::HistoryWay {
                way,
                detail: format!("{} is set to it; {detail}", crate::history::HISTORY_WAY_ENV),
            },
            other => other,
        })?,
        _ => HistoryWay::TERMINAL,
    };
    Ok(LocalHistory::open_default()?.reached_by(way))
}

/// The `--author` this process was given, set once as [`dispatch`] starts.
static DECLARED_AUTHOR: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();

/// The name `--author` declared for this process, if it declared one.
pub(crate) fn declared_author() -> Option<&'static str> {
    DECLARED_AUTHOR.get().and_then(Option::as_deref)
}

/// CLI dispatch failure carrying an optional [`crate::secrets::SecretScrubber`] so
/// `cli_main` can scrub final terminal diagnostics and `ARC_ERROR_FILE`.
pub(crate) struct CliError {
    pub(crate) error: Error,
    pub(crate) scrubber: Option<crate::secrets::SecretScrubber>,
    pub(crate) exit_code_override: Option<i32>,
    /// True when the command already printed its structured error payload (for example
    /// `arc storage ls --json`) and `cli_main` should exit without printing a second
    /// diagnostic line on stderr.
    pub(crate) silent: bool,
}

/// Dispatch CLI commands.
pub(crate) fn dispatch(cli: Cli) -> std::result::Result<(), Box<CliError>> {
    let mut scrubber: Option<crate::secrets::SecretScrubber> = None;
    let mut exit_code_override: Option<i32> = None;
    let mut silent = false;
    dispatch_inner(cli, &mut scrubber, &mut exit_code_override, &mut silent).map_err(|error| {
        Box::new(CliError {
            error,
            scrubber,
            exit_code_override,
            silent,
        })
    })
}

fn dispatch_inner(
    cli: Cli,
    scrubber_out: &mut Option<crate::secrets::SecretScrubber>,
    exit_code_override: &mut Option<i32>,
    silent_out: &mut bool,
) -> Result<()> {
    let verbose = cli.verbose || std::env::var_os(VERBOSE_ENV).is_some();
    let _ = DECLARED_AUTHOR.set(cli.author.clone());
    match cli.command {
        Commands::Shell {
            command,
            readonly_vars,
        } => std::process::exit(crate::shell::run(&command, &readonly_vars)),
        Commands::Init {
            name,
            from_descriptor,
        } => match from_descriptor {
            Some(path) => crate::bridge::init_from_descriptor(&name, &path),
            None => init(&name),
        },
        Commands::CreateProtocol {
            dir,
            name,
            engine,
            db,
        } => create_protocol(&dir, name, engine, db, &open_history()?),
        Commands::EditProtocol { dir, op } => edit_protocol(&dir, op, &open_history()?),
        Commands::History { cmd } => dispatch_history(cmd),
        Commands::Run {
            dir,
            force,
            params,
            publish,
            target,
            fail_on_warn,
            preflight_assets,
            json,
            download_assets,
            no_download_assets,
            offline,
            verify_assets,
            inputs,
            no_publish,
            no_notify,
            source_dir,
            db,
            secrets_stdin,
            secrets_file,
            forwarded_secrets,
            protocol_ref,
        } => {
            if preflight_assets {
                let cli_params = crate::runner::parse_params(&params)?;
                let target = crate::manifest::chosen_target(target);
                enter_protocol_dir(&dir)?;
                let dir = std::env::current_dir()?;
                let report =
                    crate::runner::preflight_assets(&dir, force, &cli_params, target.as_deref())?;
                print_preflight(&report, json, &mut std::io::stdout())
            } else {
                // Read explicit secrets BEFORE `enter_protocol_dir` changes cwd, so a relative
                // `--secrets-file` path resolves from the caller's working directory.
                let secrets_input = if secrets_stdin {
                    Some(crate::secrets::SecretInput::from_stdin()?)
                } else if let Some(ref path) = secrets_file {
                    Some(crate::secrets::SecretInput::from_file(path)?)
                } else {
                    None
                };
                if let Some(ref input) = secrets_input {
                    *scrubber_out = Some(early_scrubber_for_run(input, &forwarded_secrets));
                }
                let assets = crate::runner::AssetRunOptions {
                    download_assets,
                    no_download: no_download_assets || offline,
                    offline,
                    verify_assets,
                };
                let target = crate::manifest::chosen_target(target);
                let overrides = crate::runner::RunOverrides {
                    inputs: Vec::new(),
                    no_publish,
                    no_notify,
                    source_dir,
                    db_override: db,
                    forwarded_secret_names: forwarded_secrets,
                    reference: protocol_ref,
                };
                run_pipeline_with_scrubber(
                    &dir,
                    force,
                    publish,
                    fail_on_warn,
                    &params,
                    assets,
                    target.as_deref(),
                    &inputs,
                    overrides,
                    secrets_input,
                    Some(scrubber_out),
                )
            }
        }
        Commands::Runs { cmd } => dispatch_runs(cmd, &mut std::io::stdout()),
        Commands::Test { name, dir, junit } => test_protocol(
            &dir,
            name.as_deref(),
            junit.as_deref(),
            &mut std::io::stdout(),
        ),
        Commands::Upgrade { name, dir } => {
            upgrade_extension(&dir, &name, &DuckDbEngine, &open_history()?)
        }
        Commands::Registry { cmd } => dispatch_registry(cmd, verbose),
        Commands::Lake { cmd } => dispatch_lake(cmd, &mut std::io::stdout()),
        Commands::Object { cmd } => dispatch_object(cmd, &mut std::io::stdout()),
        Commands::Operation { cmd } => dispatch_operation(cmd, &mut std::io::stdout()),
        Commands::Operator { cmd } => dispatch_operator(cmd, &mut std::io::stdout()),
        Commands::Step { cmd } => dispatch_step(cmd, &mut std::io::stdout()),
        Commands::Sql { cmd } => dispatch_sql(cmd, &mut std::io::stdout()),
        #[cfg(feature = "mcp")]
        Commands::Mcp => crate::mcp::serve(),
        Commands::Protocol { cmd } => {
            dispatch_protocol(cmd, &mut std::io::stdin(), &mut std::io::stdout())
        }
        Commands::Chart { cmd } => dispatch_chart(cmd, &mut std::io::stdout()),
        Commands::Report { cmd } => {
            dispatch_report(cmd, &mut std::io::stdin(), &mut std::io::stdout())
        }
        Commands::Table { cmd } => dispatch_table(cmd, &mut std::io::stdout()),
        Commands::Skills { cmd } => dispatch_skills(cmd, &mut std::io::stdout()),
        Commands::Assets { cmd } => dispatch_assets(cmd, &mut std::io::stdout()),
        Commands::Secrets { cmd } => dispatch_secrets(cmd, &mut std::io::stdout()),
        Commands::Extensions { cmd } => {
            dispatch_extensions(cmd, &mut std::io::stdout(), exit_code_override)
        }
        Commands::Storage { cmd } => dispatch_storage(
            cmd,
            &mut std::io::stdout(),
            scrubber_out,
            exit_code_override,
            silent_out,
        ),
        Commands::Database { cmd } => {
            dispatch_database(cmd, &mut std::io::stdout(), exit_code_override, silent_out)
        }
    }
}

/// Execute an `arc database` verb. An error is exit 1: printed as JSON on stdout
/// under `--json`, and on stderr otherwise. Its message is already scrubbed of
/// every credential.
fn dispatch_database(
    cmd: DatabaseCmd,
    out: &mut impl Write,
    exit_code_override: &mut Option<i32>,
    silent_out: &mut bool,
) -> Result<()> {
    use crate::database::{DatabaseError, DatabaseErrorCode, Limits, TableRef};

    let (verb, target) = match &cmd {
        DatabaseCmd::Tables { target } => ("tables", target),
        DatabaseCmd::Describe { target, .. } => ("describe", target),
        DatabaseCmd::Sample { target, .. } => ("sample", target),
    };
    let json = target.json;
    let table = |text: &str| {
        text.parse::<TableRef>()
            .map_err(|reason| DatabaseError::new(DatabaseErrorCode::Refused, reason))
    };
    let answer = (|| -> std::result::Result<String, DatabaseError> {
        // Read before anything else, so the secrets never wait in the pipe.
        let secrets = if target.secrets_stdin {
            Some(
                crate::secrets::SecretInput::from_stdin()
                    .map_err(|e| DatabaseError::new(DatabaseErrorCode::Refused, e.to_string()))?,
            )
        } else {
            None
        };
        // A name arc cannot read is refused before any database is reached for.
        let (asked, also) = match &cmd {
            DatabaseCmd::Tables { .. } => (None, Vec::new()),
            DatabaseCmd::Describe { table: name, .. } => (Some(table(name)?), Vec::new()),
            DatabaseCmd::Sample {
                table: name, also, ..
            } => (
                Some(table(name)?),
                also.iter()
                    .map(|name| table(name))
                    .collect::<std::result::Result<Vec<_>, _>>()?,
            ),
        };
        let database = crate::database::open_target(
            target.connection.as_deref(),
            target.connection_json.as_deref(),
            target.dir.as_deref(),
            secrets,
            match &cmd {
                DatabaseCmd::Sample { seconds, .. } => *seconds,
                _ => Limits::default().seconds,
            },
        )?;
        let encode = |value: serde_json::Value| format!("{value:#}");
        let encoded = |value: serde_json::Result<serde_json::Value>| {
            value
                .map(encode)
                .map_err(|e| DatabaseError::new(DatabaseErrorCode::Failed, e.to_string()))
        };
        match (&cmd, asked) {
            (DatabaseCmd::Describe { .. }, Some(asked)) => {
                let described = database.describe(&asked)?;
                if json {
                    encoded(serde_json::to_value(&described))
                } else {
                    Ok(database_description_text(&described))
                }
            }
            (
                DatabaseCmd::Sample {
                    into,
                    rows,
                    seconds,
                    bytes,
                    ..
                },
                Some(asked),
            ) => {
                let limits = Limits {
                    rows: *rows,
                    seconds: *seconds,
                    bytes: *bytes,
                };
                let sample = database.sample(&asked, &also, into, &limits)?;
                if json {
                    encoded(serde_json::to_value(&sample))
                } else {
                    Ok(database_sample_text(&sample))
                }
            }
            _ => {
                let tables = database.tables()?;
                if json {
                    encoded(serde_json::to_value(&tables).map(|t| serde_json::json!({"tables": t})))
                } else {
                    Ok(database_tables_text(&tables))
                }
            }
        }
    })();
    match answer {
        Ok(text) => {
            writeln!(out, "{}", text.trim_end())?;
            let _ = out.flush();
            Ok(())
        }
        Err(error) => {
            *exit_code_override = Some(1);
            if json {
                // The error as its type writes itself, so a tool reads it back as one.
                let payload = serde_json::to_string(&error)
                    .map_err(|e| Error::Io(std::io::Error::other(e)))?;
                writeln!(out, "{payload}")?;
                let _ = out.flush();
                *silent_out = true;
            }
            Err(Error::Io(std::io::Error::other(format!(
                "database {verb} ({}): {}",
                error.code.as_str(),
                escape_terminal_control(&error.message),
            ))))
        }
    }
}

/// `arc database tables` for a reader: one line a table, its kind, then its row count
/// and size where the database gave them.
fn database_tables_text(tables: &[crate::database::TableEntry]) -> String {
    use crate::database::{TableKind, TableRef};

    if tables.is_empty() {
        return "(no tables)".to_string();
    }
    let names: Vec<String> = tables
        .iter()
        .map(|t| escape_terminal_control(&TableRef::new(t.schema.as_deref(), &t.name).to_string()))
        .collect();
    let width = names.iter().map(|n| n.chars().count()).max().unwrap_or(0);
    let mut out = String::new();
    for (entry, name) in tables.iter().zip(&names) {
        let kind = match entry.kind {
            TableKind::Table => "table",
            TableKind::View => "view",
            TableKind::Collection => "collection",
        };
        let mut line = format!("{name:<width$}  {kind}");
        if let Some(rows) = entry.estimated_rows {
            line.push_str(&format!("  ~{rows} rows"));
        }
        if let Some(bytes) = entry.estimated_bytes {
            line.push_str(&format!("  {}", crate::local_assets::format_bytes(bytes)));
        }
        out.push_str(line.trim_end());
        out.push('\n');
    }
    out
}

/// `arc database describe` for a reader: the columns, then the keys, links and triggers
/// the table has.
fn database_description_text(described: &crate::database::TableDescription) -> String {
    use crate::database::TableRef;

    let safe = |text: &str| escape_terminal_control(text);
    let list = |names: &[String]| names.iter().map(|n| safe(n)).collect::<Vec<_>>().join(", ");
    let percent = |share: f64| format!("{:.0}%", share * 100.0);
    let mut out = format!(
        "{}\n",
        safe(&TableRef::new(described.schema.as_deref(), &described.name).to_string())
    );
    let name_width = described
        .columns
        .iter()
        .map(|c| safe(&c.name).chars().count())
        .max()
        .unwrap_or(0);
    let type_width = described
        .columns
        .iter()
        .map(|c| safe(&c.r#type).chars().count())
        .max()
        .unwrap_or(0);
    for column in &described.columns {
        let mut notes: Vec<String> = Vec::new();
        if column.nullable == Some(false) {
            notes.push("not null".to_string());
        }
        if column.as_text {
            notes.push("read as text".to_string());
        }
        if let Some(stats) = &column.stats {
            if let Some(share) = stats.empty_share {
                notes.push(format!("{} empty", percent(share)));
            }
            if let Some(distinct) = stats.distinct {
                notes.push(format!("~{distinct:.0} distinct"));
            }
            if !stats.common.is_empty() {
                let common: Vec<String> = stats
                    .common
                    .iter()
                    .take(3)
                    .map(|(value, share)| format!("{} {}", safe(value), percent(*share)))
                    .collect();
                notes.push(format!("most common: {}", common.join(", ")));
            }
            if let (Some(min), Some(max)) = (&stats.min, &stats.max) {
                notes.push(format!("from {} to {}", safe(min), safe(max)));
            }
        }
        let line = format!(
            "  {:<name_width$}  {:<type_width$}  {}",
            safe(&column.name),
            safe(&column.r#type),
            notes.join("; ")
        );
        out.push_str(line.trim_end());
        out.push('\n');
    }
    if !described.primary_key.is_empty() {
        out.push_str(&format!("primary key: {}\n", list(&described.primary_key)));
    }
    for key in &described.unique_keys {
        out.push_str(&format!("unique: {}\n", list(key)));
    }
    for key in &described.foreign_keys {
        out.push_str(&format!(
            "points at: {} ({} -> {})\n",
            safe(&key.to),
            list(&key.columns),
            list(&key.references)
        ));
    }
    for key in &described.referenced_by {
        out.push_str(&format!(
            "pointed at by: {} ({} -> {})\n",
            safe(&key.from),
            list(&key.columns),
            list(&key.references)
        ));
    }
    if !described.triggers.is_empty() {
        out.push_str(&format!("triggers: {}\n", list(&described.triggers)));
    }
    if !described.transactional {
        out.push_str("a write to this table cannot be rolled back\n");
    }
    out
}

/// `arc database sample` for a reader: one line a file written, then the limit that
/// stopped the sample, if one did.
fn database_sample_text(sample: &crate::database::Sample) -> String {
    use crate::database::Limit;

    let mut out = String::new();
    for file in &sample.files {
        let how = match &file.parents_of {
            Some(child) => format!("parents of {}", escape_terminal_control(child)),
            None => sample.method.clone(),
        };
        out.push_str(&format!(
            "{} rows of {} -> {} ({how})\n",
            file.rows,
            escape_terminal_control(&file.table),
            escape_terminal_control(&file.path.display().to_string()),
        ));
    }
    match sample.stopped_by {
        Some(Limit::Time) => out.push_str("stopped by the time limit\n"),
        Some(Limit::Bytes) => out.push_str("stopped by the byte limit\n"),
        None => {}
    }
    out
}

/// Execute an `arc storage` verb.
fn dispatch_storage(
    cmd: StorageCmd,
    out: &mut impl Write,
    scrubber_out: &mut Option<crate::secrets::SecretScrubber>,
    exit_code_override: &mut Option<i32>,
    silent_out: &mut bool,
) -> Result<()> {
    match cmd {
        StorageCmd::Ls {
            uri,
            dir,
            credential_json,
            secrets_stdin,
            limit,
            cursor,
            json,
        } => {
            let secrets_input = if secrets_stdin {
                match crate::secrets::SecretInput::from_stdin() {
                    Ok(input) => Some(input),
                    Err(err) => {
                        *exit_code_override = Some(1);
                        if json {
                            let payload = crate::storage::StorageError::new(
                                crate::storage::StorageErrorCode::StorageError,
                                err.to_string(),
                            );
                            let encoded =
                                serde_json::to_string(&payload).map_err(std::io::Error::other)?;
                            writeln!(out, "{encoded}")?;
                            let _ = out.flush();
                            *silent_out = true;
                        }
                        return Err(err);
                    }
                }
            } else {
                None
            };

            let req = crate::storage::StorageLsRequest {
                uri,
                dir,
                credential_json,
                secrets_input,
                limit,
                cursor,
            };
            match crate::storage::list_storage(req) {
                Ok(result) => {
                    if json {
                        let encoded =
                            serde_json::to_string_pretty(&result).map_err(std::io::Error::other)?;
                        writeln!(out, "{encoded}")?;
                    } else if result.entries.is_empty() {
                        writeln!(out, "(empty)")?;
                    } else {
                        for entry in &result.entries {
                            let safe_name = escape_terminal_control(&entry.name);
                            match entry.kind {
                                crate::storage::StorageEntryKind::Dir => {
                                    writeln!(out, "dir   {safe_name}")?;
                                }
                                crate::storage::StorageEntryKind::File => {
                                    let size = entry
                                        .size
                                        .map(|s| s.to_string())
                                        .unwrap_or_else(|| "-".to_string());
                                    let lm = entry.last_modified.as_deref().unwrap_or("-");
                                    writeln!(out, "file  {safe_name}  {size}  {lm}")?;
                                }
                            }
                        }
                        if let Some(ref next) = result.next_cursor {
                            writeln!(out, "(truncated; pass --cursor {next} for more)")?;
                        } else if result.truncated {
                            writeln!(out, "(truncated at listing cap)")?;
                        }
                    }
                    let _ = out.flush();
                    Ok(())
                }
                Err((storage_err, scrubber)) => {
                    *scrubber_out = Some(scrubber);
                    *exit_code_override = Some(1);
                    if json {
                        let encoded =
                            serde_json::to_string(&storage_err).map_err(std::io::Error::other)?;
                        writeln!(out, "{encoded}")?;
                        let _ = out.flush();
                        *silent_out = true;
                    }
                    Err(Error::Io(std::io::Error::other(format!(
                        "storage ls ({}): {}",
                        storage_err.error.as_str(),
                        escape_terminal_control(&storage_err.message),
                    ))))
                }
            }
        }
    }
}

/// Escape ASCII and Unicode control characters when printing untrusted remote
/// object names to a terminal so remote keys cannot inject ANSI escape sequences.
fn escape_terminal_control(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        if ch.is_control() {
            for escaped in ch.escape_default() {
                out.push(escaped);
            }
        } else {
            out.push(ch);
        }
    }
    out
}

/// Execute an `arc extensions` verb.
fn dispatch_extensions(
    cmd: ExtensionsCmd,
    out: &mut impl Write,
    exit_code_override: &mut Option<i32>,
) -> Result<()> {
    match cmd {
        ExtensionsCmd::Ensure {
            dir,
            ext,
            offline,
            json,
        } => {
            let result =
                ensure_extensions_inner(dir.as_deref(), &ext, offline, json, &DuckDbEngine, out);
            match result {
                Ok(()) => {
                    if json {
                        emit_ensure_done(out, true);
                    }
                    Ok(())
                }
                Err(err) => {
                    if json {
                        emit_ensure_done(out, false);
                    }
                    *exit_code_override = Some(match &err {
                        Error::ExtensionRefused { .. } | Error::ExtensionPinRefused { .. } => 2,
                        _ => 1,
                    });
                    Err(err)
                }
            }
        }
    }
}

fn ensure_extensions_inner(
    dir: Option<&Path>,
    ext: &[String],
    offline: bool,
    json: bool,
    engine: &dyn Engine,
    out: &mut impl Write,
) -> Result<()> {
    let (manifest, requested) = if ext.is_empty() {
        let target_dir = dir.unwrap_or_else(|| Path::new("."));
        let manifest = Manifest::load(target_dir)?;
        let declared = crate::manifest::protocol_declared_extensions(&manifest);
        (Some(manifest), declared)
    } else {
        let manifest = match dir {
            Some(target_dir) => {
                if !target_dir.is_dir() {
                    return Err(Error::FileRead {
                        path: target_dir.to_path_buf(),
                        source: std::io::Error::new(
                            std::io::ErrorKind::NotFound,
                            "protocol directory not found",
                        ),
                    });
                }
                match Manifest::load(target_dir) {
                    Ok(m) => Some(m),
                    Err(Error::ManifestNotFound) => None,
                    Err(e) => return Err(e),
                }
            }
            None => None,
        };
        (manifest, ext.to_vec())
    };

    if requested.is_empty() {
        if !json {
            writeln!(out, "No DuckDB extensions declared.")?;
        }
        return Ok(());
    }

    let info = engine.preflight()?;
    let allow_untested = crate::engine::untested_engine_allowed();
    let version_warnings = crate::runner::check_engine_version(
        info.version.as_ref(),
        manifest.as_ref().and_then(|m| m.engine_version.as_deref()),
        allow_untested,
    )?;
    for warning in &version_warnings {
        terminal::eprintln_warning(warning);
    }

    let empty_pins = crate::engine::ExtensionPins::new();
    let pins = manifest
        .as_ref()
        .map(|m| &m.extensions)
        .unwrap_or(&empty_pins);
    let extensions_offline = offline || crate::local_assets::run_plan::offline_from_env();
    let style = terminal::Style::stdout();
    let mut attempted_third_party_install = false;

    let ensured = crate::engine::ensure_declared_extensions(
        engine,
        &requested,
        pins,
        info.version.as_ref(),
        extensions_offline,
        |event| {
            if let crate::engine::EnsureEvent::Installing { source, .. } = &event
                && *source != crate::extension_meta::ExtensionSource::Core
            {
                attempted_third_party_install = true;
            }
            if let crate::engine::EnsureEvent::Ready(outcome) = &event {
                for warning in &outcome.warnings {
                    terminal::eprintln_warning(warning);
                }
            }
            if json {
                emit_ensure_event_json(out, &event);
            } else {
                emit_ensure_event_plain(out, style, &event);
            }
        },
    );

    if let Some(dev_build) = &info.dev_build
        && attempted_third_party_install
    {
        terminal::eprintln_warning(format!(
            "this DuckDB build ({dev_build}) cannot download community extensions, and \
             DuckDB's own release build can. {}",
            crate::engine::release_install_fix()
        ));
    }

    let (_outcomes, _pinned, _warnings) = ensured?;
    Ok(())
}

fn emit_ensure_event_json(out: &mut dyn Write, event: &crate::engine::EnsureEvent) {
    let payload = match event {
        crate::engine::EnsureEvent::Checking { extension, source } => serde_json::json!({
            "event": "checking",
            "extension": extension,
            "source": source.alias(),
        }),
        crate::engine::EnsureEvent::Installing { extension, source } => serde_json::json!({
            "event": "installing",
            "extension": extension,
            "source": source.alias(),
        }),
        crate::engine::EnsureEvent::Ready(outcome) => {
            let status = match outcome.status {
                crate::engine::ExtensionEnsureStatus::AlreadyInstalled => "already_installed",
                crate::engine::ExtensionEnsureStatus::Installed => "installed",
                crate::engine::ExtensionEnsureStatus::StaticallyLinked => "statically_linked",
            };
            let install_path = outcome
                .install_path
                .as_ref()
                .map(|p| p.to_string_lossy().into_owned());
            serde_json::json!({
                "event": "ready",
                "extension": outcome.name,
                "source": outcome.source.alias(),
                "status": status,
                "install_path": install_path,
                "pinned": outcome.pinned,
                "sha256": outcome.sha256,
            })
        }
        crate::engine::EnsureEvent::Refused {
            extension,
            code,
            message,
        } => {
            let code = match code {
                crate::engine::EnsureRefusalCode::Unvetted => "unvetted",
                crate::engine::EnsureRefusalCode::PinMismatch => "pin_mismatch",
                crate::engine::EnsureRefusalCode::InstallFailed => "install_failed",
                crate::engine::EnsureRefusalCode::OfflineMissing => "offline_missing",
            };
            serde_json::json!({
                "event": "refused",
                "extension": extension,
                "code": code,
                "message": message,
            })
        }
    };
    if let Ok(line) = serde_json::to_string(&payload) {
        let _ = writeln!(out, "{line}");
        let _ = out.flush();
    }
}

fn emit_ensure_done(out: &mut dyn Write, ok: bool) {
    let payload = serde_json::json!({
        "event": "done",
        "ok": ok,
    });
    if let Ok(line) = serde_json::to_string(&payload) {
        let _ = writeln!(out, "{line}");
        let _ = out.flush();
    }
}

fn emit_ensure_event_plain(
    out: &mut dyn Write,
    style: terminal::Style,
    event: &crate::engine::EnsureEvent,
) {
    if let crate::engine::EnsureEvent::Ready(outcome) = event {
        let (tone, verb, status) = match outcome.status {
            crate::engine::ExtensionEnsureStatus::StaticallyLinked => {
                (VerbTone::Skipped, "Ready", "statically linked")
            }
            crate::engine::ExtensionEnsureStatus::AlreadyInstalled => {
                (VerbTone::Skipped, "Ready", "already installed")
            }
            crate::engine::ExtensionEnsureStatus::Installed => {
                (VerbTone::Done, "Installed", "installed")
            }
        };
        let detail = if outcome.pinned {
            format!("({status}, {}, pinned)", outcome.source.alias())
        } else {
            format!("({status}, {})", outcome.source.alias())
        };
        let _ = writeln!(
            out,
            "{}",
            terminal::format_verb_line(style, tone, verb, &outcome.name, Some(&detail), None)
        );
        let _ = out.flush();
    }
}

/// Execute an `arc secrets` verb.
fn dispatch_secrets(cmd: SecretsCmd, out: &mut impl Write) -> Result<()> {
    match cmd {
        SecretsCmd::Check {
            dir,
            target,
            params,
            publish,
            runnable,
            force,
            json,
        } => {
            let cli_params = crate::runner::parse_params(&params)?;
            let target = crate::manifest::chosen_target(target);
            enter_protocol_dir(&dir)?;
            let dir = std::env::current_dir()?;
            let report = crate::runner::check_secrets(
                &dir,
                target.as_deref(),
                &cli_params,
                publish,
                runnable,
                force,
            )?;
            if json {
                let encoded =
                    serde_json::to_string_pretty(&report).map_err(std::io::Error::other)?;
                writeln!(out, "{encoded}")?;
            } else if report.secrets.is_empty() {
                writeln!(out, "No secrets declared in arcform.yaml.")?;
            } else {
                for entry in &report.secrets {
                    let status = if entry.present {
                        let source = match entry.source {
                            Some(crate::secrets::SecretSourceKind::ProcessEnv) => "process_env",
                            Some(crate::secrets::SecretSourceKind::SecretsStdin) => "secrets_stdin",
                            Some(crate::secrets::SecretSourceKind::SecretsFile) => "secrets_file",
                            Some(crate::secrets::SecretSourceKind::Dotenv) => "dotenv",
                            None => "set",
                        };
                        format!("ok ({source})")
                    } else if entry.required {
                        "MISSING (required)".to_string()
                    } else {
                        "unset (optional)".to_string()
                    };
                    let where_list: Vec<&str> = entry
                        .consumers
                        .iter()
                        .map(|c| c.where_used.as_str())
                        .collect();
                    writeln!(
                        out,
                        "  {}  {}  [{}]",
                        entry.env_var,
                        status,
                        where_list.join(", ")
                    )?;
                }
            }
            if !report.missing_required.is_empty() {
                let missing = report
                    .secrets
                    .iter()
                    .filter(|s| s.required && !s.present)
                    .map(|s| {
                        let consumers: Vec<&str> =
                            s.consumers.iter().map(|c| c.where_used.as_str()).collect();
                        if consumers.is_empty() {
                            s.env_var.clone()
                        } else {
                            format!("{} (needed by {})", s.env_var, consumers.join(", "))
                        }
                    })
                    .collect();
                return Err(Error::MissingSecrets { missing });
            }
            Ok(())
        }
    }
}

/// Execute an `arc runs` verb.
fn dispatch_runs(cmd: RunsCmd, out: &mut impl Write) -> Result<()> {
    match cmd {
        RunsCmd::Show {
            run,
            dir,
            checks,
            json,
            target,
        } => {
            let target = crate::manifest::chosen_target(target);
            let contract = crate::contract::load_contract(&dir, run.as_deref(), target.as_deref())?;
            if json {
                let text = serde_json::to_string_pretty(&crate::notify::checks_json(&contract))
                    .map_err(std::io::Error::other)?;
                writeln!(out, "{text}")?;
            } else {
                crate::notify::write_run(out, &contract, checks)?;
            }
            Ok(())
        }
    }
}

/// Execute an `arc lake` verb.
fn dispatch_lake(cmd: LakeCmd, out: &mut impl Write) -> Result<()> {
    use crate::lake::rebase;
    match cmd {
        LakeCmd::Rebase {
            from,
            out: catalogue,
            data_path,
            upload,
            bucket,
            credential_env,
        } => {
            // Everything the upload needs is checked before the long rebase.
            if let Some(url) = &upload {
                rebase::upload_key(url)?;
            }
            let store = match (&upload, &bucket, &credential_env) {
                (Some(_), Some(bucket), Some(spec)) => {
                    Some(rebase::store_from_env(bucket, spec, &|name| {
                        std::env::var(name).ok()
                    })?)
                }
                _ => None,
            };
            let report = rebase::rebase(&from, &catalogue, &data_path)?;
            for (table, files) in &report.tables {
                writeln!(out, "table {table}: {files} files")?;
            }
            for view in &report.views {
                writeln!(out, "view {view}")?;
            }
            writeln!(
                out,
                "{} tables, {} views -> {}",
                report.tables.len(),
                report.views.len(),
                catalogue.display()
            )?;
            if let (Some(url), Some(store)) = (upload, store) {
                let key = rebase::upload_catalogue(&catalogue, &url, &store)?;
                writeln!(out, "uploaded {key}")?;
            }
            Ok(())
        }
        LakeCmd::Descriptor {
            table,
            all: _,
            catalog,
            out: file,
        } => {
            use crate::lake::descriptor;
            let found = descriptor::descriptors(&catalog, table.as_deref())?;
            let value = match table {
                Some(t) => found[&t].clone(),
                None => serde_json::Value::Object(found.into_iter().collect()),
            };
            let text = descriptor::encode(&value);
            match file {
                Some(path) => std::fs::write(&path, text)?,
                None => out.write_all(text.as_bytes())?,
            }
            Ok(())
        }
        LakeCmd::Check {
            catalog,
            protocols,
            readme,
            json,
            alert,
            report,
        } => crate::lake::check::run(
            &crate::lake::check::Options {
                catalog,
                protocols,
                readme,
                json,
                alert,
                report,
                // On GitHub Actions the summary is also the job's own summary page.
                step_summary: std::env::var_os("GITHUB_STEP_SUMMARY")
                    .filter(|p| !p.is_empty())
                    .map(PathBuf::from),
            },
            out,
        ),
        LakeCmd::RowCounts {
            catalog,
            readme,
            write,
        } => crate::lake::check::row_counts_command(&catalog, &readme, write, out),
    }
}

/// Execute an `arc object` verb.
fn dispatch_object(cmd: ObjectCmd, out: &mut impl Write) -> Result<()> {
    use crate::object::{self, Declared};
    match cmd {
        ObjectCmd::Verify {
            url,
            descriptor,
            catalog,
        } => {
            let from = match (&descriptor, &catalog) {
                (Some(d), _) => Declared::Descriptor(d),
                (None, Some(c)) => Declared::Catalog(c),
                (None, None) => unreachable!("clap requires one of --descriptor and --catalog"),
            };
            object::verify(&url, &from, out)
        }
        ObjectCmd::Trace { url, catalog } => object::trace(&url, &catalog, out),
        ObjectCmd::Descriptor { url } => object::descriptor(&url, out),
    }
}

/// Execute an `arc assets` verb.
fn dispatch_assets(cmd: AssetsCmd, out: &mut impl Write) -> Result<()> {
    use crate::local_assets::{
        AssetStore, ClearCategory, DownloadEvent, InstalledVia, PackCatalogue, PackPolicy,
        clear_category, error_code, format_bytes, inspect_pack, inspect_storage,
        packs_with_updates, parse_pack_spec, pull_pack, remove_pack, verify_packs,
    };

    let emit_ndjson_event = |out: &mut dyn Write, event: &DownloadEvent| {
        if let Ok(line) = serde_json::to_string(event) {
            let _ = writeln!(out, "{line}");
            let _ = out.flush();
        }
    };

    let style = terminal::Style::stdout();
    let mut pack_started: Option<std::time::Instant> = None;
    let mut emit_human_event = |out: &mut dyn Write, event: &DownloadEvent| match event {
        DownloadEvent::PackStart {
            pack_id,
            rev,
            download_bytes,
            ..
        } => {
            pack_started = Some(std::time::Instant::now());
            let detail = style.dimmed(format!("({rev}, {})", format_bytes(*download_bytes)));
            let _ = writeln!(
                out,
                "{}",
                terminal::format_verb_line(
                    style,
                    VerbTone::Running,
                    "Downloading",
                    pack_id,
                    Some(&detail),
                    None,
                )
            );
            let _ = out.flush();
        }
        DownloadEvent::PackComplete {
            pack_id,
            rev,
            installed_bytes,
            path,
            ..
        } => {
            let elapsed = pack_started.take().map(|s| s.elapsed());
            let detail = format!(
                "{} {}",
                style.dimmed(format!("({rev}, {})", format_bytes(*installed_bytes))),
                style.dimmed(format!("at {}", path.display()))
            );
            let _ = writeln!(
                out,
                "{}",
                terminal::format_verb_line(
                    style,
                    VerbTone::Done,
                    "Installed",
                    pack_id,
                    Some(&detail),
                    elapsed,
                )
            );
            let _ = out.flush();
        }
        DownloadEvent::PackProgress { .. }
        | DownloadEvent::PackVerifying { .. }
        | DownloadEvent::PackExtracting { .. }
        | DownloadEvent::PackError { .. } => {}
    };

    let emit_lookup_error = |out: &mut dyn Write, pack_id: &str, err: &Error, json: bool| {
        if json {
            let ev = DownloadEvent::PackError {
                pack_id: pack_id.to_string(),
                code: error_code(err).to_string(),
                message: err.to_string(),
            };
            emit_ndjson_event(out, &ev);
        }
    };

    match cmd {
        AssetsCmd::List { protocol, json } => {
            let store = AssetStore::from_env()?;
            let _ = store.cleanup_stale_staging();
            let catalogue = PackCatalogue::from_env()?;
            let summary = inspect_storage(&store, &catalogue, protocol.as_deref())?;
            if json {
                let text = serde_json::to_string_pretty(&summary).map_err(std::io::Error::other)?;
                writeln!(out, "{text}")?;
            } else {
                writeln!(
                    out,
                    "Downloaded assets ({} on disk, {} free at {})",
                    format_bytes(summary.total_bytes),
                    format_bytes(summary.free_bytes),
                    summary.assets_root.display()
                )?;
                writeln!(out, "\nOperator packs:")?;
                if summary.operator_packs.is_empty() {
                    writeln!(out, "  (none)")?;
                } else {
                    for pack in &summary.operator_packs {
                        let size = if pack.total_installed_bytes > 0 {
                            format_bytes(pack.total_installed_bytes)
                        } else {
                            format!("{} download", format_bytes(pack.download_bytes))
                        };
                        let rev_part = match (&pack.active_rev, &pack.latest_rev) {
                            (Some(active), Some(latest)) if active != latest => {
                                format!("rev {active} -> {latest}")
                            }
                            (Some(active), _) => format!("rev {active}"),
                            (None, Some(latest)) => format!("latest {latest}"),
                            (None, None) => String::new(),
                        };
                        writeln!(
                            out,
                            "  {} ({})  {}  {}  {}",
                            pack.name,
                            pack.id,
                            pack.status.label(),
                            rev_part,
                            size
                        )?;
                    }
                }
                writeln!(
                    out,
                    "\nCached datasets: {} files ({})",
                    summary.cached_datasets.file_count,
                    format_bytes(summary.cached_datasets.bytes)
                )?;
                writeln!(
                    out,
                    "\nRuntime artefacts: {}",
                    format_bytes(summary.runtime_artefacts.bytes)
                )?;
                for item in &summary.runtime_artefacts.items {
                    let note = item
                        .note
                        .as_deref()
                        .map(|n| format!(" ({n})"))
                        .unwrap_or_default();
                    writeln!(
                        out,
                        "  {:<28} {}{}",
                        item.name,
                        format_bytes(item.bytes),
                        note
                    )?;
                }
            }
            Ok(())
        }

        AssetsCmd::Pull { pack, force, json } => {
            let store = AssetStore::from_env()?;
            let catalogue = PackCatalogue::from_env()?;
            let (pack_id, opt_rev) = match parse_pack_spec(&pack) {
                Ok(parsed) => parsed,
                Err(err) => {
                    emit_lookup_error(out, &pack, &err, json);
                    return Err(err);
                }
            };
            let Some(def) = catalogue.get(pack_id) else {
                let err = Error::LocalAssetUnknownPack {
                    pack_id: pack_id.to_string(),
                };
                emit_lookup_error(out, pack_id, &err, json);
                return Err(err);
            };
            let rev = match opt_rev {
                Some(r) => match def.find_revision(r) {
                    Some(found) => found,
                    None => {
                        let err = Error::LocalAssetUnknownRevision {
                            pack_id: pack_id.to_string(),
                            rev: r.to_string(),
                        };
                        emit_lookup_error(out, pack_id, &err, json);
                        return Err(err);
                    }
                },
                None => match def.latest_revision() {
                    Some(latest) => latest,
                    None => {
                        let err = Error::LocalAssetUnknownRevision {
                            pack_id: pack_id.to_string(),
                            rev: "latest".to_string(),
                        };
                        emit_lookup_error(out, pack_id, &err, json);
                        return Err(err);
                    }
                },
            };
            let via = if opt_rev.is_some() || def.policy == PackPolicy::Pinned {
                InstalledVia::Pinned
            } else {
                InstalledVia::Rolling
            };

            let mut on_event = |ev: DownloadEvent| {
                if json {
                    emit_ndjson_event(out, &ev);
                } else {
                    emit_human_event(out, &ev);
                }
            };
            pull_pack(&store, def, rev, via, force, &mut on_event)?;
            Ok(())
        }

        AssetsCmd::Update { pack_id, all, json } => {
            let store = AssetStore::from_env()?;
            let _ = store.cleanup_stale_staging();
            let catalogue = PackCatalogue::from_env()?;
            let index = store.load_index()?;

            let targets: Vec<(
                &crate::local_assets::PackDef,
                &crate::local_assets::PackRevision,
            )> = if all {
                packs_with_updates(&store, &catalogue, &index)
            } else {
                let id = pack_id.as_deref().unwrap_or("");
                let Some(def) = catalogue.get(id) else {
                    let err = Error::LocalAssetUnknownPack {
                        pack_id: id.to_string(),
                    };
                    emit_lookup_error(out, id, &err, json);
                    return Err(err);
                };
                let Some(latest) = def.latest_revision() else {
                    let err = Error::LocalAssetUnknownRevision {
                        pack_id: id.to_string(),
                        rev: "latest".to_string(),
                    };
                    emit_lookup_error(out, id, &err, json);
                    return Err(err);
                };
                if index.packs.get(id).is_none_or(|e| e.revisions.is_empty()) {
                    let err = Error::LocalAssetNotInstalled {
                        pack_id: id.to_string(),
                    };
                    emit_lookup_error(out, id, &err, json);
                    return Err(err);
                }
                vec![(def, latest)]
            };

            if targets.is_empty() && !json {
                writeln!(out, "All installed packs are up to date.")?;
                return Ok(());
            }

            let mut on_event = |ev: DownloadEvent| {
                if json {
                    emit_ndjson_event(out, &ev);
                } else {
                    emit_human_event(out, &ev);
                }
            };
            let mut first_err: Option<Error> = None;
            for (def, latest) in targets {
                let via = match def.policy {
                    PackPolicy::Rolling => InstalledVia::Rolling,
                    PackPolicy::Pinned => InstalledVia::Pinned,
                };
                if let Err(err) = pull_pack(&store, def, latest, via, false, &mut on_event)
                    && first_err.is_none()
                {
                    first_err = Some(err);
                }
            }
            if let Some(err) = first_err {
                return Err(err);
            }
            Ok(())
        }

        AssetsCmd::Remove { pack, json } => {
            let start = std::time::Instant::now();
            let store = AssetStore::from_env()?;
            let _ = store.cleanup_stale_staging();
            let (pack_id, rev) = parse_pack_spec(&pack)?;
            let report = remove_pack(&store, pack_id, rev)?;
            if json {
                let text = serde_json::to_string_pretty(&report).map_err(std::io::Error::other)?;
                writeln!(out, "{text}")?;
            } else if report.removed_revisions.is_empty() {
                writeln!(
                    out,
                    "{}",
                    style.dimmed(format!("Nothing installed to remove for {pack}."))
                )?;
            } else {
                let detail = style.dimmed(format!(
                    "({}, reclaimed {})",
                    report.removed_revisions.join(", "),
                    format_bytes(report.reclaimed_bytes)
                ));
                writeln!(
                    out,
                    "{}",
                    terminal::format_verb_line(
                        style,
                        VerbTone::Done,
                        "Removed",
                        &report.pack_id,
                        Some(&detail),
                        Some(start.elapsed()),
                    )
                )?;
            }
            Ok(())
        }

        AssetsCmd::Inspect { pack_id, json } => {
            let store = AssetStore::from_env()?;
            let _ = store.cleanup_stale_staging();
            let catalogue = PackCatalogue::from_env()?;
            let report = inspect_pack(&store, &catalogue, &pack_id)?;
            if json {
                let text = serde_json::to_string_pretty(&report).map_err(std::io::Error::other)?;
                writeln!(out, "{text}")?;
            } else {
                writeln!(out, "{} ({})", report.name, report.id)?;
                if !report.description.is_empty() {
                    writeln!(out, "  {}", report.description)?;
                }
                writeln!(
                    out,
                    "  Status: {}  Policy: {}",
                    report.status.label(),
                    report.policy.as_str()
                )?;
                if !report.operators.is_empty() {
                    writeln!(out, "  Operators: {}", report.operators.join(", "))?;
                }
                if !report.licence.is_empty() {
                    writeln!(out, "  Licence: {}", report.licence)?;
                }
                writeln!(
                    out,
                    "  Installed revisions ({}, {}):",
                    report.installed_revisions.len(),
                    format_bytes(report.total_installed_bytes)
                )?;
                for inst in &report.installed_revisions {
                    let health = if inst.healthy { "ok" } else { "corrupt" };
                    writeln!(
                        out,
                        "    {}  {}  {} files  {}  {}",
                        inst.rev,
                        format_bytes(inst.installed_bytes),
                        inst.file_count,
                        health,
                        inst.path.display()
                    )?;
                }
            }
            Ok(())
        }

        AssetsCmd::Clear { category, json } => {
            let start = std::time::Instant::now();
            let cat = match category {
                ClearCategoryArg::CachedDatasets => ClearCategory::CachedDatasets,
                ClearCategoryArg::WorkingDbs => ClearCategory::WorkingDbs,
            };
            let report = clear_category(cat)?;
            if json {
                let text = serde_json::to_string_pretty(&report).map_err(std::io::Error::other)?;
                writeln!(out, "{text}")?;
            } else {
                let detail = style.dimmed(format!(
                    "({} reclaimed)",
                    format_bytes(report.reclaimed_bytes)
                ));
                writeln!(
                    out,
                    "{}",
                    terminal::format_verb_line(
                        style,
                        VerbTone::Done,
                        "Cleared",
                        &report.category,
                        Some(&detail),
                        Some(start.elapsed()),
                    )
                )?;
            }
            Ok(())
        }

        AssetsCmd::Verify { pack_id, json } => {
            let start = std::time::Instant::now();
            let store = AssetStore::from_env()?;
            let _ = store.cleanup_stale_staging();
            let report = verify_packs(&store, pack_id.as_deref())?;
            if json {
                let text = serde_json::to_string_pretty(&report).map_err(std::io::Error::other)?;
                writeln!(out, "{text}")?;
            } else if report.results.is_empty() {
                writeln!(out, "{}", style.dimmed("No installed packs to verify."))?;
            } else {
                for r in &report.results {
                    if r.ok {
                        let detail = style.dimmed(format!("({})", r.rev));
                        writeln!(
                            out,
                            "{}",
                            terminal::format_verb_line(
                                style,
                                VerbTone::Done,
                                "Verified",
                                &r.pack_id,
                                Some(&detail),
                                None,
                            )
                        )?;
                    } else {
                        let detail = format!(
                            "{}: {}",
                            style.dimmed(format!("({})", r.rev)),
                            r.error.as_deref().unwrap_or("verification failed")
                        );
                        writeln!(
                            out,
                            "{}",
                            terminal::format_verb_line(
                                style,
                                VerbTone::Fail,
                                "Failed",
                                &r.pack_id,
                                Some(&detail),
                                None,
                            )
                        )?;
                    }
                }
                let n = report.results.len();
                let count_text = format!("{n} {}", if n == 1 { "pack" } else { "packs" });
                let extra = (report.failed > 0).then(|| format!("{} failed", report.failed));
                writeln!(
                    out,
                    "{}",
                    terminal::format_summary_line(
                        style,
                        "Verified",
                        &count_text,
                        extra.as_deref(),
                        start.elapsed(),
                    )
                )?;
            }
            if !report.ok {
                let first = report.results.iter().find(|r| !r.ok);
                return Err(Error::LocalAssetCorrupt {
                    pack_id: first
                        .map(|r| r.pack_id.clone())
                        .unwrap_or_else(|| "unknown".to_string()),
                    detail: first.and_then(|r| r.error.clone()).unwrap_or_else(|| {
                        format!("{} pack(s) failed verification", report.failed)
                    }),
                });
            }
            Ok(())
        }
    }
}

/// Execute an `arc skills` verb.
fn dispatch_skills(cmd: SkillsCmd, out: &mut impl Write) -> Result<()> {
    match cmd {
        SkillsCmd::List => {
            for (name, version) in crate::skills::list() {
                writeln!(out, "{name:<34} arc {version}")?;
            }
            Ok(())
        }
        SkillsCmd::Install { agents, target } => {
            let home = dirs::home_dir();
            let mut targets = Vec::new();
            if !agents.is_empty() || target.is_none() {
                let home = home.as_deref().ok_or_else(|| {
                    Error::Io(std::io::Error::other(
                        "skills: no home directory to find agents in; name a folder with --target",
                    ))
                })?;
                if agents.is_empty() {
                    targets = crate::skills::agent_targets(home);
                    if targets.is_empty() {
                        return Err(Error::Io(std::io::Error::other(
                            crate::skills::no_agent_message(home),
                        )));
                    }
                } else {
                    targets = crate::skills::named_targets(home, &agents)?;
                }
            }
            if let Some(dir) = target {
                targets.push(crate::skills::AgentTarget {
                    agent: "target",
                    skills_dir: dir,
                });
            }
            let style = terminal::Style::stdout();
            let start = std::time::Instant::now();
            let outcome = crate::skills::install(&targets);
            for i in &outcome.installed {
                let detail = match &i.replaced {
                    Some(v) => format!(
                        "{} {}",
                        i.path.display(),
                        style.dimmed(format!("(replaced arc {v})"))
                    ),
                    None => i.path.display().to_string(),
                };
                writeln!(
                    out,
                    "{}",
                    terminal::format_verb_line(
                        style,
                        VerbTone::Done,
                        "Installed",
                        &format!("{:<12}", i.agent),
                        Some(&detail),
                        None,
                    )
                )?;
            }
            let n = outcome.installed.len();
            if n > 0 {
                let count_text = format!(
                    "{n} skill folder{} at arc {}",
                    if n == 1 { "" } else { "s" },
                    env!("CARGO_PKG_VERSION")
                );
                writeln!(
                    out,
                    "{}",
                    terminal::format_summary_line(
                        style,
                        "Installed",
                        &count_text,
                        None,
                        start.elapsed(),
                    )
                )?;
            }
            if outcome.refused.is_empty() && outcome.failed.is_empty() {
                return Ok(());
            }
            let mut problems = Vec::new();
            if !outcome.refused.is_empty() {
                problems.push(
                    "arc does not overwrite a folder it did not write, so nothing was installed \
                     into the skills folder of each of these:"
                        .to_string(),
                );
                for r in &outcome.refused {
                    problems.push(format!(
                        "  {:<12} {}: {}",
                        r.agent,
                        r.path.display(),
                        r.reason
                    ));
                }
            }
            if !outcome.failed.is_empty() {
                problems.push(
                    "these skills folders could not be written (each line says what went wrong, \
                     and where an earlier install was left when it could not be put back):"
                        .to_string(),
                );
            }
            for (target, e) in &outcome.failed {
                problems.push(format!(
                    "  {:<12} {}: {e}",
                    target.agent,
                    target.skills_dir.display()
                ));
            }
            Err(Error::Io(std::io::Error::other(format!(
                "skills: {}",
                problems.join("\n")
            ))))
        }
    }
}

/// Execute an `arc chart` verb. `check` prints each finding on its own line and
/// errs when there is any, with a note on standard error for each file of an
/// old `panels/` folder; `render` prints each picture's path; `move-panels`
/// prints each move.
fn dispatch_chart(cmd: ChartCmd, out: &mut impl Write) -> Result<()> {
    match cmd {
        ChartCmd::Check { dir, target } => {
            let target = crate::manifest::chosen_target(target);
            let mut found = 0;
            let mut old = Vec::new();
            for (file, findings) in
                crate::chart_check::check_charts_for_target(&dir, target.as_deref())?.1
            {
                for finding in &findings {
                    writeln!(out, "{}: {finding}", file.display())?;
                }
                found += findings.len();
                if file.starts_with(crate::chart_check::PANELS_DIR) {
                    old.push(file);
                }
            }
            for file in &old {
                eprintln!(
                    "note: {} is read as a dashboard; `arc chart move-panels` moves it to {}, \
                     which Brightfield draws from its first release after v0.1.9 (earlier \
                     releases draw only panels/)",
                    file.display(),
                    crate::chart_check::dashboard_for_panel(file).display()
                );
            }
            if found == 0 {
                Ok(())
            } else {
                Err(Error::Io(std::io::Error::other(format!(
                    "{found} thing{} in the charts and dashboards the protocol does not make",
                    if found == 1 { "" } else { "s" }
                ))))
            }
        }
        ChartCmd::Render { file, dir, theme } => {
            use crate::chart_render::{Theme, render_chart};
            let themes = match theme {
                None => Theme::ALL.to_vec(),
                Some(ThemeArg::Light) => vec![Theme::Light],
                Some(ThemeArg::Dark) => vec![Theme::Dark],
            };
            let rendered = render_chart(&dir, &file, &themes)?;
            for warning in &rendered.warnings {
                eprintln!("warning: {warning}");
            }
            let paths: String = rendered
                .pictures
                .iter()
                .map(|(_, path)| format!("{}\n", path.display()))
                .collect();
            out.write_all(paths.as_bytes()).map_err(Error::Io)
        }
        ChartCmd::MovePanels { dir } => {
            let moves = crate::protocol_files::move_panels(&dir, &open_history()?)?;
            if moves.is_empty() {
                writeln!(out, "{} has no files under panels/ to move", dir.display())?;
            }
            for (from, to) in moves {
                writeln!(out, "moved {} to {}", from.display(), to.display())?;
            }
            Ok(())
        }
    }
}

/// Execute an `arc protocol` verb: `read` inspects the protocol without running
/// anything, and `write-file` reads the file's content from `input` whole.
fn dispatch_protocol(
    cmd: ProtocolCmd,
    input: &mut impl std::io::Read,
    out: &mut impl Write,
) -> Result<()> {
    match cmd {
        ProtocolCmd::Read { dir, json } => protocol_read(&dir, json, out),
        ProtocolCmd::Spec { dir, models, json } => protocol_spec(&dir, models, json, out),
        ProtocolCmd::Check { dirs, min, floors } => crate::protocol_tree::run_protocol_check(
            &dirs,
            &floors,
            min,
            out,
            &mut std::io::stderr(),
        ),
        ProtocolCmd::Readme { dirs, write, min } => crate::protocol_tree::run_protocol_readme(
            &dirs,
            write,
            min,
            out,
            &mut std::io::stderr(),
        ),
        ProtocolCmd::WriteFile { path, dir } => {
            let mut content = String::new();
            input.read_to_string(&mut content)?;
            let written = crate::protocol_files::write_protocol_file(
                &dir,
                &path,
                &content,
                &open_history()?,
            )?;
            writeln!(
                out,
                "wrote {} as a {} in {}",
                written.path.display(),
                written.kind.word(),
                dir.display()
            )?;
            for warning in &written.warnings {
                writeln!(out, "warning: {warning}")?;
            }
            Ok(())
        }
    }
}

/// Execute `arc protocol read`: read the protocol in `dir` without running it
/// and write either JSON (`--json`) or a plain-text summary to `out`.
fn protocol_read(dir: &Path, json: bool, out: &mut impl Write) -> Result<()> {
    let reading = crate::protocol_reading::read_protocol(
        dir,
        &crate::protocol_reading::ReadOptions::default(),
    )?;
    if json {
        writeln!(out, "{:#}", serde_json::json!(reading))?;
    } else {
        write!(out, "{}", format_protocol_reading_summary(&reading))?;
    }
    Ok(())
}

/// Execute `arc protocol spec`: print `arcform.yaml` (and optionally its referenced SQL
/// models) without opening a database or running any step.
fn protocol_spec(dir: &Path, models: bool, json: bool, out: &mut impl Write) -> Result<()> {
    let spec = crate::protocol_reading::read_protocol_spec(dir, models)?;
    if json {
        writeln!(out, "{:#}", serde_json::json!(spec))?;
    } else {
        write!(out, "{}", spec.yaml)?;
        if models {
            if !spec.yaml.is_empty() && !spec.yaml.ends_with('\n') {
                writeln!(out)?;
            }
            if let Some(err) = &spec.error {
                writeln!(out, "\n# --- models unavailable (error: {err}) ---")?;
            }
            if let Some(files) = &spec.models {
                for (path, content) in files {
                    writeln!(out, "\n# --- {path} ---")?;
                    write!(out, "{content}")?;
                    if !content.is_empty() && !content.ends_with('\n') {
                        writeln!(out)?;
                    }
                }
            }
            for (path, err) in &spec.model_errors {
                writeln!(out, "\n# --- {path} (error: {err}) ---")?;
            }
        }
    }
    Ok(())
}

fn format_declared(label: &str, declared: &crate::protocol_reading::Declared) -> Option<String> {
    use crate::protocol_reading::Declared;

    match declared {
        Declared::Absent => None,
        Declared::Empty => Some(format!("{label} []")),
        Declared::Names(names) => Some(format!("{label} {}", names.join(", "))),
    }
}

fn format_protocol_reading_summary(reading: &crate::protocol_reading::ProtocolReading) -> String {
    use std::fmt::Write as _;

    use crate::protocol_reading::StepKind;

    let mut out = String::new();
    let _ = writeln!(out, "protocol: {}", reading.name);
    let _ = writeln!(out, "steps ({}):", reading.steps.len());
    for step in &reading.steps {
        let kind = match step.kind {
            StepKind::Sql => "sql",
            StepKind::Op => "op",
            StepKind::Command => "command",
            StepKind::Check => "check",
            StepKind::Measure => "measure",
            StepKind::Hook => "hook",
        };
        let mut details = Vec::new();
        if let Some(op) = &step.operator {
            details.push(format!("{}@{}", op.name, op.version));
        }
        if let Some(connection) = &step.connection {
            details.push(format!("on {connection}"));
        }
        if !step.statements.is_empty() {
            let suffix = if step.statements.len() == 1 { "" } else { "s" };
            details.push(format!("{} statement{suffix}", step.statements.len()));
        }
        if !step.reads.is_empty() {
            details.push(format!("reads {}", step.reads.join(", ")));
        }
        if !step.creates.is_empty() {
            details.push(format!("creates {}", step.creates.join(", ")));
        }
        if !step.changes.is_empty() {
            details.push(format!("changes {}", step.changes.join(", ")));
        }
        if let Some(deps) = format_declared("depends_on", &step.depends_on) {
            details.push(deps);
        }
        if let Some(prod) = format_declared("produces", &step.produces) {
            details.push(prod);
        }
        if details.is_empty() {
            let _ = writeln!(out, "  {} [{}]", step.name, kind);
        } else {
            let _ = writeln!(out, "  {} [{}]: {}", step.name, kind, details.join("; "));
        }
    }
    if !reading.connections.is_empty() {
        let _ = writeln!(out, "connections ({}):", reading.connections.len());
        for connection in &reading.connections {
            let access = if connection.read_only {
                "read-only"
            } else {
                "read-write"
            };
            let _ = writeln!(
                out,
                "  {} ({}, {access})",
                connection.name,
                connection.r#type.canonical_name()
            );
        }
    }
    if !reading.assets.is_empty() {
        let _ = writeln!(out, "assets ({}):", reading.assets.len());
        for asset in &reading.assets {
            let mut parts = Vec::new();
            if !asset.created_by.is_empty() {
                parts.push(format!("created by {}", asset.created_by.join(", ")));
            }
            if !asset.changed_by.is_empty() {
                parts.push(format!("changed by {}", asset.changed_by.join(", ")));
            }
            if parts.is_empty() {
                let _ = writeln!(out, "  {} ({})", asset.name, asset.kind);
            } else {
                let _ = writeln!(
                    out,
                    "  {} ({}): {}",
                    asset.name,
                    asset.kind,
                    parts.join("; ")
                );
            }
        }
    }
    for warning in &reading.warnings {
        let _ = writeln!(out, "warning: {warning}");
    }
    out
}

/// Execute an `arc report` verb: `write` reads bound Markdown from `--file`,
/// `--prose`, or `input` whole, validates it, and writes it with nothing
/// appended; `check` validates the configured report on disk.
fn dispatch_report(
    cmd: ReportCmd,
    input: &mut impl std::io::Read,
    out: &mut impl Write,
) -> Result<()> {
    match cmd {
        ReportCmd::Write {
            dir,
            file,
            prose,
            target,
        } => {
            let target = crate::manifest::chosen_target(target);
            let markdown = if let Some(path) = file {
                fs::read_to_string(&path).map_err(|e| Error::FileRead { path, source: e })?
            } else if let Some(text) = prose {
                text
            } else {
                let mut buf = String::new();
                input.read_to_string(&mut buf)?;
                buf
            };
            let written =
                crate::report::write_report(&dir, &markdown, target.as_deref(), &open_history()?)?;
            writeln!(out, "wrote {} in {}", written.path.display(), dir.display())?;
            for warning in &written.warnings {
                writeln!(out, "warning: {warning}")?;
            }
            Ok(())
        }
        ReportCmd::Check { dir, target } => {
            let target = crate::manifest::chosen_target(target);
            let result = crate::report_resolve::check_report_for_target(&dir, target.as_deref())?;
            let noun = |n: usize, one: &str, many: &str| {
                if n == 1 {
                    format!("{n} {one}")
                } else {
                    format!("{n} {many}")
                }
            };
            writeln!(
                out,
                "checked {}, {}, {}",
                noun(result.bindings_checked, "binding", "bindings"),
                noun(result.charts_checked, "chart", "charts"),
                noun(result.guards_checked, "guard", "guards"),
            )?;
            for diag in &result.diagnostics {
                let label = match diag.severity {
                    crate::report_resolve::DiagnosticSeverity::Error => "error",
                    crate::report_resolve::DiagnosticSeverity::Warning => "warning",
                };
                writeln!(out, "{label}: {}", crate::report::format_diagnostic(diag))?;
            }
            if !result.has_errors() {
                return Ok(());
            }
            let error_count = result
                .diagnostics
                .iter()
                .filter(|d| d.severity == crate::report_resolve::DiagnosticSeverity::Error)
                .count();
            let guard_names: Vec<&str> = result
                .failed_guards
                .iter()
                .filter_map(|g| match g {
                    crate::report_resolve::GuardStatus::Passed => None,
                    crate::report_resolve::GuardStatus::Failed { name, .. }
                    | crate::report_resolve::GuardStatus::NotRun { name } => Some(name.as_str()),
                })
                .collect();
            if !guard_names.is_empty() {
                writeln!(out, "failed guards: {}", guard_names.join(", "))?;
            }
            let mut parts = Vec::new();
            if error_count > 0 {
                parts.push(noun(error_count, "error", "errors"));
            }
            if !guard_names.is_empty() {
                parts.push(format!(
                    "{} ({})",
                    noun(guard_names.len(), "failed guard", "failed guards"),
                    guard_names.join(", ")
                ));
            }
            Err(Error::Io(std::io::Error::other(format!(
                "report check failed: {}",
                parts.join(" and ")
            ))))
        }
    }
}

/// Execute an `arc table` verb, writing its JSON to `out`. A write that fails is
/// the error, not a silent success.
fn dispatch_table(cmd: TableCmd, out: &mut impl Write) -> Result<()> {
    match cmd {
        TableCmd::Describe { table, dir, target } => {
            let target = crate::manifest::chosen_target(target);
            let described = crate::inspect::describe_table(&dir, &table, target.as_deref())?;
            writeln!(out, "{described:#}")?;
            Ok(())
        }
        TableCmd::Profile {
            table,
            format,
            sample_size,
            dir,
            target,
        } => {
            let target = crate::manifest::chosen_target(target);
            let profile = crate::inspect::profile_table(
                &dir,
                &table,
                format.into(),
                sample_size,
                target.as_deref(),
            )?;
            writeln!(out, "{profile:#}")?;
            Ok(())
        }
        TableCmd::Validate {
            table,
            schema,
            dir,
            target,
        } => {
            let target = crate::manifest::chosen_target(target);
            let report = crate::inspect::validate_table(&dir, &table, &schema, target.as_deref())?;
            writeln!(out, "{report:#}")?;
            if report["valid"] == true {
                Ok(())
            } else {
                Err(Error::Io(std::io::Error::other(format!(
                    "{table} has rows that {} rejects",
                    schema.display()
                ))))
            }
        }
    }
}

/// Execute an `arc operation` verb. `list`, `describe` and `search` read no protocol and
/// open no database: the answer comes from the catalogue arc holds. `record`
/// writes a step into a protocol and opens no protocol's database: DuckDB parses
/// its condition or its order on an empty in-memory one.
fn dispatch_operation(cmd: OperationCmd, out: &mut impl Write) -> Result<()> {
    match cmd {
        OperationCmd::List { json } => operation_list(json, out),
        OperationCmd::Describe { long_name } => operation_describe(&long_name, out),
        OperationCmd::Search { text, json } => operation_search(&text, json, out),
        OperationCmd::Record {
            long_name,
            on,
            reads,
            name,
            args,
            description,
            stage,
            group,
            tags,
            secrets,
            dir,
            json,
        } => {
            // `--arg` gives strings; an argument the operation types `integer`
            // is turned into one here, as `arc mcp`'s JSON gives it. `--read`
            // gives a role's tables one at a time; a list role's are gathered
            // into a list here, as `arc mcp`'s JSON gives them.
            let arguments =
                crate::record::typed_arguments(&long_name, operation_arguments(&args)?)?;
            let reads = crate::record::typed_reads(&long_name, &operation_reads(&reads)?);
            let history = open_history()?;
            let request = crate::record::OperationRequest {
                long_name: &long_name,
                on: on.as_deref(),
                reads: &reads,
                name: &name,
                arguments: &arguments,
                description: description.as_deref(),
                stage: stage.as_deref(),
                group: group.as_deref(),
                tags: &tags,
                secrets: &secrets,
            };
            operation_record(&dir, &request, &history, json, out)
        }
        OperationCmd::Update {
            step,
            operation,
            on,
            reads,
            args,
            secrets,
            clear_secrets,
            description,
            clear_description,
            dir,
            json,
        } => {
            if description.is_some() && clear_description {
                return Err(Error::Io(std::io::Error::other(
                    "`--description` and `--clear-description` cannot be used together",
                )));
            }
            if !secrets.is_empty() && clear_secrets {
                return Err(Error::Io(std::io::Error::other(
                    "`--secret` and `--clear-secrets` cannot be used together",
                )));
            }
            let (arguments, typed_reads) = if args.is_empty() && reads.is_empty() {
                (serde_json::Map::new(), serde_json::Map::new())
            } else {
                let target_op = match operation.as_deref() {
                    Some(op) => op.to_string(),
                    None => crate::record::recorded_operation_for_update(&dir, &step)?,
                };
                let arguments =
                    crate::record::typed_arguments(&target_op, operation_arguments(&args)?)?;
                let typed_reads = crate::record::typed_reads(&target_op, &operation_reads(&reads)?);
                (arguments, typed_reads)
            };
            let secrets_update = match (secrets.is_empty(), clear_secrets) {
                (false, false) => crate::record::SecretsUpdate::Set(&secrets),
                (true, true) => crate::record::SecretsUpdate::Clear,
                (true, false) => crate::record::SecretsUpdate::Keep,
                (false, true) => unreachable!("checked above"),
            };
            let description_update = match (description.as_deref(), clear_description) {
                (Some(d), false) => crate::record::DescriptionUpdate::Set(d),
                (None, true) => crate::record::DescriptionUpdate::Clear,
                (None, false) => crate::record::DescriptionUpdate::Keep,
                (Some(_), true) => unreachable!("checked above"),
            };
            let history = open_history()?;
            let request = crate::record::OperationUpdateRequest {
                step: &step,
                long_name: operation.as_deref(),
                on: on.as_deref(),
                reads: &typed_reads,
                arguments: &arguments,
                secrets: secrets_update,
                description: description_update,
            };
            operation_update(&dir, &request, &history, json, out)
        }
        OperationCmd::Read { step, dir } => {
            let answer = crate::record::read_step(&dir, &step)?;
            writeln!(out, "{answer:#}")?;
            Ok(())
        }
    }
}

/// Execute an `arc step` verb. `describe` prints its answer whole, or nothing
/// when it is refused.
fn dispatch_step(cmd: StepCmd, out: &mut impl Write) -> Result<()> {
    match cmd {
        StepCmd::Describe { step, dir, target } => {
            let target = crate::manifest::chosen_target(target);
            let answer = crate::step_describe::step_describe(&dir, &step, target.as_deref())?;
            writeln!(out, "{answer:#}")?;
            Ok(())
        }
    }
}

/// Execute an `arc operator` verb. `record` writes a step into a protocol and
/// runs nothing. A refusal is the error, with nothing written to the protocol or
/// to `out`.
fn dispatch_operator(cmd: OperatorCmd, out: &mut impl Write) -> Result<()> {
    match cmd {
        OperatorCmd::Describe { operator } => operator_describe(operator.as_deref(), out),
        OperatorCmd::Check {
            operator,
            with,
            json,
        } => {
            let with: serde_json::Value = serde_json::from_str(&with).map_err(|e| {
                Error::Io(std::io::Error::other(format!("`--with` is not JSON: {e}")))
            })?;
            operator_check(&operator, &with, json, out)
        }
        OperatorCmd::Record {
            operator,
            name,
            with,
            description,
            stage,
            group,
            tags,
            dir,
        } => {
            let with: serde_json::Value = serde_json::from_str(&with).map_err(|e| {
                Error::Io(std::io::Error::other(format!("`--with` is not JSON: {e}")))
            })?;
            let history = open_history()?;
            let request = crate::record::OperatorRequest {
                operator: &operator,
                name: &name,
                with: &with,
                description: description.as_deref(),
                stage: stage.as_deref(),
                group: group.as_deref(),
                tags: &tags,
            };
            operator_record(&dir, &request, &history, out)
        }
        OperatorCmd::Update {
            step,
            with,
            description,
            clear_description,
            dir,
        } => {
            if description.is_some() && clear_description {
                return Err(Error::Io(std::io::Error::other(
                    "`--description` and `--clear-description` cannot be used together",
                )));
            }
            let with: serde_json::Value = serde_json::from_str(&with).map_err(|e| {
                Error::Io(std::io::Error::other(format!("`--with` is not JSON: {e}")))
            })?;
            let description_update = match (description.as_deref(), clear_description) {
                (Some(d), false) => crate::record::DescriptionUpdate::Set(d),
                (None, true) => crate::record::DescriptionUpdate::Clear,
                (None, false) => crate::record::DescriptionUpdate::Keep,
                (Some(_), true) => unreachable!("checked above"),
            };
            let history = open_history()?;
            let request = crate::record::OperatorUpdateRequest {
                step: &step,
                with: &with,
                description: description_update,
            };
            operator_update(&dir, &request, &history, out)
        }
    }
}

/// Execute `arc operator check`: validate `with` against the operator's JSON Schema
/// and typed config parser without touching disk or running anything. Prints the
/// result as JSON or plain text, exiting 0 when valid and 1 when invalid.
fn operator_check(
    operator: &str,
    with: &serde_json::Value,
    json: bool,
    out: &mut impl Write,
) -> Result<()> {
    let result = crate::operator::check_with_full(operator, with)?;
    if json {
        let encoded = serde_json::to_value(&result).map_err(std::io::Error::other)?;
        writeln!(out, "{encoded:#}")?;
    } else if result.valid {
        writeln!(out, "ok: {operator}")?;
        if let Some(assets) = &result.assets {
            let fmt_list = |items: &[crate::spec::OperatorStepAsset]| -> String {
                if items.is_empty() {
                    "none".to_string()
                } else {
                    items
                        .iter()
                        .map(|a| format!("{} ({})", a.name, a.kind))
                        .collect::<Vec<_>>()
                        .join(", ")
                }
            };
            writeln!(out, "  reads: {}", fmt_list(&assets.reads))?;
            writeln!(out, "  produces: {}", fmt_list(&assets.produces))?;
        }
    } else {
        for fault in &result.faults {
            writeln!(out, "fault: {}", fault.message)?;
        }
    }
    if result.valid {
        Ok(())
    } else {
        let count = result.faults.len();
        Err(Error::ManifestValidation(format!(
            "`{operator}` `with:` failed validation with {count} fault{}",
            if count == 1 { "" } else { "s" }
        )))
    }
}

/// Execute `arc operator describe`: with no operator, the names of the operators
/// this build holds as `{"operators": [...]}`; with one, its `with:` JSON Schema.
/// A name the build does not hold is refused with nothing written to `out`.
fn operator_describe(operator: Option<&str>, out: &mut impl Write) -> Result<()> {
    let answer = match operator {
        None => serde_json::json!({ "operators": crate::operator::catalog_names() }),
        Some(name) => crate::operator::with_schema(name).ok_or_else(|| {
            Error::Io(std::io::Error::other(format!(
                "no operator called `{name}` — `arc operator describe` with no operator prints the operators arc holds"
            )))
        })?,
    };
    writeln!(out, "{answer:#}")?;
    Ok(())
}

/// Execute `arc operator record`: hand the request to the record path, which
/// checks `with` against the operator's schema and writes the step. A refusal is
/// the error, with nothing written to the protocol or to `out`.
fn operator_record(
    dir: &Path,
    request: &crate::record::OperatorRequest,
    history: &LocalHistory,
    out: &mut impl Write,
) -> Result<()> {
    crate::record::record_operator(dir, request, history)?;
    writeln!(
        out,
        "recorded step {} as {} in {} — `arc run` runs it",
        request.name,
        request.operator,
        dir.join(crate::spec::MANIFEST_FILENAME).display()
    )?;
    Ok(())
}

/// Execute `arc operator update`: hand the request to the update path, which
/// validates `with` against the step's operator and splices the updated block
/// in place. A refusal is the error, with nothing written to the protocol or
/// to `out`.
fn operator_update(
    dir: &Path,
    request: &crate::record::OperatorUpdateRequest,
    history: &LocalHistory,
    out: &mut impl Write,
) -> Result<()> {
    let updated = crate::record::update_operator(dir, request, history)?;
    writeln!(
        out,
        "updated step {} ({}) in {} — `arc run` runs it",
        request.step,
        updated.operator,
        dir.join(crate::spec::MANIFEST_FILENAME).display()
    )?;
    Ok(())
}

/// Execute an `arc sql` verb. `recognise` prints what arc reads a statement as,
/// read by DuckDB's parse alone: it reads no protocol and writes no file.
/// `record` writes a step into a protocol, and runs nothing. `query` runs SELECTs
/// on the protocol's database, opened read-only. A refusal is the error, with
/// nothing written to `out`.
fn dispatch_sql(cmd: SqlCmd, out: &mut impl Write) -> Result<()> {
    match cmd {
        SqlCmd::Recognise { sql } => {
            let reading = crate::record::recognise(&sql)?;
            writeln!(out, "{reading:#}")?;
            Ok(())
        }
        SqlCmd::Record {
            sql,
            name,
            description,
            stage,
            group,
            tags,
            dir,
        } => {
            let history = open_history()?;
            let request = crate::record::SqlRequest {
                sql: &sql,
                name: &name,
                description: description.as_deref(),
                stage: stage.as_deref(),
                group: group.as_deref(),
                tags: &tags,
            };
            sql_record(&dir, &request, &history, out)
        }
        SqlCmd::Rewrite { sql, step, dir } => {
            let history = open_history()?;
            sql_rewrite(&dir, &step, &sql, &history, out)
        }
        SqlCmd::Query {
            sql,
            dir,
            limit,
            target,
        } => {
            let target = crate::manifest::chosen_target(target);
            let answer = crate::inspect::query(&dir, &sql, limit, target.as_deref())?;
            writeln!(out, "{answer:#}")?;
            let failed = crate::inspect::failed_statements(&answer);
            if failed.is_empty() {
                return Ok(());
            }
            let numbers: Vec<String> = failed.iter().map(u64::to_string).collect();
            Err(Error::Io(std::io::Error::other(format!(
                "statement {} failed while running; its error is in the results",
                numbers.join(", ")
            ))))
        }
    }
}

/// Execute `arc sql record`: hand the request to the record path, which reads
/// the statement as arc reads it and writes the step. The line says which it
/// was recorded as, so a person who typed a filter sees that arc wrote the
/// operation's step and not their text. A refusal is the error, with nothing
/// written to the protocol or to `out`.
fn sql_record(
    dir: &Path,
    request: &crate::record::SqlRequest,
    history: &LocalHistory,
    out: &mut impl Write,
) -> Result<()> {
    let recorded = crate::record::record_sql(dir, request, history)?;
    let kind = match &recorded.operation {
        Some((operation, on)) => format!("{operation} on {on}"),
        None => "a SQL step".to_string(),
    };
    writeln!(
        out,
        "recorded step {} as {} in {}, as {kind} — `arc run` runs it",
        request.name,
        recorded.model.display(),
        dir.join(crate::spec::MANIFEST_FILENAME).display()
    )?;
    Ok(())
}

/// Execute `arc sql rewrite`: hand the SQL to the rewrite path, which writes the
/// step's model in place. The line says what the model now is, so a person who
/// edited a generated step past its operation sees that it is now their own SQL.
/// A refusal is the error, with nothing written to the protocol or to `out`.
fn sql_rewrite(
    dir: &Path,
    step: &str,
    sql: &str,
    history: &LocalHistory,
    out: &mut impl Write,
) -> Result<()> {
    let rewritten = crate::record::rewrite_sql(dir, step, sql, history)?;
    let kind = match &rewritten.operation {
        Some((operation, Some(on))) => format!("{operation} on {on}"),
        Some((operation, None)) => (*operation).to_string(),
        None => match rewritten.query_kind {
            Some(query_kind) => format!("its {query_kind} query"),
            None => "a SQL step of your own".to_string(),
        },
    };
    if rewritten.changed {
        writeln!(
            out,
            "rewrote step {step} in {} as {kind} — `arc run` runs it",
            dir.join(&rewritten.model).display()
        )?;
    } else {
        writeln!(
            out,
            "step {step} in {} already holds this SQL, as {kind}; nothing written",
            dir.join(&rewritten.model).display()
        )?;
    }
    Ok(())
}

/// Execute `arc operation list`: each SQL operation and explorer-facing operator
/// long name with the one line saying what it does, or the same as a JSON array
/// carrying `kind` (`"operation"` or `"operator"`), `summary`, `stage`, `title`,
/// `sentence`, and `aliases`.
fn operation_list(json: bool, out: &mut impl Write) -> Result<()> {
    if json {
        let entries = crate::record::catalogue_listing_json();
        writeln!(out, "{:#}", serde_json::Value::Array(entries))?;
        return Ok(());
    }
    let entries = crate::record::catalogue_listing_text();
    let width = entries
        .iter()
        .map(|(name, _)| name.len())
        .max()
        .unwrap_or(0);
    for (name, summary) in entries {
        writeln!(out, "{name:<width$}  {summary}")?;
    }
    Ok(())
}

/// Execute `arc operation describe`: the description of the operation or the
/// operator called `name`, as JSON. A name the build holds neither of is refused
/// with nothing written to `out`.
fn operation_describe(name: &str, out: &mut impl Write) -> Result<()> {
    let Some(description) = crate::record::describe(name) else {
        return Err(Error::Io(std::io::Error::other(format!(
            "no operation or operator called `{name}` — `arc operation list` prints the operations arc holds"
        ))));
    };
    writeln!(out, "{description:#}")?;
    Ok(())
}

/// Execute `arc operation search`: each SQL operation or explorer-facing
/// operator `text` finds, best first, as one line of its title and how it
/// matched, or as the JSON array `words::search_json` gives (carrying each
/// hit's `kind`). A text that finds nothing prints no line, or `[]`, and
/// succeeds.
fn operation_search(text: &str, json: bool, out: &mut impl Write) -> Result<()> {
    if json {
        writeln!(out, "{:#}", crate::words::search_json(text))?;
        return Ok(());
    }
    for hit in crate::words::search(text) {
        writeln!(out, "{}  {}", hit.title, hit.detail())?;
    }
    Ok(())
}

/// Execute `arc operation record`: hand the request to the record path, which
/// writes the step's SQL from the operation's catalogue entry. Nothing here
/// names an operation or an argument. A refusal is the error, with nothing
/// written to the protocol or to `out`. What the operation says of the
/// recording goes to stderr after the line on `out`, one `note:` line each.
fn operation_record(
    dir: &Path,
    request: &crate::record::OperationRequest,
    history: &LocalHistory,
    json: bool,
    out: &mut impl Write,
) -> Result<()> {
    let recorded = crate::record::record_operation(dir, request, history)?;
    if json {
        writeln!(out, "{:#}", recorded.to_json(request.name))?;
        return Ok(());
    }
    writeln!(
        out,
        "recorded step {} as {} in {} — `arc run` runs it",
        request.name,
        recorded.model.display(),
        dir.join(crate::spec::MANIFEST_FILENAME).display()
    )?;
    for note in &recorded.notes {
        eprintln!("note: {note}");
    }
    Ok(())
}

/// Execute `arc operation update`: update an existing generated SQL operation
/// step in place, rewriting its model file and updating `extensions:`,
/// `secrets:`, and `description:` in `arcform.yaml` while preserving comments.
fn operation_update(
    dir: &Path,
    request: &crate::record::OperationUpdateRequest,
    history: &LocalHistory,
    json: bool,
    out: &mut impl Write,
) -> Result<()> {
    let updated = crate::record::update_operation(dir, request, history)?;
    if json {
        writeln!(out, "{:#}", updated.to_json(request.step))?;
        return Ok(());
    }
    if updated.changed {
        writeln!(
            out,
            "updated step {} ({}) in {} — `arc run` runs it",
            request.step,
            updated.operation,
            dir.join(&updated.model).display()
        )?;
    } else {
        writeln!(
            out,
            "step {} ({}) already matches; nothing written",
            request.step, updated.operation
        )?;
    }
    for note in &updated.notes {
        eprintln!("note: {note}");
    }
    Ok(())
}

/// The `--read ROLE=TABLE` values as pairs, in the order given, which
/// [`crate::record::typed_reads`] then gathers by role. An entry without `=` is
/// refused, as `--arg`'s is.
fn operation_reads(reads: &[String]) -> Result<Vec<(String, String)>> {
    reads
        .iter()
        .map(|entry| {
            entry
                .split_once('=')
                .map(|(role, table)| (role.to_string(), table.to_string()))
                .ok_or_else(|| {
                    Error::Io(std::io::Error::other(format!(
                        "`--read {entry}` must be ROLE=TABLE"
                    )))
                })
        })
        .collect()
}

/// The `--arg KEY=VALUE` values as the operation's arguments, each a string,
/// which [`crate::record::typed_arguments`] then types. An entry without `=` is
/// refused, and so is a key given twice, rather than one value silently winning.
fn operation_arguments(args: &[String]) -> Result<serde_json::Map<String, serde_json::Value>> {
    let mut arguments = serde_json::Map::new();
    for entry in args {
        let Some((key, value)) = entry.split_once('=') else {
            return Err(Error::Io(std::io::Error::other(format!(
                "`--arg {entry}` must be KEY=VALUE"
            ))));
        };
        if arguments
            .insert(
                key.to_string(),
                serde_json::Value::String(value.to_string()),
            )
            .is_some()
        {
            return Err(Error::Io(std::io::Error::other(format!(
                "`--arg {key}` is given more than once"
            ))));
        }
    }
    Ok(arguments)
}

fn dispatch_history(cmd: HistoryCmd) -> Result<()> {
    // Only a restore writes a version, so only a restore needs an author.
    let history = match cmd {
        HistoryCmd::Restore { .. } => open_history()?,
        HistoryCmd::List { .. } | HistoryCmd::Show { .. } => open_history_to_read()?,
    };
    let mut stdout = std::io::stdout();
    match cmd {
        HistoryCmd::List {
            dir,
            file,
            json: true,
        } => {
            let entries = history_entries_json(&dir, file.as_deref(), &history)?;
            writeln!(stdout, "{entries}")?;
            Ok(())
        }
        HistoryCmd::List { dir, file, .. } => {
            history_list(&dir, file.as_deref(), &history, &mut stdout)
        }
        HistoryCmd::Show { id, dir, file } => {
            history_show(&dir, file.as_deref(), &id, &history, &mut stdout)
        }
        HistoryCmd::Restore { id, dir, file } => {
            history_restore(&dir, file.as_deref(), &id, &history, &mut stdout)
        }
    }
}

fn index_url() -> String {
    std::env::var(INDEX_URL_ENV).unwrap_or_else(|_| DEFAULT_INDEX_URL.to_string())
}

/// Run a cached registry entry from its own folder, as `arc run` runs a Protocol, then name
/// that folder: the files its steps wrote by a relative path are there, not where the command
/// was started. A failed run names it too, since earlier steps may have written files.
fn run_registry_entry(
    prepared: &crate::registry::PreparedRun,
    force: bool,
    out: &mut impl Write,
) -> Result<()> {
    enter_protocol_dir(&prepared.dir)?;
    let dir = std::env::current_dir()?;
    let manifest = Manifest::load(&dir)?;
    let state = DuckDbStateBackend::for_protocol(&manifest, &dir)?;
    let overrides = crate::runner::RunOverrides {
        reference: Some(prepared.reference.clone()),
        ..Default::default()
    };
    let outcome = crate::runner::run_with_overrides(
        &dir,
        &DuckDbEngine,
        &state,
        force,
        &prepared.params,
        false,
        false,
        crate::runner::AssetRunOptions::default(),
        None,
        overrides,
    );
    let named = writeln!(
        out,
        "{} {}",
        terminal::Style::stdout().dimmed("output folder:"),
        dir.display()
    );
    // The run's own failure is the one to report.
    outcome?;
    Ok(named?)
}

fn dispatch_registry(cmd: RegistryCmd, verbose: bool) -> Result<()> {
    let root = cache_root()?;
    let url = index_url();
    let transport = GitTarballTransport;

    match cmd {
        RegistryCmd::List { refresh } => {
            let opts = RunOptions {
                transport: &transport,
                cache_root: root,
                index_url: url,
                refresh,
                verbose,
            };
            let mut stdout = std::io::stdout();
            crate::registry::handle_list(&opts, &mut stdout)
        }
        RegistryCmd::Show { name, refresh } => {
            let opts = RunOptions {
                transport: &transport,
                cache_root: root,
                index_url: url,
                refresh,
                verbose,
            };
            let mut stdout = std::io::stdout();
            crate::registry::handle_show(&opts, &name, &mut stdout)
        }
        RegistryCmd::Fetch {
            name,
            version,
            latest,
            refresh,
        } => {
            let opts = RunOptions {
                transport: &transport,
                cache_root: root,
                index_url: url,
                refresh,
                verbose,
            };
            let mut stdout = std::io::stdout();
            let mut stderr = std::io::stderr();
            crate::registry::handle_fetch(
                &opts,
                &name,
                version,
                latest,
                &mut stdout,
                &mut stderr,
                terminal::Style::stdout(),
            )
        }
        RegistryCmd::Run {
            name,
            version,
            latest,
            refresh,
            force,
            params,
        } => {
            let opts = RunOptions {
                transport: &transport,
                cache_root: root,
                index_url: url,
                refresh,
                verbose,
            };
            let prepared = crate::registry::prepare_run(&opts, &name, version, latest, &params)?;
            run_registry_entry(&prepared, force, &mut std::io::stdout())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_relative_path_variable_is_made_absolute_and_nothing_else_is() {
        use std::ffi::OsStr;
        let abs = |var, v: &str| absolute_env_path(var, OsStr::new(v)).unwrap();
        let cwd = std::env::current_dir().unwrap();
        assert_eq!(abs("ARCFORM_DB_DIR", "dbs"), Some(cwd.join("dbs")));
        assert_eq!(
            abs("ARC_DUCKDB_BIN", "bin/duckdb"),
            Some(cwd.join("bin/duckdb"))
        );
        assert_eq!(abs("ARCFORM_DB_DIR", "/var/dbs"), None);
        assert_eq!(abs("ARCFORM_DB_DIR", ""), None);
        assert_eq!(abs("ARCFORM_DB_DIR", "  "), None);
        // `off` is the fetch cache's switch, in any case; for any other variable it is a path.
        assert_eq!(abs("ARCFORM_FETCH_CACHE", "off"), None);
        assert_eq!(abs("ARCFORM_FETCH_CACHE", "OFF"), None);
        assert_eq!(abs("ARCFORM_FETCH_CACHE", "cache"), Some(cwd.join("cache")));
        assert_eq!(abs("ARCFORM_DB_DIR", "off"), Some(cwd.join("off")));
    }

    // `arc init` creates arcform.yaml, models/, sources/ and a .gitignore.
    #[test]
    fn test_init_creates_project_structure() {
        let base = tempfile::tempdir().unwrap();
        init_at("my_project", base.path()).unwrap();

        let project = base.path().join("my_project");
        assert!(
            project.join("arcform.yaml").is_file(),
            "arcform.yaml should exist"
        );
        assert!(project.join("models").is_dir(), "models/ should exist");
        assert!(project.join("sources").is_dir(), "sources/ should exist");
        assert!(
            project.join(IGNORE_FILENAME).is_file(),
            "the ignore list should exist"
        );
    }

    // Generated manifest has correct defaults.
    #[test]
    fn test_init_manifest_defaults() {
        let base = tempfile::tempdir().unwrap();
        init_at("analytics", base.path()).unwrap();

        let yaml_path = base.path().join("analytics/arcform.yaml");
        let content = fs::read_to_string(&yaml_path).unwrap();
        let manifest: Manifest = serde_yaml::from_str(&content).unwrap();

        assert_eq!(manifest.name, "analytics");
        assert_eq!(manifest.engine, "duckdb");
        assert_eq!(manifest.db, None, "arc init writes no db: line");
        assert!(
            !content.lines().any(|l| l.starts_with("db")),
            "arc init writes no db: line:\n{content}"
        );
        let db = manifest.db_path(&base.path().join("analytics")).unwrap();
        assert!(
            !db.starts_with(base.path().canonicalize().unwrap()),
            "and its database is not beside the manifest: {}",
            db.display()
        );
        assert!(db.ends_with("analytics.duckdb"), "{}", db.display());
        assert!(manifest.top_level_steps().is_empty());
    }

    // Empty project name is rejected.
    #[test]
    fn test_init_empty_name_rejected() {
        let base = tempfile::tempdir().unwrap();
        let err = init_at("", base.path()).unwrap_err();
        assert!(
            err.to_string().contains("empty"),
            "should reject empty name: {err}"
        );
    }

    // Whitespace-only project name is rejected.
    #[test]
    fn test_init_whitespace_name_rejected() {
        let base = tempfile::tempdir().unwrap();
        let err = init_at("   ", base.path()).unwrap_err();
        assert!(
            err.to_string().contains("empty"),
            "should reject whitespace name: {err}"
        );
    }

    // Init fails if project directory already exists.
    #[test]
    fn test_init_project_already_exists() {
        let base = tempfile::tempdir().unwrap();
        init_at("my_project", base.path()).unwrap();
        let err = init_at("my_project", base.path()).unwrap_err();
        assert!(
            err.to_string().contains("already exists"),
            "should reject existing project: {err}"
        );
    }

    use clap::Parser;

    // `arc registry list` parses.
    #[test]
    fn test_registry_list_parses() {
        let cli = Cli::try_parse_from(["arc", "registry", "list"]).unwrap();
        assert!(matches!(
            cli.command,
            Commands::Registry {
                cmd: RegistryCmd::List { refresh: false }
            }
        ));
    }

    // `arc registry list --refresh` parses.
    #[test]
    fn test_registry_list_refresh_parses() {
        let cli = Cli::try_parse_from(["arc", "registry", "list", "--refresh"]).unwrap();
        assert!(matches!(
            cli.command,
            Commands::Registry {
                cmd: RegistryCmd::List { refresh: true }
            }
        ));
    }

    // `arc registry show <name>` parses.
    #[test]
    fn test_registry_show_parses() {
        let cli = Cli::try_parse_from(["arc", "registry", "show", "brewtrend"]).unwrap();
        match cli.command {
            Commands::Registry {
                cmd: RegistryCmd::Show { name, refresh },
            } => {
                assert_eq!(name, "brewtrend");
                assert!(!refresh);
            }
            _ => panic!("expected Show"),
        }
    }

    // `arc registry fetch <name> --version <ref>` parses.
    #[test]
    fn test_registry_fetch_with_version_parses() {
        let cli =
            Cli::try_parse_from(["arc", "registry", "fetch", "brewtrend", "--version", "v1.2"])
                .unwrap();
        match cli.command {
            Commands::Registry {
                cmd:
                    RegistryCmd::Fetch {
                        name,
                        version,
                        latest,
                        ..
                    },
            } => {
                assert_eq!(name, "brewtrend");
                assert_eq!(version.as_deref(), Some("v1.2"));
                assert!(!latest);
            }
            _ => panic!("expected Fetch"),
        }
    }

    // `--version` and `--latest` together are mutually exclusive at parse time.
    #[test]
    fn test_version_latest_mutually_exclusive() {
        let r = Cli::try_parse_from([
            "arc",
            "registry",
            "fetch",
            "brewtrend",
            "--version",
            "v1.0",
            "--latest",
        ]);
        assert!(
            r.is_err(),
            "version + latest together should error at parse time"
        );
    }

    // `arc registry run <name>` accepts repeated --param.
    #[test]
    fn test_registry_run_accepts_repeated_params() {
        let cli = Cli::try_parse_from([
            "arc",
            "registry",
            "run",
            "brewtrend",
            "--param",
            "DATE=2026-04-29",
            "--param",
            "MODE=local",
        ])
        .unwrap();
        match cli.command {
            Commands::Registry {
                cmd: RegistryCmd::Run { params, .. },
            } => {
                assert_eq!(params.len(), 2);
            }
            _ => panic!("expected Registry::Run"),
        }
    }

    // top-level --verbose flag is global.
    #[test]
    fn test_verbose_flag_is_global() {
        let cli = Cli::try_parse_from(["arc", "--verbose", "registry", "list"]).unwrap();
        assert!(cli.verbose);
    }

    // unknown subcommand errors.
    #[test]
    fn test_unknown_subcommand_errors() {
        let r = Cli::try_parse_from(["arc", "registry", "drop"]);
        assert!(r.is_err());
    }

    // `arc create-protocol <dir>` parses, with every option defaulted.
    #[test]
    fn test_create_protocol_parses() {
        let cli = Cli::try_parse_from(["arc", "create-protocol", "fieldbook"]).unwrap();
        match cli.command {
            Commands::CreateProtocol {
                dir,
                name,
                engine,
                db,
            } => {
                assert_eq!(dir, PathBuf::from("fieldbook"));
                assert!(name.is_none() && engine.is_none() && db.is_none());
            }
            _ => panic!("expected CreateProtocol"),
        }
    }

    // `arc edit-protocol --dir <d> replace <path> <value>` parses.
    #[test]
    fn test_edit_protocol_replace_parses() {
        let cli = Cli::try_parse_from([
            "arc",
            "edit-protocol",
            "--dir",
            "proto",
            "replace",
            "steps[0].command",
            "\"true\"",
        ])
        .unwrap();
        match cli.command {
            Commands::EditProtocol { dir, op } => {
                assert_eq!(dir, PathBuf::from("proto"));
                assert!(matches!(op, EditOp::Replace { .. }));
            }
            _ => panic!("expected EditProtocol"),
        }
    }

    // The edit-protocol directory defaults to the current directory.
    #[test]
    fn test_edit_protocol_dir_defaults_to_cwd() {
        let cli = Cli::try_parse_from(["arc", "edit-protocol", "delete", "steps[0]"]).unwrap();
        match cli.command {
            Commands::EditProtocol { dir, .. } => assert_eq!(dir, PathBuf::from(".")),
            _ => panic!("expected EditProtocol"),
        }
    }

    // The path grammar: keys, indices, the root — and the refusals.
    #[test]
    fn test_parse_path_grammar() {
        use PathPart::{Index, Key};
        assert_eq!(
            parse_path("steps[2].command").unwrap(),
            vec![Key("steps".into()), Index(2), Key("command".into())]
        );
        assert_eq!(
            parse_path("params.port.default").unwrap(),
            vec![
                Key("params".into()),
                Key("port".into()),
                Key("default".into())
            ]
        );
        assert_eq!(parse_path(".").unwrap(), vec![]);
        // A path may open with an index, for YAML whose root is a sequence.
        assert_eq!(
            parse_path("[0].name").unwrap(),
            vec![Index(0), Key("name".into())]
        );
        assert_eq!(
            parse_path("steps[name=load.raw].command").unwrap(),
            vec![
                Key("steps".into()),
                PathPart::Named("load.raw".into()),
                Key("command".into())
            ]
        );

        for bad in [
            "",
            "steps..command",
            "steps.",
            "steps[x]",
            "steps[0",
            "steps[0]tail",
            "steps[]",
            "steps[name=]",
            "steps[name=load",
        ] {
            let err = parse_path(bad).unwrap_err();
            assert!(
                matches!(err, Error::EditTarget { .. }),
                "{bad:?} must be refused as an edit-target error, got {err}"
            );
        }

        // Each refusal gives its own reason, not one a later check happens
        // to reach.
        for (bad, reason) in [
            ("steps[0", "unclosed `[`"),
            ("steps[name=load", "unclosed `[`"),
            ("steps[0]tail", "after `]`"),
            ("steps..command", "empty path segment"),
            ("steps[name=]", "names no item"),
            ("steps[x]", "not a number"),
        ] {
            let err = parse_path(bad).unwrap_err().to_string();
            assert!(err.contains(reason), "{bad:?}: {err}");
        }
    }

    // Each verb maps field-for-field onto the library's edit value — the CLI
    // adds argument surface, not semantics.
    #[test]
    fn test_ops_map_onto_the_library_edit_values() {
        let steps_cmd = || vec!["steps".into(), 0.into(), "command".into()];
        assert_eq!(
            spec_edit_of(EditOp::Replace {
                path: "steps[0].command".into(),
                value: "v".into()
            })
            .unwrap(),
            SpecEdit::Replace {
                path: steps_cmd(),
                value: "v".into()
            }
        );
        assert_eq!(
            spec_edit_of(EditOp::Rewrite {
                path: "steps[0].command".into(),
                from: "a".into(),
                to: "b".into()
            })
            .unwrap(),
            SpecEdit::RewriteFragment {
                path: steps_cmd(),
                from: "a".into(),
                to: "b".into()
            }
        );
        assert_eq!(
            spec_edit_of(EditOp::Add {
                path: ".".into(),
                key: "engine".into(),
                value: "duckdb".into()
            })
            .unwrap(),
            SpecEdit::Add {
                path: vec![],
                key: "engine".into(),
                value: "duckdb".into()
            }
        );
        assert_eq!(
            spec_edit_of(EditOp::Append {
                path: "steps".into(),
                item: "  - name: x\n".into()
            })
            .unwrap(),
            SpecEdit::Append {
                path: vec!["steps".into()],
                item: "  - name: x\n".into()
            }
        );
        assert_eq!(
            spec_edit_of(EditOp::Delete {
                path: "steps[1]".into()
            })
            .unwrap(),
            SpecEdit::Delete {
                path: vec!["steps".into(), 1.into()]
            }
        );
        assert_eq!(
            spec_edit_of(EditOp::Reorder {
                path: "steps".into(),
                from: "1".into(),
                to: "0".into()
            })
            .unwrap(),
            SpecEdit::Reorder {
                path: vec!["steps".into()],
                from: 1,
                to: 0
            }
        );
        for (to, landing) in [
            ("before=clean", Landing::Before("clean".into())),
            ("after=clean", Landing::After("clean".into())),
        ] {
            assert_eq!(
                spec_edit_of(EditOp::Reorder {
                    path: "steps".into(),
                    from: "name=load".into(),
                    to: to.into()
                })
                .unwrap(),
                SpecEdit::Move {
                    path: vec!["steps".into()],
                    name: "load".into(),
                    to: landing
                }
            );
        }
        // A name with an index, either way round, and an empty name are
        // refused before any file is read.
        for (from, to) in [
            ("name=load", "0"),
            ("1", "before=clean"),
            ("name=", "before=clean"),
            ("name=load", "after="),
            ("load", "0"),
        ] {
            assert!(
                matches!(
                    spec_edit_of(EditOp::Reorder {
                        path: "steps".into(),
                        from: from.into(),
                        to: to.into()
                    }),
                    Err(Error::EditTarget { .. })
                ),
                "{from} {to}"
            );
        }
        assert_eq!(
            spec_edit_of(EditOp::SetPackPin {
                pack_id: "clip-vit-b32".into(),
                rev: "2026-01".into(),
                sha256: "a".repeat(64),
            })
            .unwrap(),
            SpecEdit::SetPackPin {
                pack_id: "clip-vit-b32".into(),
                rev: "2026-01".into(),
                sha256: "a".repeat(64),
            }
        );
        assert_eq!(
            spec_edit_of(EditOp::RemovePackPin {
                pack_id: "clip-vit-b32".into(),
            })
            .unwrap(),
            SpecEdit::RemovePackPin {
                pack_id: "clip-vit-b32".into(),
            }
        );
    }

    // create-protocol writes a loadable spec through the gate, derives the
    // name from the directory, and refuses a second create.
    #[test]
    fn test_create_protocol_writes_once_through_the_gate() {
        let base = tempfile::tempdir().unwrap();
        let history = LocalHistory::at_root(base.path().join("history"));
        let dir = base.path().join("notes");
        create_protocol(&dir, None, None, None, &history).unwrap();

        let m = Manifest::load(&dir).unwrap();
        assert_eq!(m.name, "notes");
        assert!(m.top_level_steps().is_empty());

        // No --db: the file carries no db line, and the database is <name>.duckdb in
        // arc's data folder rather than beside the manifest.
        let text = fs::read_to_string(dir.join("arcform.yaml")).unwrap();
        assert!(
            !text.lines().any(|l| l.starts_with("db")),
            "no db line without --db:\n{text}"
        );
        let db = m.db_path(&dir).unwrap();
        assert!(
            !db.starts_with(dir.canonicalize().unwrap()),
            "{}",
            db.display()
        );
        assert!(db.ends_with("notes.duckdb"), "{}", db.display());

        let err = create_protocol(&dir, None, None, None, &history).unwrap_err();
        assert!(
            err.to_string().contains("already exists"),
            "an existing spec must be refused, never overwritten: {err}"
        );
    }

    // --name / --engine / --db override the derived defaults.
    #[test]
    fn test_create_protocol_applies_overrides() {
        let base = tempfile::tempdir().unwrap();
        let dir = base.path().join("anything");
        create_protocol(
            &dir,
            Some("tides".to_string()),
            Some("sqlite3".to_string()),
            Some("state/tides.db".to_string()),
            &LocalHistory::at_root(base.path().join("history")),
        )
        .unwrap();

        let m = Manifest::load(&dir).unwrap();
        assert_eq!(m.name, "tides");
        assert_eq!(m.engine, "sqlite3");
        assert_eq!(m.db.as_deref(), Some("state/tides.db"));
        let text = fs::read_to_string(dir.join("arcform.yaml")).unwrap();
        assert!(
            text.lines().any(|l| l == "db: state/tides.db"),
            "--db writes the line:\n{text}"
        );
    }

    // A directory with no usable file name needs --name.
    #[test]
    fn test_create_protocol_requires_a_derivable_name() {
        let base = tempfile::tempdir().unwrap();
        let history = LocalHistory::at_root(base.path().join("history"));
        let err = create_protocol(Path::new("."), None, None, None, &history).unwrap_err();
        assert!(err.to_string().contains("--name"), "{err}");
    }

    // edit-protocol refuses when there is no spec to edit.
    #[test]
    fn test_edit_protocol_requires_a_spec() {
        let base = tempfile::tempdir().unwrap();
        let err = edit_protocol(
            base.path(),
            EditOp::Delete {
                path: "steps[0]".into(),
            },
            &LocalHistory::at_root(base.path().join("history")),
        )
        .unwrap_err();
        assert!(matches!(err, Error::ManifestNotFound), "{err}");
    }

    // `arc history list` / `show <id>` / `restore <id>` parse, with the
    // directory defaulting to the cwd and no file unless `--file` names one.
    #[test]
    fn test_history_subcommands_parse() {
        let cli = Cli::try_parse_from(["arc", "history", "list"]).unwrap();
        match cli.command {
            Commands::History {
                cmd: HistoryCmd::List { dir, file, .. },
            } => {
                assert_eq!(dir, PathBuf::from("."));
                assert_eq!(file, None);
            }
            _ => panic!("expected History/List"),
        }

        let cli =
            Cli::try_parse_from(["arc", "history", "list", "--file", "charts/a.yaml"]).unwrap();
        match cli.command {
            Commands::History {
                cmd: HistoryCmd::List { file, .. },
            } => assert_eq!(file, Some(PathBuf::from("charts/a.yaml"))),
            _ => panic!("expected History/List"),
        }

        let cli = Cli::try_parse_from([
            "arc",
            "history",
            "show",
            "1700000000000-000-save",
            "--file",
            "charts/a.yaml",
        ])
        .unwrap();
        match cli.command {
            Commands::History {
                cmd: HistoryCmd::Show { id, file, .. },
            } => {
                assert_eq!(id, "1700000000000-000-save");
                assert_eq!(file, Some(PathBuf::from("charts/a.yaml")));
            }
            _ => panic!("expected History/Show"),
        }

        let cli = Cli::try_parse_from([
            "arc",
            "history",
            "restore",
            "1700000000000-000-save",
            "--dir",
            "notes",
        ])
        .unwrap();
        match cli.command {
            Commands::History {
                cmd: HistoryCmd::Restore { id, dir, file },
            } => {
                assert_eq!(id, "1700000000000-000-save");
                assert_eq!(dir, PathBuf::from("notes"));
                assert_eq!(file, None);
            }
            _ => panic!("expected History/Restore"),
        }

        let cli = Cli::try_parse_from([
            "arc",
            "history",
            "restore",
            "1700000000000-000-save",
            "--file",
            "charts/a.yaml",
        ])
        .unwrap();
        match cli.command {
            Commands::History {
                cmd: HistoryCmd::Restore { file, .. },
            } => assert_eq!(file, Some(PathBuf::from("charts/a.yaml"))),
            _ => panic!("expected History/Restore"),
        }
    }

    // The numbers a user reads in `arc history --help` must be the numbers
    // the store enforces. This fails when the policy constants move without
    // the stated policy moving with them.
    #[test]
    fn test_the_stated_policy_matches_the_enforced_policy() {
        use clap::CommandFactory;
        let cmd = Cli::command();
        let about = cmd
            .find_subcommand("history")
            .expect("history subcommand exists")
            .get_long_about()
            .expect("history carries a long about")
            .to_string();
        assert!(
            about.contains(&format!("{} snapshots", crate::spec::HISTORY_MAX_ENTRIES)),
            "the stated bound drifted from HISTORY_MAX_ENTRIES:
{about}"
        );
        assert!(
            about.contains(&format!(
                "{} seconds",
                crate::spec::HISTORY_MERGE_WINDOW.as_secs()
            )),
            "the stated merge window drifted from HISTORY_MERGE_WINDOW:
{about}"
        );
    }

    // The CLI surface end to end: create records the first save, an edit
    // checkpoints the state it replaces, list prints the policy beside the
    // entries, show hands back exact bytes, restore rolls back and reports.
    /// A writer that refuses the line `arc history list` writes about the log,
    /// and takes every other.
    struct RefusesTheVersionLine(Vec<u8>);

    impl std::io::Write for RefusesTheVersionLine {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            if buf.starts_with(b"versions: ") {
                return Err(std::io::Error::other("the log line is refused"));
            }
            self.0.extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    // The line saying where the folder's log is fails the listing when it
    // cannot be written, as every other line of the listing does.
    #[test]
    fn a_log_line_the_listing_cannot_write_fails_the_listing() {
        let base = tempfile::tempdir().unwrap();
        let history = LocalHistory::at_root(base.path().join("history"));
        let dir = base.path().join("notes");
        create_protocol(&dir, None, None, None, &history).unwrap();

        let mut out = RefusesTheVersionLine(Vec::new());
        let refused = history_list(&dir, None, &history, &mut out);
        let written = String::from_utf8(out.0).unwrap();
        assert!(written.contains("policy: "), "{written}");
        assert!(
            refused.is_err(),
            "the refused line went unreported:\n{written}"
        );
    }

    // The human listing without `--file` carries each recorded entry, so a
    // listing that read no entries would fail here.
    #[test]
    fn the_human_listing_without_a_file_names_every_recorded_entry() {
        let base = tempfile::tempdir().unwrap();
        let history = LocalHistory::at_root(base.path().join("history"));
        let dir = base.path().join("notes");
        create_protocol(&dir, None, None, None, &history).unwrap();
        edit_protocol(
            &dir,
            EditOp::Replace {
                path: "name".into(),
                value: "renamed".into(),
            },
            &history,
        )
        .unwrap();
        let entries = history.entries(&dir).unwrap();
        assert!(!entries.is_empty());

        let mut listed = Vec::new();
        history_list(&dir, None, &history, &mut listed).unwrap();
        let listed = String::from_utf8(listed).unwrap();
        for entry in &entries {
            assert!(
                listed.contains(&entry.id),
                "{} missing:\n{listed}",
                entry.id
            );
        }
        assert!(
            listed.contains(&format!("({} recorded state(s)", entries.len())),
            "{listed}"
        );
    }

    #[test]
    fn test_history_cli_round_trip() {
        let base = tempfile::tempdir().unwrap();
        let history = LocalHistory::at_root(base.path().join("history"));
        let dir = base.path().join("notes");
        create_protocol(&dir, None, None, None, &history).unwrap();
        let created = fs::read_to_string(dir.join("arcform.yaml")).unwrap();

        edit_protocol(
            &dir,
            EditOp::Replace {
                path: "name".into(),
                value: "renamed".into(),
            },
            &history,
        )
        .unwrap();
        let edited = fs::read_to_string(dir.join("arcform.yaml")).unwrap();
        assert_ne!(created, edited);

        let mut listed = Vec::new();
        history_list(&dir, None, &history, &mut listed).unwrap();
        let listed = String::from_utf8(listed).unwrap();
        assert!(listed.contains("save"), "{listed}");
        assert!(
            listed.contains("policy:"),
            "the policy prints under the listing: {listed}"
        );

        // The pre-edit state is recorded; show returns its exact bytes.
        let entries = history.entries(&dir).unwrap();
        let pre_edit = entries
            .iter()
            .find(|e| history.read(&dir, &e.id).unwrap() == created)
            .expect("the created state is recorded");
        let mut shown = Vec::new();
        history_show(&dir, None, &pre_edit.id, &history, &mut shown).unwrap();
        assert_eq!(String::from_utf8(shown).unwrap(), created);

        // Restore rolls the file back and says so.
        let mut out = Vec::new();
        history_restore(&dir, None, &pre_edit.id.clone(), &history, &mut out).unwrap();
        let out = String::from_utf8(out).unwrap();
        assert!(out.contains("restored"), "{out}");
        assert_eq!(
            fs::read_to_string(dir.join("arcform.yaml")).unwrap(),
            created
        );

        // An unknown id is refused by name.
        let mut sink = Vec::new();
        let err = history_restore(&dir, None, "not-an-id", &history, &mut sink).unwrap_err();
        assert!(matches!(err, Error::HistoryEntryNotFound { .. }), "{err}");
    }

    #[test]
    fn history_show_text_reads_spec_and_file_and_refuses_outside_paths() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("proto");
        let history = LocalHistory::at_root(tmp.path().join("history"));
        create_protocol(&dir, Some("demo".into()), None, None, &history).unwrap();
        let spec_entries = history.entries(&dir).unwrap();
        let spec_id = &spec_entries[0].id;
        assert_eq!(
            history_show_text(&dir, None, spec_id, &history).unwrap(),
            fs::read_to_string(dir.join("arcform.yaml")).unwrap()
        );

        let chart = dir.join("charts").join("c.yaml");
        fs::create_dir_all(chart.parent().unwrap()).unwrap();
        let chart_id = history
            .record_save_for_file(&chart, "mark: lineY\n")
            .unwrap()
            .expect("recorded")
            .id;
        assert_eq!(
            history_show_text(&dir, Some(Path::new("charts/c.yaml")), &chart_id, &history).unwrap(),
            "mark: lineY\n"
        );

        let err = history_show_text(&dir, Some(Path::new("../escape.yaml")), &chart_id, &history)
            .unwrap_err();
        assert!(
            err.to_string().contains("outside the Protocol folder"),
            "{err}"
        );
    }

    // module documentation contains the four vocabulary anchors.
    #[test]
    fn test_registry_module_doc_contains_anchors() {
        let body = include_str!("registry/mod.rs");
        let lower = body.to_lowercase();
        for anchor in ["asset", "two-tier", "transport", "sister work"] {
            assert!(
                lower.contains(anchor),
                "registry/mod.rs doc should mention '{anchor}'"
            );
        }
    }

    // ------------------------------------------------------ arc operation

    /// A writer whose every write fails, standing in for a closed pipe or a
    /// full disk on stdout.
    struct FailingWriter;

    impl Write for FailingWriter {
        fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
            Err(std::io::Error::other("stdout is closed"))
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    // A listing that could not be written is an error, not an empty success:
    // an agent reading a truncated list must be told it is truncated.
    #[test]
    fn operation_list_reports_a_failed_write_in_both_forms() {
        for json in [false, true] {
            let err = operation_list(json, &mut FailingWriter).unwrap_err();
            assert!(
                err.to_string().contains("stdout is closed"),
                "json={json}: {err}"
            );
        }
    }

    #[test]
    fn operation_describe_carries_title_sentence_and_aliases() {
        let mut out = Vec::new();
        operation_describe("fill-nulls", &mut out).expect("describe succeeds");
        let described: serde_json::Value = serde_json::from_slice(&out).expect("JSON");
        assert_eq!(described["title"], "Fill in missing values");
        assert_eq!(described["kind"], "operation");
        assert!(
            described["sentence"]
                .as_str()
                .is_some_and(|s| s.ends_with('.')),
            "{described}"
        );
        let aliases = described["aliases"].as_array().expect("aliases is a list");
        assert!(
            aliases.contains(&serde_json::json!({ "word": "fill_null", "source": "Polars" })),
            "{described}"
        );
        // A word whose tool goes unnamed has no `source` key at all.
        assert!(
            aliases
                .iter()
                .all(|a| a.get("source").is_none_or(serde_json::Value::is_string)),
            "{described}"
        );
    }

    #[test]
    fn operation_list_json_carries_the_title() {
        let mut out = Vec::new();
        operation_list(true, &mut out).expect("list succeeds");
        let listed: serde_json::Value = serde_json::from_slice(&out).expect("JSON");
        let fill = listed
            .as_array()
            .expect("an array")
            .iter()
            .find(|e| e["long_name"] == "fill-nulls")
            .expect("fill-nulls is listed");
        assert_eq!(fill["title"], "Fill in missing values");
        assert_eq!(fill["stage"], "shape");
        assert_eq!(fill["kind"], "operation");

        let entries = listed.as_array().expect("an array");
        let export = entries
            .iter()
            .find(|e| e["long_name"] == "parquet_export")
            .expect("parquet_export is listed");
        assert_eq!(export["kind"], "operator");
        assert_eq!(export["stage"], "publish");
        assert_eq!(export["title"], "Export to Parquet");

        for internal in ["html_link_discover", "ducklake_write", "lake_descriptor"] {
            assert!(
                entries.iter().all(|e| e["long_name"] != internal),
                "internal operator `{internal}` must not appear in operation list"
            );
        }
        let operator_count = entries.iter().filter(|e| e["kind"] == "operator").count();
        assert_eq!(
            operator_count,
            crate::operator::explorer_facing_names().len()
        );
    }

    #[test]
    fn operation_search_names_how_each_hit_matched() {
        let mut out = Vec::new();
        operation_search("keep only", true, &mut out).expect("search succeeds");
        let hits: serde_json::Value = serde_json::from_slice(&out).expect("JSON");
        let hits = hits.as_array().expect("an array");
        assert!(
            hits.contains(&serde_json::json!({
                "long_name": "filter-rows",
                "kind": "operation",
                "title": "Filter rows",
                "tier": 3,
                "matched": "alias",
                "word": "Keep Only",
            })),
            "{hits:?}"
        );
        // A title, long-name or sentence match carries no word and no source.
        let mut out = Vec::new();
        operation_search("fill-nulls", true, &mut out).expect("search succeeds");
        let hits: serde_json::Value = serde_json::from_slice(&out).expect("JSON");
        assert_eq!(
            hits[0],
            serde_json::json!({
                "long_name": "fill-nulls",
                "kind": "operation",
                "title": "Fill in missing values",
                "tier": 1,
                "matched": "long_name",
            })
        );
        // An operator hit carries `"kind": "operator"`.
        let mut out = Vec::new();
        operation_search("parquet export", true, &mut out).expect("search succeeds");
        let hits: serde_json::Value = serde_json::from_slice(&out).expect("JSON");
        assert_eq!(
            hits[0],
            serde_json::json!({
                "long_name": "parquet_export",
                "kind": "operator",
                "title": "Export to Parquet",
                "tier": 1,
                "matched": "long_name",
            })
        );
    }

    #[test]
    fn operation_search_json_carries_an_aliases_source() {
        let mut out = Vec::new();
        operation_search("fill_null", true, &mut out).expect("search succeeds");
        let hits: serde_json::Value = serde_json::from_slice(&out).expect("JSON");
        assert_eq!(
            hits[0],
            serde_json::json!({
                "long_name": "fill-nulls",
                "kind": "operation",
                "title": "Fill in missing values",
                "tier": 3,
                "matched": "alias",
                "word": "fill_null",
                "source": "Polars",
            })
        );
    }

    #[test]
    fn operation_search_text_reads_as_the_palette() {
        let mut out = Vec::new();
        operation_search("fill_null", false, &mut out).expect("search succeeds");
        let text = String::from_utf8(out).unwrap();
        assert_eq!(
            text.lines().next(),
            Some("Fill in missing values  fill_null in Polars"),
            "{text}"
        );
        let mut out = Vec::new();
        operation_search("keep only", false, &mut out).expect("search succeeds");
        let text = String::from_utf8(out).unwrap();
        assert!(
            text.lines()
                .any(|l| l == "Filter rows  also known as \u{201c}Keep Only\u{201d}"),
            "{text}"
        );
    }

    #[test]
    fn operation_search_with_no_hit_prints_nothing_and_succeeds() {
        for json in [false, true] {
            let mut out = Vec::new();
            operation_search("zzzzqqqq", json, &mut out).expect("search succeeds");
            let text = String::from_utf8(out).unwrap();
            if json {
                assert_eq!(text.trim(), "[]");
            } else {
                assert!(text.is_empty(), "{text}");
            }
        }
    }

    #[test]
    fn operation_search_reports_a_failed_write_in_both_forms() {
        for json in [false, true] {
            let err = operation_search("filter", json, &mut FailingWriter).unwrap_err();
            assert!(
                err.to_string().contains("stdout is closed"),
                "json={json}: {err}"
            );
        }
    }

    #[test]
    fn operation_describe_carries_the_stage() {
        for (long_name, stage) in [
            ("read-file", "connect"),
            ("fill-nulls", "shape"),
            ("join-tables", "model"),
        ] {
            let mut out = Vec::new();
            operation_describe(long_name, &mut out).expect("describe succeeds");
            let described: serde_json::Value = serde_json::from_slice(&out).expect("JSON");
            assert_eq!(described["stage"], stage, "{described}");
        }
    }

    #[test]
    fn operation_describe_reports_a_failed_write() {
        let err = operation_describe("filter-rows", &mut FailingWriter).unwrap_err();
        assert!(err.to_string().contains("stdout is closed"), "{err}");
    }

    #[test]
    fn operation_describe_operator_carries_metadata_and_with_schema() {
        let mut out = Vec::new();
        operation_describe("parquet_export", &mut out).expect("describe succeeds");
        let described: serde_json::Value = serde_json::from_slice(&out).expect("JSON");
        assert_eq!(described["kind"], "operator");
        assert_eq!(described["stage"], "publish");
        assert_eq!(described["version"], "1");
        assert!(described["with_schema"]["properties"]["input"].is_object());
        assert!(described["with_schema"]["properties"]["dest"].is_object());
        assert!(described["parameters"]["properties"].get("input").is_none());
        assert!(described["parameters"]["properties"].get("dest").is_none());
        assert_eq!(described["title"], "Export to Parquet");
        assert!(described["sentence"].is_string());
        assert!(described["aliases"].is_array());
    }

    #[test]
    fn operator_check_succeeds_on_valid_with_and_fails_with_faults_on_invalid() {
        let mut out = Vec::new();
        dispatch_operator(
            OperatorCmd::Check {
                operator: "parquet_export@1".to_string(),
                with: r#"{"input":"orders","dest":"build/orders.parquet"}"#.to_string(),
                json: true,
            },
            &mut out,
        )
        .expect("valid check succeeds");
        let got: serde_json::Value = serde_json::from_slice(&out).expect("JSON");
        assert_eq!(got["valid"], true);
        assert_eq!(got["faults"], serde_json::json!([]));
        assert_eq!(
            got["assets"],
            serde_json::json!({
                "reads": [{ "name": "orders", "kind": "table" }],
                "produces": [{ "name": "build/orders.parquet", "kind": "file" }],
            })
        );

        let mut text_out = Vec::new();
        dispatch_operator(
            OperatorCmd::Check {
                operator: "parquet_export@1".to_string(),
                with: r#"{"input":"orders","dest":"build/orders.parquet"}"#.to_string(),
                json: false,
            },
            &mut text_out,
        )
        .expect("valid text check succeeds");
        let text = String::from_utf8(text_out).unwrap();
        assert!(text.contains("ok: parquet_export@1"), "{text}");
        assert!(text.contains("orders (table)"), "{text}");
        assert!(text.contains("build/orders.parquet (file)"), "{text}");

        let mut bad_out = Vec::new();
        let err = dispatch_operator(
            OperatorCmd::Check {
                operator: "parquet_export@1".to_string(),
                with: r#"{"input":"orders"}"#.to_string(),
                json: true,
            },
            &mut bad_out,
        )
        .unwrap_err();
        assert!(matches!(err, Error::ManifestValidation(_)), "{err:?}");
        let bad: serde_json::Value = serde_json::from_slice(&bad_out).expect("fault JSON");
        assert_eq!(bad["valid"], false);
        assert_eq!(bad["faults"][0]["path"], "with.dest");
        assert!(bad["assets"].is_null());

        let mut unsat_out = Vec::new();
        let err = dispatch_operator(
            OperatorCmd::Check {
                operator: "parquet_export@99".to_string(),
                with: "{}".to_string(),
                json: true,
            },
            &mut unsat_out,
        )
        .unwrap_err();
        assert!(matches!(err, Error::ManifestValidation(_)), "{err:?}");
        assert!(unsat_out.is_empty());
    }

    #[test]
    fn operator_describe_lists_every_operator_the_build_holds() {
        let mut out = Vec::new();
        dispatch_operator(OperatorCmd::Describe { operator: None }, &mut out)
            .expect("listing succeeds");
        let listed: serde_json::Value = serde_json::from_slice(&out).expect("JSON");
        assert_eq!(
            listed,
            serde_json::json!({ "operators": crate::operator::catalog_names() })
        );
        assert!(
            listed["operators"]
                .as_array()
                .is_some_and(|ops| ops.iter().any(|op| op == "http_fetch")),
            "{listed}"
        );
    }

    #[test]
    fn operator_describe_prints_an_operators_with_schema() {
        let mut out = Vec::new();
        dispatch_operator(
            OperatorCmd::Describe {
                operator: Some("http_fetch".to_string()),
            },
            &mut out,
        )
        .expect("describe succeeds");
        let schema: serde_json::Value = serde_json::from_slice(&out).expect("JSON");
        assert_eq!(
            Some(schema.clone()),
            crate::operator::with_schema("http_fetch")
        );
        assert_eq!(schema["type"], "object", "{schema}");
    }

    #[test]
    fn operator_describe_refuses_an_unknown_operator_writing_nothing() {
        let mut out = Vec::new();
        let err = dispatch_operator(
            OperatorCmd::Describe {
                operator: Some("no_such_operator".to_string()),
            },
            &mut out,
        )
        .unwrap_err();
        assert!(
            err.to_string()
                .contains("no operator called `no_such_operator`"),
            "{err}"
        );
        assert!(out.is_empty());
    }

    #[test]
    fn operator_update_cli_refuses_conflicting_description_flags() {
        let parsed = Cli::try_parse_from([
            "arc",
            "operator",
            "update",
            "--step",
            "export",
            "--with",
            r#"{"input":"orders","dest":"build/orders.parquet"}"#,
            "--description",
            "why",
            "--clear-description",
        ]);
        assert!(
            parsed.is_err(),
            "passing both --description and --clear-description must be refused by CLI parser"
        );

        let mut out = Vec::new();
        let err = dispatch_operator(
            OperatorCmd::Update {
                step: "export".to_string(),
                with: r#"{"input":"orders","dest":"build/orders.parquet"}"#.to_string(),
                description: Some("why".to_string()),
                clear_description: true,
                dir: PathBuf::from("."),
            },
            &mut out,
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("--description")
                && err.to_string().contains("--clear-description"),
            "{err}"
        );
        assert!(out.is_empty());

        // Leading-hyphen values on `--with` and `--description` must be accepted
        // (kills `allow_hyphen_values` mutations).
        let hyphen = Cli::try_parse_from([
            "arc",
            "operator",
            "update",
            "--step",
            "export",
            "--with",
            "-1",
            "--description",
            "- tuned neighbours",
        ])
        .expect("allow_hyphen_values accepts leading-hyphen --with and --description");
        match hyphen.command {
            Commands::Operator {
                cmd:
                    OperatorCmd::Update {
                        step,
                        with,
                        description,
                        clear_description,
                        ..
                    },
            } => {
                assert_eq!(step, "export");
                assert_eq!(with, "-1");
                assert_eq!(description.as_deref(), Some("- tuned neighbours"));
                assert!(!clear_description);
            }
            _ => panic!("expected OperatorCmd::Update"),
        }
    }

    #[test]
    fn sql_recognise_reports_a_failed_write() {
        let cmd = SqlCmd::Recognise {
            sql: "SELECT * FROM orders WHERE amount > 100".to_string(),
        };
        let err = dispatch_sql(cmd, &mut FailingWriter).unwrap_err();
        assert!(err.to_string().contains("stdout is closed"), "{err}");
    }

    #[test]
    fn sql_query_reports_a_failed_write() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("arcform.yaml"),
            "name: p\nengine: duckdb\ndb: data.duckdb\nsteps: []\nassets: {}\n",
        )
        .unwrap();
        crate::scratch_duckdb::open(&dir.path().join("data.duckdb")).unwrap();
        let cmd = SqlCmd::Query {
            sql: "SELECT 1".to_string(),
            dir: dir.path().to_path_buf(),
            limit: 100,
            target: None,
        };
        let err = dispatch_sql(cmd, &mut FailingWriter).unwrap_err();
        assert!(err.to_string().contains("stdout is closed"), "{err}");
    }

    #[test]
    fn table_describe_reports_a_failed_write() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("arcform.yaml"),
            "name: p\nengine: duckdb\ndb: data.duckdb\nsteps: []\nassets: {}\n",
        )
        .unwrap();
        crate::scratch_duckdb::open(&dir.path().join("data.duckdb"))
            .unwrap()
            .execute_batch("CREATE TABLE t AS SELECT 1 AS i")
            .unwrap();
        let cmd = TableCmd::Describe {
            table: "t".to_string(),
            dir: dir.path().to_path_buf(),
            target: None,
        };
        let err = dispatch_table(cmd, &mut FailingWriter).unwrap_err();
        assert!(err.to_string().contains("stdout is closed"), "{err}");
    }

    #[test]
    fn operation_record_reports_a_failed_write() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("shop");
        std::fs::create_dir_all(dir.join("models")).unwrap();
        std::fs::write(
            dir.join("arcform.yaml"),
            "name: shop\nsteps:\n  - name: orders\n    sql: models/orders.sql\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("models/orders.sql"),
            "CREATE TABLE orders AS SELECT 1 AS amount;\n",
        )
        .unwrap();
        let arguments = operation_arguments(&["where=amount > 0".to_string()]).unwrap();
        let history = LocalHistory::at_root(root.path().join("history"));
        let request = crate::record::OperationRequest {
            long_name: "filter-rows",
            on: Some("orders"),
            reads: &serde_json::Map::new(),
            name: "big",
            arguments: &arguments,
            description: None,
            stage: None,
            group: None,
            tags: &[],
            secrets: &[],
        };
        let err =
            operation_record(&dir, &request, &history, false, &mut FailingWriter).unwrap_err();
        assert!(err.to_string().contains("stdout is closed"), "{err}");
    }

    #[test]
    fn sql_record_reports_a_failed_write_for_each_kind_of_recording() {
        for sql in [
            "SELECT * FROM orders WHERE amount > 0",
            "SELECT amount FROM orders",
        ] {
            let root = tempfile::tempdir().unwrap();
            let dir = root.path().join("shop");
            std::fs::create_dir_all(dir.join("models")).unwrap();
            std::fs::write(
                dir.join("arcform.yaml"),
                "name: shop\nsteps:\n  - name: orders\n    sql: models/orders.sql\n",
            )
            .unwrap();
            std::fs::write(
                dir.join("models/orders.sql"),
                "CREATE TABLE orders AS SELECT 1 AS amount;\n",
            )
            .unwrap();
            let history = LocalHistory::at_root(root.path().join("history"));
            let request = crate::record::SqlRequest {
                sql,
                name: "big",
                description: None,
                stage: None,
                group: None,
                tags: &[],
            };
            let err = sql_record(&dir, &request, &history, &mut FailingWriter).unwrap_err();
            assert!(err.to_string().contains("stdout is closed"), "{sql}: {err}");
        }
    }

    #[test]
    fn operation_arguments_split_each_at_its_first_equals_sign() {
        let arguments =
            operation_arguments(&["where=region = 'north'".to_string(), "label=".to_string()])
                .unwrap();
        assert_eq!(
            serde_json::Value::Object(arguments),
            serde_json::json!({ "where": "region = 'north'", "label": "" })
        );
    }

    #[test]
    fn operation_arguments_refuse_an_entry_without_a_value_and_a_repeated_key() {
        let err = operation_arguments(&["where".to_string()]).unwrap_err();
        assert!(
            err.to_string().contains("`--arg where` must be KEY=VALUE"),
            "{err}"
        );
        let err = operation_arguments(&["where=a > 1".to_string(), "where=b > 1".to_string()])
            .unwrap_err();
        assert!(
            err.to_string()
                .contains("`--arg where` is given more than once"),
            "{err}"
        );
    }

    #[test]
    fn protocol_read_reports_a_failed_write_in_both_forms() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("arcform.yaml"),
            "name: p\nengine: duckdb\nsteps: []\n",
        )
        .unwrap();
        for json in [false, true] {
            let err = protocol_read(dir.path(), json, &mut FailingWriter).unwrap_err();
            assert!(
                err.to_string().contains("stdout is closed"),
                "json={json}: {err}"
            );
        }
    }

    // A step on a connection says so, and the Protocol's connections are listed by name,
    // type and access.
    #[test]
    fn protocol_reading_summary_names_connections() {
        use crate::connection::{ConnectionDescriptor, ConnectionType};
        use crate::protocol_reading::{Declared, ProtocolReading, StepKind, StepReading};

        let descriptor = |name: &str, r#type, read_only| ConnectionDescriptor {
            name: name.to_string(),
            r#type,
            read_only,
            host: None,
            port: None,
            database: None,
            schema: None,
            path: None,
            options: Default::default(),
        };
        let reading = ProtocolReading {
            name: "shop".to_string(),
            steps: vec![StepReading {
                name: "recent".to_string(),
                kind: StepKind::Sql,
                operator: None,
                statements: Vec::new(),
                reads: vec!["app_db.orders".to_string()],
                creates: vec!["recent".to_string()],
                changes: Vec::new(),
                sources: Vec::new(),
                depends_on: Declared::Absent,
                produces: Declared::Absent,
                connection: Some("app_db".to_string()),
                stage: None,
                stage_authored: false,
                group: None,
                tags: Vec::new(),
            }],
            assets: Vec::new(),
            warnings: Vec::new(),
            connections: vec![
                descriptor("app_db", ConnectionType::Postgres, true),
                descriptor("crm", ConnectionType::Sqlite, false),
            ],
        };
        assert_eq!(
            format_protocol_reading_summary(&reading),
            "protocol: shop\nsteps (1):\n  \
             recent [sql]: on app_db; reads app_db.orders; creates recent\n\
             connections (2):\n  app_db (postgres, read-only)\n  crm (sqlite, read-write)\n"
        );
    }

    #[test]
    fn write_protocol_reading_summary_renders_all_step_kinds_assets_and_warnings() {
        use crate::protocol_reading::{
            AssetReading, Declared, OperatorRef, ProtocolReading, StatementReading, StepKind,
            StepReading,
        };

        let empty = ProtocolReading {
            name: "empty".to_string(),
            steps: Vec::new(),
            assets: Vec::new(),
            warnings: Vec::new(),
            connections: Vec::new(),
        };
        assert_eq!(
            format_protocol_reading_summary(&empty),
            "protocol: empty\nsteps (0):\n"
        );

        let stmt = |index: usize| StatementReading {
            index,
            line: index,
            byte_range: None,
            reads: Vec::new(),
            creates: Vec::new(),
            changes: Vec::new(),
            internal: Vec::new(),
            read_by: "sqlparser".to_string(),
            unread: None,
        };
        let full = ProtocolReading {
            name: "shop".to_string(),
            steps: vec![
                StepReading {
                    name: "init".to_string(),
                    kind: StepKind::Hook,
                    operator: None,
                    statements: Vec::new(),
                    reads: Vec::new(),
                    creates: Vec::new(),
                    changes: Vec::new(),
                    sources: Vec::new(),
                    depends_on: Declared::Absent,
                    produces: Declared::Absent,
                    connection: None,
                    stage: None,
                    stage_authored: false,
                    group: None,
                    tags: Vec::new(),
                },
                StepReading {
                    name: "load".to_string(),
                    kind: StepKind::Sql,
                    operator: None,
                    statements: vec![stmt(1), stmt(2)],
                    reads: vec!["raw_orders".to_string()],
                    creates: vec!["orders".to_string()],
                    changes: Vec::new(),
                    sources: Vec::new(),
                    depends_on: Declared::Absent,
                    produces: Declared::Absent,
                    connection: None,
                    stage: None,
                    stage_authored: false,
                    group: None,
                    tags: Vec::new(),
                },
                StepReading {
                    name: "patch".to_string(),
                    kind: StepKind::Sql,
                    operator: None,
                    statements: vec![stmt(1)],
                    reads: Vec::new(),
                    creates: Vec::new(),
                    changes: vec!["orders".to_string()],
                    sources: Vec::new(),
                    depends_on: Declared::Names(vec![
                        "raw_orders".to_string(),
                        "items".to_string(),
                    ]),
                    produces: Declared::Empty,
                    connection: None,
                    stage: None,
                    stage_authored: false,
                    group: None,
                    tags: Vec::new(),
                },
                StepReading {
                    name: "export".to_string(),
                    kind: StepKind::Op,
                    operator: Some(OperatorRef {
                        name: "parquet_export".to_string(),
                        version: "1.0.0".to_string(),
                        known: true,
                    }),
                    statements: Vec::new(),
                    reads: vec!["orders".to_string()],
                    creates: vec!["orders.parquet".to_string()],
                    changes: Vec::new(),
                    sources: Vec::new(),
                    depends_on: Declared::Absent,
                    produces: Declared::Names(vec!["orders.parquet".to_string()]),
                    connection: None,
                    stage: None,
                    stage_authored: false,
                    group: None,
                    tags: Vec::new(),
                },
                StepReading {
                    name: "note".to_string(),
                    kind: StepKind::Command,
                    operator: None,
                    statements: Vec::new(),
                    reads: Vec::new(),
                    creates: Vec::new(),
                    changes: Vec::new(),
                    sources: Vec::new(),
                    depends_on: Declared::Empty,
                    produces: Declared::Absent,
                    connection: None,
                    stage: None,
                    stage_authored: false,
                    group: None,
                    tags: Vec::new(),
                },
                StepReading {
                    name: "verify".to_string(),
                    kind: StepKind::Check,
                    operator: None,
                    statements: vec![stmt(1)],
                    reads: vec!["orders".to_string()],
                    creates: Vec::new(),
                    changes: Vec::new(),
                    sources: Vec::new(),
                    depends_on: Declared::Absent,
                    produces: Declared::Absent,
                    connection: None,
                    stage: None,
                    stage_authored: false,
                    group: None,
                    tags: Vec::new(),
                },
                StepReading {
                    name: "count".to_string(),
                    kind: StepKind::Measure,
                    operator: None,
                    statements: vec![stmt(1)],
                    reads: vec!["orders".to_string()],
                    creates: Vec::new(),
                    changes: Vec::new(),
                    sources: Vec::new(),
                    depends_on: Declared::Absent,
                    produces: Declared::Absent,
                    connection: None,
                    stage: None,
                    stage_authored: false,
                    group: None,
                    tags: Vec::new(),
                },
            ],
            assets: vec![
                AssetReading {
                    name: "orders".to_string(),
                    kind: "table".to_string(),
                    created_by: vec!["load".to_string()],
                    changed_by: vec!["patch".to_string()],
                },
                AssetReading {
                    name: "raw_orders".to_string(),
                    kind: "source".to_string(),
                    created_by: Vec::new(),
                    changed_by: Vec::new(),
                },
            ],
            warnings: vec!["step 'load': unread statement".to_string()],
            connections: Vec::new(),
        };
        assert_eq!(
            format_protocol_reading_summary(&full),
            "\
protocol: shop
steps (7):
  init [hook]
  load [sql]: 2 statements; reads raw_orders; creates orders
  patch [sql]: 1 statement; changes orders; depends_on raw_orders, items; produces []
  export [op]: parquet_export@1.0.0; reads orders; creates orders.parquet; produces orders.parquet
  note [command]: depends_on []
  verify [check]: 1 statement; reads orders
  count [measure]: 1 statement; reads orders
assets (2):
  orders (table): created by load; changed by patch
  raw_orders (source)
warning: step 'load': unread statement
"
        );
    }

    #[test]
    fn run_cli_flags_resolve_overrides_before_chdir_and_db_override_shares_state_db() {
        use crate::state::StateBackend;
        use clap::Parser;

        let cli = Cli::try_parse_from([
            "arc",
            "run",
            "--dir",
            "sub/proto",
            "--input",
            "raw=data/raw.csv",
            "--input",
            "parts=data/parts",
            "--no-publish",
            "--no-notify",
            "--source-dir",
            "src_proto",
            "--db",
            "tmp/isolated.duckdb",
            "--secrets-stdin",
            "--forwarded-secret",
            "MY_API_KEY",
            "--forwarded-secret=SECOND_VAL",
        ])
        .unwrap();

        let Commands::Run {
            dir,
            inputs,
            no_publish,
            no_notify,
            source_dir,
            db,
            secrets_stdin,
            forwarded_secrets,
            ..
        } = cli.command
        else {
            panic!("expected Commands::Run");
        };
        assert_eq!(dir, PathBuf::from("sub/proto"));
        assert!(no_publish);
        assert!(no_notify);
        assert!(secrets_stdin);
        assert_eq!(
            forwarded_secrets,
            vec!["MY_API_KEY".to_string(), "SECOND_VAL".to_string()]
        );

        let startup_cwd = tempfile::tempdir().unwrap();
        let overrides = resolve_run_overrides_at(
            startup_cwd.path(),
            &inputs,
            no_publish,
            no_notify,
            source_dir,
            db,
            forwarded_secrets,
        )
        .unwrap();
        assert_eq!(
            overrides.forwarded_secret_names,
            vec!["MY_API_KEY".to_string(), "SECOND_VAL".to_string()]
        );
        assert_eq!(
            overrides.inputs,
            vec![
                ("raw".to_string(), startup_cwd.path().join("data/raw.csv")),
                ("parts".to_string(), startup_cwd.path().join("data/parts")),
            ]
        );
        assert_eq!(
            overrides.source_dir,
            Some(startup_cwd.path().join("src_proto"))
        );
        assert_eq!(
            overrides.db_override,
            Some(startup_cwd.path().join("tmp/isolated.duckdb"))
        );

        let proto = tempfile::tempdir().unwrap();
        fs::write(
            proto.path().join("arcform.yaml"),
            "name: child\ndb: manifest.duckdb\nsteps:\n  - name: s\n    command: echo ok\n",
        )
        .unwrap();
        let manifest = Manifest::load(proto.path()).unwrap();
        let isolated_db = startup_cwd.path().join("isolated/child.duckdb");
        let state = state_backend_for_run(&manifest, proto.path(), Some(&isolated_db)).unwrap();
        state.init().unwrap();
        assert!(isolated_db.is_file());
        assert!(!proto.path().join("manifest.duckdb").exists());
    }

    #[test]
    fn test_report_subcommands_parse_and_reject_removed_run_flag() {
        let cli = Cli::try_parse_from(["arc", "report", "write"]).unwrap();
        match cli.command {
            Commands::Report {
                cmd:
                    ReportCmd::Write {
                        dir,
                        file,
                        prose,
                        target,
                    },
            } => {
                assert_eq!(dir, PathBuf::from("."));
                assert_eq!(file, None);
                assert_eq!(prose, None);
                assert_eq!(target, None);
            }
            _ => panic!("expected Report/Write"),
        }

        let cli = Cli::try_parse_from([
            "arc", "report", "write", "--dir", "p", "--file", "draft.md", "--target", "prod",
        ])
        .unwrap();
        match cli.command {
            Commands::Report {
                cmd:
                    ReportCmd::Write {
                        dir,
                        file,
                        prose,
                        target,
                    },
            } => {
                assert_eq!(dir, PathBuf::from("p"));
                assert_eq!(file, Some(PathBuf::from("draft.md")));
                assert_eq!(prose, None);
                assert_eq!(target.as_deref(), Some("prod"));
            }
            _ => panic!("expected Report/Write"),
        }

        assert!(
            Cli::try_parse_from([
                "arc",
                "report",
                "write",
                "--prose",
                "---\ntitle: Brief\n---\nBody\n"
            ])
            .is_ok()
        );
        assert!(
            Cli::try_parse_from(["arc", "report", "write", "--file", "a.md", "--prose", "b"])
                .is_err()
        );
        assert!(Cli::try_parse_from(["arc", "report", "write", "--run", "r1"]).is_err());

        let cli = Cli::try_parse_from(["arc", "report", "check", "--dir", "p", "--target", "prod"])
            .unwrap();
        match cli.command {
            Commands::Report {
                cmd: ReportCmd::Check { dir, target },
            } => {
                assert_eq!(dir, PathBuf::from("p"));
                assert_eq!(target.as_deref(), Some("prod"));
            }
            _ => panic!("expected Report/Check"),
        }
    }

    #[test]
    fn early_scrubber_for_run_scrubs_non_secret_named_forwarded_values() {
        let dir = tempfile::tempdir().unwrap();
        let secrets_path = dir.path().join("secrets.json");
        fs::write(
            &secrets_path,
            r#"{"API_TOKEN":"tok_secret_value_12345","CUSTOM_HANDLE":"forwarded_handle_98765","PLAIN_LABEL":"plain_unforwarded_99999"}"#,
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&secrets_path, fs::Permissions::from_mode(0o600)).unwrap();
        }
        let input = crate::secrets::SecretInput::from_file(&secrets_path).unwrap();
        let scrubber = early_scrubber_for_run(&input, &["CUSTOM_HANDLE".to_string()]);
        let scrubbed = scrubber.scrub(
            "api=tok_secret_value_12345 custom=forwarded_handle_98765 plain=plain_unforwarded_99999",
        );
        assert!(!scrubbed.contains("tok_secret_value_12345"), "{scrubbed}");
        assert!(!scrubbed.contains("forwarded_handle_98765"), "{scrubbed}");
        assert!(scrubbed.contains("plain_unforwarded_99999"), "{scrubbed}");
    }

    #[test]
    fn escape_terminal_control_neutralises_escape_sequences_and_keeps_plain_names() {
        assert_eq!(escape_terminal_control("orders.parquet"), "orders.parquet");
        assert_eq!(
            escape_terminal_control("safe\x1b[31mred\nline\x7f.csv"),
            r"safe\u{1b}[31mred\nline\u{7f}.csv"
        );
    }
}
