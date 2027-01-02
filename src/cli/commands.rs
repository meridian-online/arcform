//! Clap CLI argument and subcommand definitions for `arc`.

use std::path::PathBuf;

use clap::{Parser, Subcommand, ValueEnum};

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

        /// Write rotated credentials (such as a replaced Snowflake refresh token) as a JSON
        /// object to this file at mode 0600 on Unix.
        #[arg(long = "secret-updates", value_name = "FILE")]
        secret_updates: Option<PathBuf>,

        /// Internal: names of secrets forwarded by a parent `run_protocol` step via
        /// `--secrets-stdin` (carries only variable names, never values).
        #[arg(long = "forwarded-secret", hide = true, value_name = "NAME")]
        forwarded_secrets: Vec<String>,

        /// Attach the named connection read-only for this run, overriding its `read_only:`
        /// setting in arcform.yaml (repeatable).
        #[arg(long = "read-only", value_name = "NAME")]
        read_only: Vec<String>,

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
    /// Reaches PostgreSQL, MySQL, SQL Server, BigQuery, Databricks, Snowflake, SQLite,
    /// DuckDB files and MongoDB.
    /// The database is named either by a connection the protocol declares (`--connection`)
    /// or by one handed over as JSON (`--connection-json`). It is always read-only, whatever
    /// the connection's `read_only:` says. Each request stops after ten seconds unless
    /// `sample` or `query` is given another limit.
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
    pub(super) connection: Option<String>,

    /// The connection to open, as the JSON body of one `connections:` entry: its
    /// type and non-secret settings, with `credentials` naming the environment
    /// variable that holds each secret, never the secret itself.
    #[arg(long = "connection-json", value_name = "JSON")]
    pub(super) connection_json: Option<String>,

    /// With --connection, the protocol directory (where arcform.yaml lives), whose
    /// `dotenv:` files credentials are also read from. With --connection-json, the
    /// folder a relative database file path is read against. Default: this folder.
    #[arg(long, value_name = "DIR")]
    pub(super) dir: Option<PathBuf>,

    /// Read a JSON object of secret environment variables (UTF-8, max 1 MiB) from stdin.
    #[arg(long)]
    pub(super) secrets_stdin: bool,

    /// Write rotated Snowflake OAuth refresh tokens to this JSON file (mode 0600 on Unix,
    /// written atomically; refuses symbolic links).
    #[arg(long, value_name = "FILE")]
    pub(super) secret_updates: Option<PathBuf>,

    /// Print the answer as JSON on stdout, and an error as
    /// `{"error": "<code>", "message": "..."}` with exit 1.
    #[arg(long)]
    pub(super) json: bool,
}

/// The `arc database` verbs.
#[derive(Subcommand)]
pub enum DatabaseCmd {
    /// List the database's tables and views, each with its column names and, where
    /// the database keeps them, its row count and size. A PostgreSQL, MySQL, SQL Server,
    /// BigQuery or Snowflake count is the server's estimate; a file's tables are counted,
    /// and Databricks lists none.
    Tables {
        #[command(flatten)]
        target: DatabaseTarget,
    },

    /// Describe one table or collection: its columns and types, its primary and unique
    /// keys, the foreign keys that leave it and arrive at it, its triggers, and any
    /// column statistics the database already keeps. Reads no row on SQL databases; on
    /// MongoDB, samples up to 100 documents to infer field names and types.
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

        /// The most bytes a database that bills by bytes read may bill for. On BigQuery
        /// this checks a dry-run estimate before running (which is a lower bound for
        /// external tables and does not include metadata queries).
        #[arg(long, value_name = "N", default_value_t = crate::spec::Limits::default().bytes)]
        bytes: u64,

        #[command(flatten)]
        target: DatabaseTarget,
    },

    /// Run one read-only query and write up to `--rows` rows to `query.parquet`
    /// inside `--into`.
    Query {
        /// One read-only SELECT statement in the database's SQL (`--in database`) or
        /// DuckDB SQL (`--in duckdb`). For MongoDB with `--in database`, pass a JSON
        /// object `{"collection": "<name>", "pipeline": [...]}` holding a read-only
        /// aggregation pipeline (`$out` and `$merge` are refused).
        sql: String,

        /// The folder `query.parquet` is written to; made if it is not there.
        #[arg(long, value_name = "DIR")]
        into: PathBuf,

        /// Where the query runs: `database` (default, in the database's own SQL) or
        /// `duckdb` (DuckDB SQL naming the attached connection and, with `--connection`,
        /// the Protocol's own tables).
        #[arg(
            long = "in",
            value_name = "WHERE",
            default_value = "database",
            value_parser = parse_query_in
        )]
        query_in: crate::spec::QueryIn,

        /// The most rows to return.
        #[arg(long, value_name = "N", default_value_t = crate::spec::Limits::default().rows)]
        rows: u64,

        /// Stop after this many seconds.
        #[arg(long, value_name = "N", default_value_t = crate::spec::Limits::default().seconds)]
        seconds: u64,

        /// The most bytes a database that bills by bytes read may bill for. On BigQuery
        /// this checks a dry-run estimate before running (which is a lower bound for
        /// external tables and does not include metadata queries).
        #[arg(long, value_name = "N", default_value_t = crate::spec::Limits::default().bytes)]
        bytes: u64,

        #[command(flatten)]
        target: DatabaseTarget,
    },

    /// Hold one browsing session open over JSON lines on stdin and stdout. The first
    /// line opens the connections and carries secrets; each line after is a request
    /// (`tables`, `describe`, `sample`, `query`, `estimate`, `cancel`). Exits 0 when
    /// stdin closes or after five idle minutes.
    Serve {
        /// Default folder relative database file paths are read against when the opening
        /// line omits `dir`. Default: this folder.
        #[arg(long, value_name = "DIR")]
        dir: Option<PathBuf>,
    },
}

pub(super) fn parse_query_in(raw: &str) -> std::result::Result<crate::spec::QueryIn, String> {
    match raw {
        "database" => Ok(crate::spec::QueryIn::Database),
        "duckdb" => Ok(crate::spec::QueryIn::DuckDb),
        other => Err(format!(
            "unknown --in value '{other}'; expected 'database' or 'duckdb'"
        )),
    }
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
    /// For every carried-script step (`uv@1`, `bun@1`, `uvr@1`), including steps
    /// inside blocks, hashes the script file beside the manifest against its
    /// pinned `sha256` and runs the operator's pre-spawn script checks (when a
    /// `for_each` block reads its list from a `table:` or `file:` and templates
    /// `script:` or `sha256:`, reports the step as not verifiable until run time).
    /// Each directory given must exist and hold at least one `arcform.yaml`; a
    /// directory holding `arcform.yaml` itself is checked as one protocol without
    /// descending into its subdirectories. Exits 0 when every manifest loads,
    /// every verifiable pinned script agrees and every floor is met, 1 when at
    /// least one manifest is refused, or 2 when the walk itself is refused.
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
pub(super) fn parse_sample_size(text: &str) -> std::result::Result<usize, String> {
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
    /// Protocol's check that reads only served tables of the lake and its own folder is
    /// drift otherwise.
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
    /// Check that a published lake's edge cache serves what origin holds, and that
    /// origin sends a short `Cache-Control` `max-age` on stable addresses.
    ///
    /// For each address, sends two ranged GETs (`Range: bytes=0-1023`), following no
    /// redirect: one with a one-off query parameter to reach origin, and one at the
    /// plain address as a reader requests it. Repeats until every edge ETag matches
    /// origin's or `--within` seconds pass. Also refuses a stable address whose
    /// origin sends no `max-age`, a `max-age` above `--max-age` (default 60 s), or
    /// an `s-maxage` above `--max-age`. Content-addressed objects whose file stem
    /// ends with at least 16 lowercase hex characters (alone or after `-`) are
    /// exempt from the `max-age` rule.
    ///
    /// Positional arguments are dataset addresses (`<namespace>/<name>`, resolved
    /// under `--lake` alongside the catalogue) or `http(s)` URLs (checked on their
    /// own). With no positional arguments, reads every table's readable-copy URL
    /// from the catalogue's `meta.descriptors` and checks them alongside the
    /// catalogue. Pass `--reference-index` to include
    /// `catalog/reference-index.json.gz`.
    ///
    /// Exits 0 when every address hands over and passes `Cache-Control`, 1 when an
    /// address stays behind or fails `Cache-Control`, and 2 on a request, redirect,
    /// catalogue or argument error.
    EdgeCheck {
        /// Dataset addresses (`<namespace>/<name>`) or `http(s)` URLs; omit to
        /// check the catalogue and every readable copy in `meta.descriptors`.
        addresses: Vec<String>,

        /// The lake's public base `http(s)` URL (e.g. `https://lake.example/`).
        /// Required for `<namespace>/<name>` addresses, and used to derive
        /// `catalog/open.ducklake` when `--catalog` is omitted.
        #[arg(long)]
        lake: Option<String>,

        /// The stable catalogue `http(s)` URL (with or without `ducklake:`).
        /// Defaults to `<lake>/catalog/open.ducklake` when `--lake` is given.
        #[arg(long)]
        catalog: Option<String>,

        /// Also check `catalog/reference-index.json.gz` beside the catalogue.
        #[arg(long = "reference-index")]
        reference_index: bool,

        /// Seconds the edge has to hand over.
        #[arg(long, default_value_t = 120.0)]
        within: f64,

        /// Seconds between polling rounds.
        #[arg(long, default_value_t = 10.0)]
        interval: f64,

        /// Seconds allowed per HTTP request.
        #[arg(long, default_value_t = 30.0)]
        timeout: f64,

        /// Maximum origin `Cache-Control` `max-age` (and `s-maxage`) in seconds
        /// for stable addresses.
        #[arg(long = "max-age", default_value_t = 60)]
        max_age: u64,
    },
    /// Build, verify, or publish a lake's compact reference-dataset discovery index
    /// (`ReferenceIndex` v1, gzipped JSON Bloom filters beside the catalogue).
    #[command(name = "reference-index")]
    ReferenceIndex {
        #[command(subcommand)]
        cmd: ReferenceIndexCmd,
    },
}

#[derive(Subcommand)]
pub enum ReferenceIndexCmd {
    /// Build and validate a local `reference-index.json.gz` from a DuckLake catalogue.
    Build {
        /// The catalogue: a file, or an http(s) URL (with or without `ducklake:`).
        #[arg(long)]
        catalog: String,

        /// Where to write the gzipped ReferenceIndex v1 file.
        #[arg(long)]
        out: PathBuf,

        /// Optional YAML or JSON policy file configuring exclusions, shared filters,
        /// prefix rules, normalisations, name hints, and extra keys.
        #[arg(long)]
        config: Option<PathBuf>,

        /// Append cache-busting query strings so catalogue and Parquet reads reach origin.
        #[arg(long = "bypass-edge")]
        bypass_edge: bool,

        /// Override the `generated_at` ISO UTC timestamp (defaults to newest snapshot time).
        #[arg(long = "generated-at")]
        generated_at: Option<String>,

        /// Suppress per-table indexing progress lines on stderr.
        #[arg(long)]
        quiet: bool,
    },
    /// Build, validate, and upload `reference-index.json.gz` to an S3-compatible store.
    ///
    /// Uploads with `Content-Type: application/gzip`, `Cache-Control: public, max-age=60`,
    /// and signed `x-amz-meta-sha256`. Skips the write when the remote copy already carries
    /// the same SHA-256 and a `max-age <= 60` cache header, unless `--force` is given.
    Publish {
        /// The catalogue: an http(s) URL (with or without `ducklake:`); local files are
        /// accepted only with `--dry-run`.
        #[arg(long)]
        catalog: String,

        /// The bucket to upload into (required unless `--dry-run`).
        #[arg(long, required_unless_present = "dry_run")]
        bucket: Option<String>,

        /// Object key in the bucket (defaults to `reference-index.json.gz` beside the catalogue).
        #[arg(long)]
        key: Option<String>,

        /// Credentials by environment variable name: `<type>:<param>=<VAR>,...`
        /// (`r2:account_id=VAR,key_id=VAR,secret=VAR` or
        /// `s3:endpoint=VAR,key_id=VAR,secret=VAR[,region=VAR]`). Required unless `--dry-run`.
        #[arg(
            long = "credential-env",
            value_name = "SPEC",
            required_unless_present = "dry_run"
        )]
        credential_env: Option<String>,

        /// Optional YAML or JSON policy file configuring exclusions, shared filters,
        /// prefix rules, normalisations, name hints, and extra keys.
        #[arg(long)]
        config: Option<PathBuf>,

        /// Read the catalogue and Parquet files through the edge cache instead of origin.
        #[arg(long = "no-bypass-edge")]
        no_bypass_edge: bool,

        /// Also write the built `.json.gz` locally.
        #[arg(long)]
        out: Option<PathBuf>,

        /// Build and validate without uploading or requiring credentials.
        #[arg(long = "dry-run")]
        dry_run: bool,

        /// Upload even when the remote object's SHA-256 and cache policy already match.
        #[arg(long)]
        force: bool,

        /// Override the `generated_at` ISO UTC timestamp (defaults to newest snapshot time).
        #[arg(long = "generated-at")]
        generated_at: Option<String>,

        /// Suppress per-table indexing progress lines on stderr.
        #[arg(long)]
        quiet: bool,
    },
    /// Verify a served or local `reference-index.json.gz` against the catalogue.
    ///
    /// Exits 0 when the index matches, 1 on validation failure or disagreement, and
    /// 2 when the index or catalogue cannot be read.
    Verify {
        /// The catalogue: a file, or an http(s) URL (with or without `ducklake:`).
        #[arg(long)]
        catalog: String,

        /// Served `reference-index.json.gz` http(s) URL to verify.
        #[arg(long, required_unless_present = "file", conflicts_with = "file")]
        url: Option<String>,

        /// Local `.json.gz` file to verify instead of `--url`.
        #[arg(long, required_unless_present = "url", conflicts_with = "url")]
        file: Option<PathBuf>,

        /// Optional YAML or JSON policy file matching the one used to build the index.
        #[arg(long)]
        config: Option<PathBuf>,

        /// Append cache-busting query strings so index, catalogue, and Parquet reads reach origin.
        #[arg(long = "bypass-edge")]
        bypass_edge: bool,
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
