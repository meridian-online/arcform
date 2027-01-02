//! The MCP tools native to `arc` — the ones that make `arc mcp` more than a
//! FineType proxy.
//!
//! - `protocol_run` runs a Protocol and returns its live **Protocol+Run contract**
//!   (`contract_version` `b5/1`, or `b6/1` when the Protocol holds a block or a wait): the
//!   run's protocol, engine, params, assets and
//!   per-step outcome (a check's findings among them), the same JSON `arc run` writes under
//!   `build/.arcform/runs/`.
//!   A file beside `arcform.yaml` that may be a copy a synced drive set aside is named
//!   in its `run.protocol.possible_copies`, with the warning `arc run` prints for it.
//!   The run is a child `arc run` whose output this process reads, so the server's
//!   standard output carries JSON-RPC alone.
//! - `operator_describe` emits an operator's `with:` JSON Schema (or lists the
//!   catalog) so an agent or authoring UI can build and check a `with:` block.
//! - `operator_check` validates a candidate `with:` block against both the
//!   operator's JSON Schema and typed config parser without touching disk or
//!   running anything, returning `{ valid, faults, assets }`.
//! - `step_describe` answers what an operator step of a Protocol is given beside
//!   what its operator takes: the same JSON `arc step describe` prints, read
//!   through `step_describe::step_describe`.
//! - `operation_describe` lists the SQL operations and explorer-facing operators
//!   arc holds (excluding internal helpers), or describes an operation or an
//!   operator by its name: the same JSON `arc operation list --json` and
//!   `arc operation describe` print, both read through `record`.
//! - `operation_search` finds the SQL operations and explorer-facing operators a
//!   text names, by title, long name, another tool's word or sentence, best first:
//!   the array `arc operation search --json` prints, under one key, both from
//!   `words::search_json`.
//! - `operation_record` records an operation as a new step of a Protocol, through
//!   the same record path `arc operation record` takes, so the same request writes
//!   the same bytes from either.
//! - `operator_record` records an operator step of a Protocol (accepting `name`
//!   or `name@<semver>`), its `with:` checked against both JSON Schema and typed
//!   config, through the same record path `arc operator record` takes, so the
//!   same request writes the same bytes from either.
//! - `operator_update` updates an existing operator step's `with:` (and
//!   optionally its `description:`) in place, preserving surrounding comments,
//!   through the same path `arc operator update` takes.
//! - `protocol_edit` makes one edit to a Protocol's spec, through the same write
//!   path `arc edit-protocol` takes, and returns the edited step list.
//! - `run_checks` reads a run's checks, samples and measures from its record, the JSON
//!   `arc runs show --json` prints, both from `notify::checks_json`.
//! - `history_list`, `history_show` and `history_restore` list the recorded states of a Protocol's
//!   spec, or of one file beside it, read one version's recorded contents, and roll it back to one,
//!   as `arc history list --json`, `arc history show` and `arc history restore` do.
//! - `operation_read` answers what a step of a Protocol was recorded as: the
//!   object `arc operation read` prints, from the record its generated model carries.
//! - `sql_recognise` answers what arc reads a SQL statement as: the object `arc sql
//!   recognise` prints, both read through the one reader in `record`.
//! - `sql_record` records a SQL statement as a new step of a Protocol, through the
//!   same record path `arc sql record` takes, so the same statement writes the same
//!   bytes from either.
//! - `table_describe` reads a table in the Protocol's database, read-only, as
//!   `arc table describe` does.
//! - `table_profile` and `table_validate` profile a table with FineType and check
//!   it against a schema file of the Protocol, as `arc table profile` and
//!   `arc table validate` do.
//! - `sql_query` runs SELECT statements against the Protocol's database,
//!   read-only, as `arc sql query` does.
//! - `protocol_create` makes a new Protocol in a directory, through the same
//!   creation `arc create-protocol` takes, so the same request writes the same files
//!   from either.
//! - `protocol_read` reads a Protocol without running it, through `read_protocol`,
//!   returning the same JSON `arc protocol read --json` prints.
//! - `protocol_spec` reads a Protocol's `arcform.yaml` (and optionally its SQL
//!   models) without running it or opening a database, returning the same JSON
//!   `arc protocol spec --json` prints.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use super::{Annotations, ToolDef, ToolOutput, ToolResult};
use crate::runner::strip_ansi;

// ─────────────────────────────────────────────────────────────────────────────
// protocol_run
// ─────────────────────────────────────────────────────────────────────────────

fn protocol_run(args: &Value) -> ToolResult {
    let dir = match optional_string(args, "dir")? {
        Some(dir) => PathBuf::from(dir),
        None => std::env::current_dir()
            .map_err(|e| format!("no `dir` given and the current directory is unavailable: {e}"))?,
    };
    let force = match args.get("force") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(force)) => *force,
        Some(other) => return Err(format!("`force` must be a boolean, not {other}")),
    };
    let cli_params = parse_params(args.get("params"))?;

    // The run happens in a child `arc run`, so what the runner, the DuckDB command line,
    // a command step or an operator prints lands in a pipe this process drains, and the
    // server's own standard output carries JSON-RPC alone.
    //
    // The contract is written to `<dir>/build/.arcform/runs/<run_id>.json` at run end
    // (on success and failure alike). Snapshot the directory, run, then read the file
    // the run just added.
    let runs = crate::contract::runs_dir(&dir);
    let before = list_contracts(&runs);
    let child = run_child(&dir, force, &cli_params)
        .map_err(|e| format!("could not start `arc run`: {e}"))?;

    match newest_new_contract(&runs, &before) {
        Some(path) => {
            let text = std::fs::read_to_string(&path)
                .map_err(|e| format!("reading run contract {}: {e}", path.display()))?;
            let contract: Value = serde_json::from_str(&text)
                .map_err(|e| format!("parsing run contract {}: {e}", path.display()))?;
            Ok(ToolOutput::json(contract))
        }
        None => {
            let mut message = if child.status.success() {
                "the run produced no contract (a protocol with no steps writes none)".to_string()
            } else {
                format!(
                    "run failed before a contract was written: `arc run` exited with {}",
                    child.status
                )
            };
            // The contract carries these in `run.protocol.possible_copies`; with none written,
            // the result an agent receives is the one place left to name them.
            for copy in crate::runner::possible_copies(&dir) {
                message.push_str("\nwarning: ");
                message.push_str(&copy.warning);
            }
            message.push_str("\n--- last output ---\n");
            message.push_str(&child.tail);
            Err(message)
        }
    }
}

/// The most of a child run's output [`run_child`] keeps: its last 4,000 bytes.
const TAIL_BYTES: usize = 4_000;

/// How long [`run_child`] waits, once `arc run` has exited, for the rest of what it
/// printed.
const READER_GRACE: std::time::Duration = std::time::Duration::from_secs(2);

/// What a child `arc run` left: how it exited and the end of what it printed.
struct ChildRun {
    status: std::process::ExitStatus,
    /// The last [`TAIL_BYTES`] of standard output and standard error, interleaved in
    /// the order they arrived, read as UTF-8 with anything invalid replaced.
    tail: String,
}

/// Run `arc run` on the Protocol in `dir` as a child of this process, with `--force`
/// when `force` is set and one `--param=K=V` for each of `params`.
///
/// Its standard input is closed, and its standard output and standard error are piped
/// and drained on two threads into one buffer that keeps the last [`TAIL_BYTES`], so a
/// child that prints megabytes never blocks on a full pipe and never reaches this
/// process's standard output. Escape sequences are dropped from the tail.
fn run_child(dir: &Path, force: bool, params: &[(String, String)]) -> std::io::Result<ChildRun> {
    use std::io::Read;
    use std::process::{Command, Stdio};
    use std::sync::{Arc, Mutex};

    let mut command = Command::new(std::env::current_exe()?);
    command.arg("run");
    if force {
        command.arg("--force");
    }
    for (key, value) in params {
        command.arg(format!("--param={key}={value}"));
    }
    let mut child = command
        .current_dir(dir)
        .env("NO_COLOR", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;

    let tail = Arc::new(Mutex::new(std::collections::VecDeque::<u8>::with_capacity(
        TAIL_BYTES,
    )));
    let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
    let drain = |mut pipe: Box<dyn Read + Send>| {
        let tail = Arc::clone(&tail);
        let done = done_tx.clone();
        std::thread::spawn(move || {
            let mut chunk = [0u8; 8192];
            loop {
                match pipe.read(&mut chunk) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        let mut tail = tail.lock().unwrap_or_else(|e| e.into_inner());
                        tail.extend(&chunk[..n]);
                        let excess = tail.len().saturating_sub(TAIL_BYTES);
                        tail.drain(..excess);
                    }
                }
            }
            let _ = done.send(());
        })
    };
    let readers = [
        child.stdout.take().map(|p| drain(Box::new(p))),
        child.stderr.take().map(|p| drain(Box::new(p))),
    ];
    let status = child.wait()?;
    // A process the run left behind, such as a step's `sleep 30 &`, inherits the pipes
    // and holds them open after `arc run` exits. Wait a short while for the readers to
    // reach the end of what the run printed, then answer with what has arrived and
    // leave a reader still waiting on such a process to finish on its own.
    let deadline = std::time::Instant::now() + READER_GRACE;
    for _ in readers.iter().flatten() {
        let left = deadline.saturating_duration_since(std::time::Instant::now());
        if done_rx.recv_timeout(left).is_err() {
            break;
        }
    }

    let bytes: Vec<u8> = tail
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .copied()
        .collect();
    Ok(ChildRun {
        status,
        tail: strip_ansi(&String::from_utf8_lossy(&bytes)),
    })
}

/// Runtime parameter overrides, accepted as an object `{key: value}` or an array of
/// `"KEY=VALUE"` strings.
fn parse_params(value: Option<&Value>) -> std::result::Result<Vec<(String, String)>, String> {
    let Some(value) = value else {
        return Ok(Vec::new());
    };
    if value.is_null() {
        return Ok(Vec::new());
    }
    if let Some(map) = value.as_object() {
        return map
            .iter()
            .map(|(key, value)| {
                // Each param reaches the run as `--param KEY=VALUE`, which splits at the
                // first `=`, so a key holding one, or none at all, cannot get there whole.
                if key.is_empty() || key.contains('=') {
                    return Err(format!(
                        "param key `{key}` must be non-empty and hold no `=`"
                    ));
                }
                let value = match value {
                    Value::String(s) => s.clone(),
                    other => other.to_string(),
                };
                Ok((key.clone(), value))
            })
            .collect();
    }
    if let Some(array) = value.as_array() {
        let mut out = Vec::new();
        for item in array {
            let entry = item
                .as_str()
                .ok_or_else(|| "`params` array items must be \"KEY=VALUE\" strings".to_string())?;
            let (key, value) = entry
                .split_once('=')
                .ok_or_else(|| format!("param `{entry}` must be KEY=VALUE"))?;
            let key = key.trim();
            if key.is_empty() {
                return Err(format!("param `{entry}` has an empty key"));
            }
            out.push((key.to_string(), value.to_string()));
        }
        return Ok(out);
    }
    Err("`params` must be an object {key: value} or an array of \"KEY=VALUE\" strings".to_string())
}

/// The `.json` contract files currently in `runs` (empty if the directory is absent).
fn list_contracts(runs: &Path) -> BTreeSet<PathBuf> {
    let mut set = BTreeSet::new();
    if let Ok(entries) = std::fs::read_dir(runs) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) == Some("json") {
                set.insert(path);
            }
        }
    }
    set
}

/// The newest `.json` contract in `runs` that was not in `exclude` — i.e. the one this
/// run just wrote.
fn newest_new_contract(runs: &Path, exclude: &BTreeSet<PathBuf>) -> Option<PathBuf> {
    crate::contract::contracts_by_age(runs)
        .into_iter()
        .find(|path| !exclude.contains(path))
}

fn protocol_run_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "dir": { "type": "string", "description": "Protocol directory (where arcform.yaml lives). Defaults to the current directory." },
            "force": { "type": "boolean", "description": "Re-run every step, ignoring staleness." },
            "params": {
                "type": "object",
                "description": "Runtime parameter overrides, as { key: value }.",
                "additionalProperties": { "type": "string" }
            }
        }
    })
}

// ─────────────────────────────────────────────────────────────────────────────
// operator_describe
// ─────────────────────────────────────────────────────────────────────────────

/// The operators arc holds, or one's `with:` schema: `arc operator describe`'s
/// answer, from the same two functions, with a hint for an agent added to the
/// listing.
fn operator_describe(args: &Value) -> ToolResult {
    match args.get("operator").and_then(Value::as_str) {
        None => {
            let operators = crate::operator::catalog_names();
            Ok(ToolOutput::json(json!({
                "operators": operators,
                "hint": "call operator_describe with { \"operator\": \"<name>\" } for its with: JSON Schema",
            })))
        }
        Some(name) => match crate::operator::with_schema(name) {
            Some(schema) => Ok(ToolOutput::json(schema)),
            None => Err(format!(
                "unknown operator `{name}` — call operator_describe with no arguments to list the catalog"
            )),
        },
    }
}

fn operator_describe_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "operator": {
                "type": "string",
                "description": "Operator name (e.g. parquet_export). Omit to list every operator in the catalog."
            }
        }
    })
}

// ─────────────────────────────────────────────────────────────────────────────
// operator_check
// ─────────────────────────────────────────────────────────────────────────────

/// Validate an operator's `with:` block against both its JSON Schema and typed
/// config parser, without touching disk or running anything.
///
/// Accepts bare operator names (`parquet_export`) or versioned references
/// (`parquet_export@1`). Unknown operators or unsatisfied version constraints
/// return a tool error; otherwise returns `{ valid, faults, assets }`.
fn operator_check(args: &Value) -> ToolResult {
    let operator = required_string(args, "operator")?;
    let with = match args.get("with") {
        Some(with @ Value::Object(_)) => with,
        None | Some(Value::Null) => return Err("`with` is required".to_string()),
        Some(other) => {
            return Err(format!(
                "`with` must be an object of the operator's `with:` block, not {other}"
            ));
        }
    };
    let result = crate::operator::check_with_full(operator, with).map_err(|e| e.to_string())?;
    let value = serde_json::to_value(&result).map_err(|e| e.to_string())?;
    Ok(ToolOutput::json(value))
}

fn operator_check_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "operator": {
                "type": "string",
                "description": "The operator's name or versioned reference (e.g. parquet_export or parquet_export@1)."
            },
            "with": {
                "type": "object",
                "description": "The candidate `with:` block to validate against the operator's JSON Schema and typed config parser."
            }
        },
        "required": ["operator", "with"]
    })
}

// ─────────────────────────────────────────────────────────────────────────────
// step_describe
// ─────────────────────────────────────────────────────────────────────────────

/// Describe one operator step of a Protocol: the operator's description, what
/// the step's `with:` names for each role, and for each value the operator takes,
/// the value set, the value in force when it runs and any bound worked out on
/// the data the step reads.
///
/// The answer is `arc step describe`'s own, read through the same function;
/// nothing here works out a default or a bound of its own. `dir` defaults to
/// `.`, the server's working directory, as `--dir` does. Runs nothing and
/// writes nothing.
fn step_describe(args: &Value) -> ToolResult {
    let dir = dir_arg(args)?;
    let step = required_string(args, "step")?;
    let target = target_arg(args)?;
    crate::step_describe::step_describe(&dir, step, target.as_deref())
        .map(ToolOutput::json)
        .map_err(|e| e.to_string())
}

fn step_describe_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "step": {
                "type": "string",
                "description": "The step's name, as arcform.yaml gives it."
            },
            "dir": {
                "type": "string",
                "description": "Protocol directory (where arcform.yaml lives). Defaults to the server's working directory."
            },
            "target": {
                "type": "string",
                "description": "Describe the step as a run on this target sees it (its parameter values, dotenv files and run state), a target arcform.yaml's `targets:` declares. Defaults to ARC_TARGET in the server's environment when set, else no target."
            }
        },
        "required": ["step"]
    })
}

// ─────────────────────────────────────────────────────────────────────────────
// operation_describe
// ─────────────────────────────────────────────────────────────────────────────

/// List the SQL operations and explorer-facing operators arc holds, or describe
/// the operation or the operator named by `operation`.
///
/// The answer is the catalogue's own: the listing is what `arc operation list
/// --json` prints, under one key, and a description is what `arc operation
/// describe` prints, found through the same lookup. Nothing here builds a
/// description of its own. An `operation` that is not a string is refused rather
/// than read as absent, so a client that sends the wrong type is told so and
/// does not get a listing back.
fn operation_describe(args: &Value) -> ToolResult {
    match args.get("operation") {
        None | Some(Value::Null) => {
            let operations = crate::record::catalogue_listing_json();
            Ok(ToolOutput::json(json!({ "operations": operations })))
        }
        Some(Value::String(name)) => match crate::record::describe(name) {
            Some(description) => Ok(ToolOutput::json(description)),
            None => Err(format!(
                "no operation or operator called `{name}` — call operation_describe with no arguments to list the operations arc holds"
            )),
        },
        Some(other) => Err(format!(
            "`operation` must be a string, the long name of an operation, not {other} — call operation_describe with no arguments to list the operations arc holds"
        )),
    }
}

fn operation_describe_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "operation": {
                "type": "string",
                "description": "An operation's long name (e.g. filter-rows) or an operator's name (e.g. splink). Omit to list every SQL operation and explorer-facing operator arc holds."
            }
        }
    })
}

// ─────────────────────────────────────────────────────────────────────────────
// operation_search
// ─────────────────────────────────────────────────────────────────────────────

/// The operations and explorer-facing operators `text` finds, best first, each
/// with its `kind` (`operation` or `operator`) and how it matched: the array
/// `arc operation search --json` prints, under one key, since a tool's
/// structured content is an object. A text that finds nothing answers an empty
/// array; a `text` that is missing or not a string is refused.
fn operation_search(args: &Value) -> ToolResult {
    match args.get("text") {
        Some(Value::String(text)) => Ok(ToolOutput::json(
            json!({ "operations": crate::words::search_json(text) }),
        )),
        None | Some(Value::Null) => Err(
            "`text` is required: the words to find an operation by, such as `keep only`"
                .to_string(),
        ),
        Some(other) => Err(format!(
            "`text` must be a string, the words to find an operation by, not {other}"
        )),
    }
}

fn operation_search_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "text": {
                "type": "string",
                "description": "The words to find a SQL operation or explorer-facing operator by: its title, its long name, another tool's word for it (e.g. `keep only`, `fill_null`, `write_parquet`) or words from its sentence."
            }
        },
        "required": ["text"]
    })
}

// ─────────────────────────────────────────────────────────────────────────────
// operation_record
// ─────────────────────────────────────────────────────────────────────────────

/// Record an operation as a new step at the end of a Protocol.
///
/// The request is handed to the record path `arc operation record` takes, which
/// writes the step's SQL from the operation's catalogue entry; nothing here names
/// an operation or an argument. `dir` defaults to `.`, the server's working
/// directory, as `--dir` does. `on` is a string, absent when `reads` names the
/// table or the operation reads none, as `--on` is; `reads` is an object of each
/// role the operation reads to a table name or a list of names, absent when `on`
/// names the one table read. `arguments` is an object, absent when the
/// operation takes none. `description` is a string, absent for a step with none,
/// as `--description` is. The answer names the step and its model, with what the
/// operation says of the recording under `notes` (empty when it says nothing)
/// and `extensions` when the operation declares non-static DuckDB extensions. A
/// refusal is an error result naming what was wrong, with the Protocol's
/// directory untouched.
fn operation_record(args: &Value) -> ToolResult {
    let dir = dir_arg(args)?;
    let operation = required_string(args, "operation")?;
    let on = optional_string(args, "on")?;
    let reads = match args.get("reads") {
        None | Some(Value::Null) => serde_json::Map::new(),
        Some(Value::Object(reads)) => reads.clone(),
        Some(other) => {
            return Err(format!(
                "`reads` must be an object of each role the operation reads, not {other}"
            ));
        }
    };
    let name = required_string(args, "name")?;
    let arguments = match args.get("arguments") {
        None | Some(Value::Null) => serde_json::Map::new(),
        Some(Value::Object(arguments)) => arguments.clone(),
        Some(other) => {
            return Err(format!(
                "`arguments` must be an object of the operation's arguments, not {other}"
            ));
        }
    };
    let description = match args.get("description") {
        None | Some(Value::Null) => None,
        Some(Value::String(description)) => Some(description.as_str()),
        Some(other) => return Err(format!("`description` must be a string, not {other}")),
    };
    let secrets = match args.get("secrets") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(items)) => items
            .iter()
            .map(|item| match item {
                Value::String(secret) => Ok(secret.clone()),
                other => Err(format!("each of `secrets` must be a string, not {other}")),
            })
            .collect::<std::result::Result<_, _>>()?,
        Some(other) => {
            return Err(format!(
                "`secrets` must be an array of strings, not {other}"
            ));
        }
    };
    let Labels { stage, group, tags } = label_args(args)?;
    let history = open_history()?;
    let request = crate::record::OperationRequest {
        long_name: operation,
        on,
        reads: &reads,
        name,
        arguments: &arguments,
        description,
        stage,
        group,
        tags: &tags,
        secrets: &secrets,
        connection: None,
    };
    let recorded =
        crate::record::record_operation(&dir, &request, &history).map_err(|e| e.to_string())?;
    Ok(ToolOutput::json(recorded.to_json(name)))
}

// ─────────────────────────────────────────────────────────────────────────────
// operation_update
// ─────────────────────────────────────────────────────────────────────────────

/// Update an existing generated SQL operation step in place.
///
/// Mirrors `arc operation update`: refuses steps not recorded as an operation or
/// hand-edited away from their `-- operation:` record (`as_recorded == false`),
/// validates read tables against preceding steps and secrets against top-level
/// `secrets:`, rewrites the model file in place, and updates `extensions:`,
/// `secrets:`, and `description:` in `arcform.yaml` preserving surrounding
/// comments and recording local history.
fn operation_update(args: &Value) -> ToolResult {
    let dir = dir_arg(args)?;
    let step = required_string(args, "step")?;
    let operation = optional_string(args, "operation")?;
    let on = optional_string(args, "on")?;
    let reads = match args.get("reads") {
        None | Some(Value::Null) => serde_json::Map::new(),
        Some(Value::Object(reads)) => reads.clone(),
        Some(other) => {
            return Err(format!(
                "`reads` must be an object of each role the operation reads, not {other}"
            ));
        }
    };
    let arguments = match args.get("arguments") {
        None | Some(Value::Null) => serde_json::Map::new(),
        Some(Value::Object(arguments)) => arguments.clone(),
        Some(other) => {
            return Err(format!(
                "`arguments` must be an object of the operation's arguments, not {other}"
            ));
        }
    };
    let clear_secrets_flag = match args.get("clear_secrets") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(other) => {
            return Err(format!("`clear_secrets` must be a boolean, not {other}"));
        }
    };
    let secrets_vec: Vec<String>;
    let secrets = match args.get("secrets") {
        None => {
            if clear_secrets_flag {
                crate::record::SecretsUpdate::Clear
            } else {
                crate::record::SecretsUpdate::Keep
            }
        }
        Some(Value::Null) => crate::record::SecretsUpdate::Clear,
        Some(Value::Array(items)) => {
            secrets_vec = items
                .iter()
                .map(|item| match item {
                    Value::String(secret) => Ok(secret.clone()),
                    other => Err(format!("each of `secrets` must be a string, not {other}")),
                })
                .collect::<std::result::Result<_, _>>()?;
            if clear_secrets_flag && !secrets_vec.is_empty() {
                return Err("`secrets` and `clear_secrets` cannot be used together".to_string());
            }
            if secrets_vec.is_empty() {
                crate::record::SecretsUpdate::Clear
            } else {
                crate::record::SecretsUpdate::Set(&secrets_vec)
            }
        }
        Some(other) => {
            return Err(format!(
                "`secrets` must be an array of strings or null, not {other}"
            ));
        }
    };
    let clear_description_flag = match args.get("clear_description") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(other) => {
            return Err(format!(
                "`clear_description` must be a boolean, not {other}"
            ));
        }
    };
    let description = match args.get("description") {
        None => {
            if clear_description_flag {
                crate::record::DescriptionUpdate::Clear
            } else {
                crate::record::DescriptionUpdate::Keep
            }
        }
        Some(Value::Null) => crate::record::DescriptionUpdate::Clear,
        Some(Value::String(description)) => {
            if clear_description_flag {
                return Err(
                    "`description` and `clear_description` cannot be used together".to_string(),
                );
            }
            crate::record::DescriptionUpdate::Set(description.as_str())
        }
        Some(other) => {
            return Err(format!(
                "`description` must be a string or null, not {other}"
            ));
        }
    };
    let history = open_history()?;
    let request = crate::record::OperationUpdateRequest {
        step,
        long_name: operation,
        on,
        reads: &reads,
        arguments: &arguments,
        secrets,
        description,
    };
    let updated =
        crate::record::update_operation(&dir, &request, &history).map_err(|e| e.to_string())?;
    Ok(ToolOutput::json(updated.to_json(step)))
}

/// The local-history store as a tool of `arc mcp` opens it: the conventional
/// root, reached by [`HistoryWay::MCP`](crate::history::HistoryWay::MCP). A tool
/// that writes a version opens the store here, so every version `arc mcp`
/// writes names `mcp` and none can name another.
/// The handle names the author [`HistoryAuthor::resolve`] finds: an `--author` given
/// to `arc mcp` or `$ARCFORM_AUTHOR` first, then the name the client gave for itself
/// in the `initialize` handshake, then the explorer's configured name and the
/// account's.
///
/// [`HistoryAuthor::resolve`]: crate::author::HistoryAuthor::resolve
fn open_history() -> Result<crate::history::LocalHistory, String> {
    let history = open_history_to_read()?;
    let client = super::client_name();
    let author =
        crate::author::HistoryAuthor::resolve(crate::cli::declared_author(), client.as_deref())
            .map_err(|e| e.to_string())?;
    Ok(match author {
        Some(author) => history.authored_by(author),
        None => history,
    })
}

/// The store as [`open_history`] opens it, naming no author: for a tool that writes
/// no version, so an author setting arc cannot use stops no listing.
fn open_history_to_read() -> Result<crate::history::LocalHistory, String> {
    crate::history::LocalHistory::open_default()
        .map(|history| history.reached_by(crate::history::HistoryWay::MCP))
        .map_err(|e| e.to_string())
}

/// The string `key` of a tool's arguments, refused by name when absent or not a string.
fn required_string<'a>(args: &'a Value, key: &str) -> std::result::Result<&'a str, String> {
    match args.get(key) {
        Some(Value::String(value)) => Ok(value),
        None | Some(Value::Null) => Err(format!("`{key}` is required")),
        Some(other) => Err(format!("`{key}` must be a string, not {other}")),
    }
}

/// The target a tool's `target` argument names, else `ARC_TARGET` in the server's
/// environment when set and not empty, as `arc run` chooses one and `protocol_run`'s
/// child `arc run` reads it.
fn target_arg(args: &Value) -> std::result::Result<Option<String>, String> {
    Ok(crate::manifest::chosen_target(
        optional_string(args, "target")?.map(String::from),
    ))
}

/// The string `key` of a tool's arguments, `None` when absent or null, refused by
/// name when it is anything other than a string — so a mistyped `dir` is an error,
/// never the server's working directory.
fn optional_string<'a>(args: &'a Value, key: &str) -> std::result::Result<Option<&'a str>, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) => Ok(Some(value)),
        Some(other) => Err(format!("`{key}` must be a string, not {other}")),
    }
}

/// A step's `stage`, `group` and `tags`, as a record tool's arguments give them.
struct Labels<'a> {
    stage: Option<&'a str>,
    group: Option<&'a str>,
    tags: Vec<String>,
}

/// A step's [`Labels`] from a record tool's arguments: each absent or null for
/// none, `stage` and `group` strings and `tags` an array of strings, refused by
/// name otherwise.
fn label_args(args: &Value) -> std::result::Result<Labels<'_>, String> {
    let stage = optional_string(args, "stage")?;
    let group = optional_string(args, "group")?;
    let tags = match args.get("tags") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(items)) => items
            .iter()
            .map(|item| match item {
                Value::String(tag) => Ok(tag.clone()),
                other => Err(format!("each of `tags` must be a string, not {other}")),
            })
            .collect::<std::result::Result<_, _>>()?,
        Some(other) => return Err(format!("`tags` must be an array of strings, not {other}")),
    };
    Ok(Labels { stage, group, tags })
}

/// The `stage`, `group` and `tags` properties every record tool's schema carries.
fn label_properties() -> [(&'static str, Value); 3] {
    [
        (
            "stage",
            json!({ "type": "string", "description": "The step's analytical stage: acquire, shape, join, model or publish, or another one-line name. Left out, an operator step takes its operator's stage and any other step has none." }),
        ),
        (
            "group",
            json!({ "type": "string", "description": "A one-line name bundling the step with related steps inside its stage, such as `ingest/countries`." }),
        ),
        (
            "tags",
            json!({ "type": "array", "items": { "type": "string" }, "description": "Short one-line labels on the step, such as `plumbing`; each is written once." }),
        ),
    ]
}

/// `schema` with [`label_properties`] added to its `properties`.
fn with_label_properties(mut schema: Value) -> Value {
    if let Some(properties) = schema["properties"].as_object_mut() {
        for (key, property) in label_properties() {
            properties.insert(key.to_string(), property);
        }
    }
    schema
}

/// The `dir` argument of a tool, defaulting to `.` (the server's working
/// directory) when absent or null, and refused when it is not a string.
fn dir_arg(args: &Value) -> std::result::Result<PathBuf, String> {
    Ok(PathBuf::from(optional_string(args, "dir")?.unwrap_or(".")))
}

fn operation_record_schema() -> Value {
    with_label_properties(json!({
        "type": "object",
        "properties": {
            "operation": { "type": "string", "description": "The SQL operation's long name (e.g. filter-rows), an entry with `kind: \"operation\"` in operation_describe's listing; record operators (`kind: \"operator\"`) with operator_record." },
            "on": { "type": "string", "description": "The table the operation is applied to, one a step of the Protocol makes: shorthand for `reads.table`, so give one or the other." },
            "reads": { "type": "object", "description": "Each role the operation reads, as operation_describe lists them, to a table name or a list of names; `table` may be given as `on` instead.", "additionalProperties": { "anyOf": [{ "type": "string" }, { "type": "array", "items": { "type": "string" } }] } },
            "name": { "type": "string", "description": "The new step's name, which is also the name of the table it makes." },
            "arguments": { "type": "object", "description": "The operation's arguments, as the `parameters` JSON Schema operation_describe returns for it describes them." },
            "secrets": { "type": "array", "items": { "type": "string" }, "description": "Top-level `secrets:` names declared in arcform.yaml that the step needs at run time; refused if any name is undeclared." },
            "description": { "type": "string", "description": "Always pass one line saying what the step does and why, written on the step for the person who reads the Protocol next." },
            "dir": { "type": "string", "description": "Protocol directory (where arcform.yaml lives). Defaults to the current directory." }
        },
        "required": ["operation", "name"]
    }))
}

fn operation_update_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "step": { "type": "string", "description": "The existing generated SQL operation step's name." },
            "operation": { "type": "string", "description": "The SQL operation's long name. Pass `operation` to replace the full operation specification (`on`, `reads`, `arguments`); omit it to keep the recorded operation and update only the supplied fields." },
            "on": { "type": "string", "description": "The table the operation is applied to, one a step ahead of `step` makes: shorthand for `reads.table`. When `operation` is omitted, omitting both `on` and `reads` preserves the recorded reads." },
            "reads": { "type": "object", "description": "Each role the operation reads to a table name or a list of names; `table` may be given as `on` instead. When `operation` is omitted, omitting both `on` and `reads` preserves the recorded reads.", "additionalProperties": { "anyOf": [{ "type": "string" }, { "type": "array", "items": { "type": "string" } }] } },
            "arguments": { "type": "object", "description": "Updated operation arguments. Replaces recorded arguments in full when `operation` is supplied; overlays onto recorded arguments when `operation` is omitted." },
            "secrets": {
                "type": ["array", "null"],
                "items": { "type": "string" },
                "description": "Top-level `secrets:` names declared in arcform.yaml for the step. Omit to preserve existing `secrets:`; pass an array of names to replace; pass `null` or `[]` to clear."
            },
            "clear_secrets": { "type": "boolean", "description": "When true, clears the step's `secrets:` (cannot be combined with non-empty `secrets`)." },
            "description": {
                "type": ["string", "null"],
                "description": "One line saying what the step does and why. Omit to preserve any existing `description:`; pass a string to set or replace it; pass `null` to clear it."
            },
            "clear_description": { "type": "boolean", "description": "When true, clears the step's `description:` (cannot be combined with a string `description`)." },
            "dir": { "type": "string", "description": "Protocol directory (where arcform.yaml lives). Defaults to the current directory." }
        },
        "required": ["step"]
    })
}

// ─────────────────────────────────────────────────────────────────────────────
// operator_record
// ─────────────────────────────────────────────────────────────────────────────

/// Record an operator step at the end of a Protocol.
///
/// The request is handed to the record path `arc operator record` takes, which
/// checks `with` against the operator's schema before it writes the step. `dir`
/// defaults to `.`, the server's working directory, as `--dir` does, and
/// `description` is absent for a step with none. A refusal is an error result
/// naming what was wrong, with the Protocol's directory untouched.
fn operator_record(args: &Value) -> ToolResult {
    let dir = dir_arg(args)?;
    let operator = required_string(args, "operator")?;
    let name = required_string(args, "name")?;
    let with = match args.get("with") {
        Some(with @ Value::Object(_)) => with,
        None | Some(Value::Null) => return Err("`with` is required".to_string()),
        Some(other) => {
            return Err(format!(
                "`with` must be an object of the operator's `with:` block, not {other}"
            ));
        }
    };
    let description = match args.get("description") {
        None | Some(Value::Null) => None,
        Some(Value::String(description)) => Some(description.as_str()),
        Some(other) => return Err(format!("`description` must be a string, not {other}")),
    };
    let Labels { stage, group, tags } = label_args(args)?;
    let history = open_history()?;
    let request = crate::record::OperatorRequest {
        operator,
        name,
        with,
        description,
        stage,
        group,
        tags: &tags,
    };
    crate::record::record_operator(&dir, &request, &history).map_err(|e| e.to_string())?;
    Ok(ToolOutput::json(json!({
        "step": name,
        "operator": operator,
    })))
}

fn operator_record_schema() -> Value {
    with_label_properties(json!({
        "type": "object",
        "properties": {
            "operator": { "type": "string", "description": "The operator's name or versioned reference (e.g. `http_fetch` or `parquet_export@1`), as operator_describe lists them." },
            "name": { "type": "string", "description": "The new step's name." },
            "with": { "type": "object", "description": "The step's `with:` block, as the JSON Schema operator_describe returns for the operator describes it." },
            "description": { "type": "string", "description": "Always pass one line saying what the step does and why, written on the step for the person who reads the Protocol next." },
            "dir": { "type": "string", "description": "Protocol directory (where arcform.yaml lives). Defaults to the current directory." }
        },
        "required": ["operator", "name", "with"]
    }))
}

// ─────────────────────────────────────────────────────────────────────────────
// operator_update
// ─────────────────────────────────────────────────────────────────────────────

/// Update an existing operator step's `with:` block (and optionally its
/// `description:`) in place.
///
/// Mirrors `arc operator update`: validates `with` against the step's operator
/// schema and typed config parser before touching disk, preserves surrounding
/// manifest comments and sibling steps verbatim, and records the change in
/// local history. Omitting `description` leaves any existing `description:`
/// untouched; a string sets or replaces it; `null` clears it.
fn operator_update(args: &Value) -> ToolResult {
    let dir = dir_arg(args)?;
    let step = required_string(args, "step")?;
    let with = match args.get("with") {
        Some(with @ Value::Object(_)) => with,
        None | Some(Value::Null) => return Err("`with` is required".to_string()),
        Some(other) => {
            return Err(format!(
                "`with` must be an object of the operator's `with:` block, not {other}"
            ));
        }
    };
    let description = match args.get("description") {
        None => crate::record::DescriptionUpdate::Keep,
        Some(Value::Null) => crate::record::DescriptionUpdate::Clear,
        Some(Value::String(description)) => {
            crate::record::DescriptionUpdate::Set(description.as_str())
        }
        Some(other) => {
            return Err(format!(
                "`description` must be a string or null, not {other}"
            ));
        }
    };
    let history = open_history()?;
    let request = crate::record::OperatorUpdateRequest {
        step,
        with,
        description,
    };
    let updated =
        crate::record::update_operator(&dir, &request, &history).map_err(|e| e.to_string())?;
    Ok(ToolOutput::json(json!({
        "step": step,
        "operator": updated.operator,
    })))
}

fn operator_update_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "step": { "type": "string", "description": "The existing operator step's name." },
            "with": { "type": "object", "description": "The replacement `with:` block for the step, checked against its operator's schema and typed config parser." },
            "description": {
                "type": ["string", "null"],
                "description": "One line saying what the step does and why. Omit to preserve any existing `description:`; pass a string to set or replace it; pass `null` to clear it (deletes the key when it occupies its own line in a block-mapping step, and otherwise sets it to `null`, which loads as no description)."
            },
            "dir": { "type": "string", "description": "Protocol directory (where arcform.yaml lives). Defaults to the current directory." }
        },
        "required": ["step", "with"]
    })
}

// ─────────────────────────────────────────────────────────────────────────────
// protocol_edit
// ─────────────────────────────────────────────────────────────────────────────

/// The string `key` of an edit's arguments, refused by name when absent.
fn edit_string(args: &Value, key: &str) -> std::result::Result<String, String> {
    required_string(args, key).map(str::to_string)
}

/// A reorder's `key` (`from` or `to`) as `arc edit-protocol reorder` takes
/// it: a non-negative whole number is an index, and a string is a name
/// (`name=load`, `before=load`, `after=load`), checked by the command's own
/// parsing. Refused by name when absent or anything else.
fn reorder_place(args: &Value, key: &str) -> std::result::Result<String, String> {
    let refused = |other: &dyn std::fmt::Display| {
        format!(
            "`{key}` must be a non-negative whole number or a string such as \
             `name=load`, `before=load` or `after=load`, not {other}"
        )
    };
    match args.get(key) {
        Some(Value::Number(n)) => n.as_u64().map(|n| n.to_string()).ok_or_else(|| refused(n)),
        Some(Value::String(place)) if place.contains('=') => Ok(place.clone()),
        None | Some(Value::Null) => Err(format!("`{key}` is required")),
        Some(other) => Err(refused(other)),
    }
}

/// Make one edit to a Protocol's spec as `arc edit-protocol` does: the arguments
/// name the same edit and carry the same fields as the command's, and are handed
/// to the one write path, which applies the edit to the file's bytes, validates
/// the result and writes it atomically, checkpointing the state it replaces. The
/// result is the edited Protocol's step list. A refusal is an error result naming
/// what was wrong, with the Protocol's directory untouched.
fn protocol_edit(args: &Value) -> ToolResult {
    use crate::cli::EditOp;
    let dir = dir_arg(args)?;
    let path = edit_string(args, "path")?;
    let op = match required_string(args, "edit")? {
        "replace" => EditOp::Replace {
            path,
            value: edit_string(args, "value")?,
        },
        "rewrite" => EditOp::Rewrite {
            path,
            from: edit_string(args, "from")?,
            to: edit_string(args, "to")?,
        },
        "add" => EditOp::Add {
            path,
            key: edit_string(args, "key")?,
            value: edit_string(args, "value")?,
        },
        "append" => EditOp::Append {
            path,
            item: edit_string(args, "item")?,
        },
        "delete" => EditOp::Delete { path },
        "reorder" => EditOp::Reorder {
            path,
            from: reorder_place(args, "from")?,
            to: reorder_place(args, "to")?,
        },
        other => {
            return Err(format!(
                "`edit` must be one of replace, rewrite, add, append, delete, reorder, not `{other}`"
            ));
        }
    };
    let history = open_history()?;
    crate::cli::edit_protocol_files(&dir, op, &history).map_err(|e| e.to_string())?;
    let manifest = crate::manifest::Manifest::load(&dir).map_err(|e| e.to_string())?;
    // top level: the answer is `steps:` as it now stands, a block with its steps inside it.
    let steps = serde_json::to_value(manifest.top_level_steps()).map_err(|e| e.to_string())?;
    Ok(ToolOutput::json(steps))
}

fn protocol_edit_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "edit": { "type": "string", "enum": ["replace", "rewrite", "add", "append", "delete", "reorder"], "description": "Which edit to make." },
            "path": { "type": "string", "description": "Where in arcform.yaml: dot-separated mapping keys with zero-based [N] sequence indices, such as `steps[2].command` or `params.port.default`, or [name=<name>] for the sequence item whose `name` key is <name>, such as `steps[name=load].command`, which stays on that step when another writer adds or moves steps; `.` alone is the manifest root (only `add` takes it)." },
            "value": { "type": "string", "description": "replace and add: the new YAML value, spliced verbatim; a string holding YAML syntax (`: `, `#`, a leading indicator, or surrounding spaces) must carry YAML quotes inside the string, and a multi-line value arrives already indented for where it lands." },
            "from": { "description": "rewrite: the text to change, which must occur exactly once in the value at `path`. reorder: the item to move, by its index (a whole number) or as `name=<name>` for the item whose `name` key is <name>." },
            "to": { "description": "rewrite: the text that replaces it. reorder: where it goes; with an index `from`, the index it should end up at (a whole number); with a named `from`, `before=<name>` or `after=<name>`, next to the item of that name, which stays right when another writer adds or moves steps." },
            "key": { "type": "string", "description": "add: the key to add to the mapping at `path`." },
            "item": { "type": "string", "description": "append: the item to append to the sequence at `path`; for a block sequence it carries its own pre-indented `- ` line(s)." },
            "dir": { "type": "string", "description": "Protocol directory (where arcform.yaml lives). Defaults to the current directory." }
        },
        "required": ["edit", "path"]
    })
}

// ─────────────────────────────────────────────────────────────────────────────
// history_list, history_show, history_restore
// ─────────────────────────────────────────────────────────────────────────────

/// The file an optional `file` argument names, read from `dir` when relative, as
/// `--file` is.
fn optional_file(args: &Value) -> std::result::Result<Option<PathBuf>, String> {
    Ok(optional_string(args, "file")?.map(PathBuf::from))
}

/// The recorded states of a Protocol's spec, or given `file` of that one file,
/// oldest first: the array `arc history list --json` prints. Reads only.
fn history_list(args: &Value) -> ToolResult {
    let dir = dir_arg(args)?;
    let file = optional_file(args)?;
    let history = open_history_to_read()?;
    crate::cli::history_entries_json(&dir, file.as_deref(), &history)
        .map(ToolOutput::json)
        .map_err(|e| e.to_string())
}

/// A run's checks and measures, as `arc runs show --json` prints them: the newest run's,
/// or the one `run` names.
fn run_checks(args: &Value) -> ToolResult {
    let dir = dir_arg(args)?;
    let run = args.get("run").and_then(Value::as_str);
    let target = target_arg(args)?;
    let contract =
        crate::contract::load_contract(&dir, run, target.as_deref()).map_err(|e| e.to_string())?;
    Ok(ToolOutput::json(crate::notify::checks_json(&contract)))
}

fn run_checks_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "run": { "type": "string", "description": "The run's id, as protocol_run's contract gives it in run.run_id. Defaults to the newest run." },
            "dir": { "type": "string", "description": "Protocol directory (where arcform.yaml lives). Defaults to the current directory." },
            "target": { "type": "string", "description": "Only a run on this target, a target arcform.yaml's `targets:` declares: the newest run on it, and a `run` of another target's run is refused. Defaults to ARC_TARGET in the server's environment when set, else a run on any target." }
        }
    })
}

fn history_list_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "file": { "type": "string", "description": "List this file's own history instead of the spec's, such as a chart file beside the spec. The path is relative to the Protocol folder (`dir`) and must stay inside it; absolute paths and `..` are refused." },
            "dir": { "type": "string", "description": "Protocol directory (where arcform.yaml lives). Defaults to the current directory." }
        }
    })
}

/// Read the exact recorded contents of a history entry for a Protocol's spec,
/// or given `file` for that one file, as `arc history show` prints it. Reads
/// only: nothing is written and no checkpoint is recorded.
fn history_show(args: &Value) -> ToolResult {
    let dir = dir_arg(args)?;
    let id = required_string(args, "id")?;
    let file = optional_file(args)?;
    let history = open_history_to_read()?;
    let content = crate::cli::history_show_text(&dir, file.as_deref(), id, &history)
        .map_err(|e| e.to_string())?;
    Ok(ToolOutput::json(json!({
        "id": id,
        // Relative to the Protocol, as history_restore, protocol_write_file and report_write give theirs.
        "file": file
            .unwrap_or_else(|| PathBuf::from(crate::spec::MANIFEST_FILENAME))
            .display()
            .to_string(),
        "content": content,
    })))
}

fn history_show_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "id": { "type": "string", "description": "The entry's id, as history_list returns it for the same file." },
            "file": { "type": "string", "description": "Read the entry from this file's own history instead of the spec's. The path is relative to the Protocol folder (`dir`) and must stay inside it; absolute paths and `..` are refused." },
            "dir": { "type": "string", "description": "Protocol directory (where arcform.yaml lives). Defaults to the current directory." }
        },
        "required": ["id"]
    })
}

/// Roll a Protocol's spec, or given `file` that one file, back to the state an
/// entry recorded, as `arc history restore` does: the state being replaced is
/// checkpointed first, so a restore can itself be undone. When the restored spec
/// does not load, `note` says why. An unknown entry is an error result, with
/// nothing written.
fn history_restore(args: &Value) -> ToolResult {
    let dir = dir_arg(args)?;
    let id = required_string(args, "id")?;
    let file = optional_file(args)?;
    let history = open_history()?;
    let restored = crate::cli::history_restore_files(&dir, file.as_deref(), id, &history)
        .map_err(|e| e.to_string())?;
    let mut result = json!({
        "restored": id,
        // Relative to the Protocol, as protocol_write_file and report_write give theirs.
        "file": file
            .clone()
            .unwrap_or_else(|| PathBuf::from(crate::spec::MANIFEST_FILENAME))
            .display()
            .to_string(),
    });
    if let Some(fault) = restored.load_fault {
        result["note"] = json!(format!(
            "the restored state does not load as a spec: {fault}"
        ));
    }
    Ok(ToolOutput::json(result))
}

fn history_restore_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "id": { "type": "string", "description": "The entry's id, as history_list returns it for the same file." },
            "file": { "type": "string", "description": "Restore this file from its own history instead of the spec; no other file is written. The path is relative to the Protocol folder (`dir`) and must stay inside it; absolute paths and `..` are refused." },
            "dir": { "type": "string", "description": "Protocol directory (where arcform.yaml lives). Defaults to the current directory." }
        },
        "required": ["id"]
    })
}

// ─────────────────────────────────────────────────────────────────────────────
// operation_read
// ─────────────────────────────────────────────────────────────────────────────

/// What a step of a Protocol was recorded as: the object `arc operation read`
/// prints, read through the same reader. `dir` defaults to `.`, as `--dir` does.
/// Writes no file and runs nothing; a refusal is an error result naming what was
/// wrong.
fn operation_read(args: &Value) -> ToolResult {
    let dir = dir_arg(args)?;
    let step = required_string(args, "step")?;
    crate::record::read_step(&dir, step)
        .map(ToolOutput::json)
        .map_err(|e| e.to_string())
}

fn operation_read_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "step": { "type": "string", "description": "The step's name, as arcform.yaml names it." },
            "dir": { "type": "string", "description": "Protocol directory (where arcform.yaml lives). Defaults to the current directory." }
        },
        "required": ["step"]
    })
}

// ─────────────────────────────────────────────────────────────────────────────
// sql_recognise
// ─────────────────────────────────────────────────────────────────────────────

/// What arc reads one SQL statement as: the object `arc sql recognise` prints,
/// read through the same reader. Writes no file and runs nothing. Text DuckDB
/// cannot parse as one statement is an error result naming what was wrong.
fn sql_recognise(args: &Value) -> ToolResult {
    let sql = required_string(args, "sql")?;
    crate::record::recognise(sql)
        .map(ToolOutput::json)
        .map_err(|e| e.to_string())
}

fn sql_recognise_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "sql": { "type": "string", "description": "One SQL statement, as typed." }
        },
        "required": ["sql"]
    })
}

// ─────────────────────────────────────────────────────────────────────────────
// sql_record
// ─────────────────────────────────────────────────────────────────────────────

/// Record a SQL statement as a new step at the end of a Protocol.
///
/// The request is handed to the record path `arc sql record` takes, which reads
/// the statement as `sql_recognise` does and writes the step; nothing here names
/// an operation. `dir` defaults to `.`, the server's working directory, as
/// `--dir` does, and `description` is absent for a step with none. The result
/// names the step, the model, and under `operation` the long name of the
/// operation the statement was recorded as, `null` for a SQL step, with the
/// table it was applied to under `on`. A refusal is an error result naming what
/// was wrong, with the Protocol's directory untouched.
fn sql_record(args: &Value) -> ToolResult {
    let dir = dir_arg(args)?;
    let sql = required_string(args, "sql")?;
    let name = required_string(args, "name")?;
    let description = match args.get("description") {
        None | Some(Value::Null) => None,
        Some(Value::String(description)) => Some(description.as_str()),
        Some(other) => return Err(format!("`description` must be a string, not {other}")),
    };
    let Labels { stage, group, tags } = label_args(args)?;
    let history = open_history()?;
    let request = crate::record::SqlRequest {
        sql,
        name,
        description,
        stage,
        group,
        tags: &tags,
    };
    let recorded =
        crate::record::record_sql(&dir, &request, &history).map_err(|e| e.to_string())?;
    let (operation, on) = match recorded.operation {
        Some((operation, on)) => (json!(operation), json!(on)),
        None => (Value::Null, Value::Null),
    };
    Ok(ToolOutput::json(json!({
        "step": name,
        "model": recorded.model.display().to_string(),
        "operation": operation,
        "on": on,
    })))
}

fn sql_record_schema() -> Value {
    with_label_properties(json!({
        "type": "object",
        "properties": {
            "sql": { "type": "string", "description": "One SQL statement, as typed." },
            "name": { "type": "string", "description": "The new step's name, which is also the name of the table it makes when the statement is a SELECT or a filter." },
            "description": { "type": "string", "description": "Always pass one line saying what the step does and why, written on the step for the person who reads the Protocol next." },
            "dir": { "type": "string", "description": "Protocol directory (where arcform.yaml lives). Defaults to the current directory." }
        },
        "required": ["sql", "name"]
    }))
}

// ─────────────────────────────────────────────────────────────────────────────
// sql_rewrite
// ─────────────────────────────────────────────────────────────────────────────

/// Rewrite an existing SQL step's model in place from new SQL.
///
/// The request is handed to the rewrite path `arc sql rewrite` takes, so the two
/// write the same bytes. `dir` defaults to `.`. The result names the step, the
/// model, under `operation` the long name of the operation the SQL was written
/// as, `null` when the model is now the analyst's own SQL, with the table under
/// `on`, and `changed`, false when the file already held it. A refusal is an
/// error result naming what was wrong, with the Protocol's directory untouched.
/// `kind` is `check` or `measure` for a check or measure step, whose file is
/// written as typed, and `sql` otherwise.
fn sql_rewrite(args: &Value) -> ToolResult {
    let dir = dir_arg(args)?;
    let sql = required_string(args, "sql")?;
    let step = required_string(args, "step")?;
    let history = open_history()?;
    let rewritten =
        crate::record::rewrite_sql(&dir, step, sql, &history).map_err(|e| e.to_string())?;
    let (operation, on) = match rewritten.operation {
        Some((operation, on)) => (json!(operation), json!(on)),
        None => (Value::Null, Value::Null),
    };
    Ok(ToolOutput::json(json!({
        "step": step,
        "model": rewritten.model.display().to_string(),
        "operation": operation,
        "on": on,
        "changed": rewritten.changed,
        "kind": rewritten.query_kind.unwrap_or("sql"),
    })))
}

fn sql_rewrite_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "sql": { "type": "string", "description": "The new SQL: one statement or a script of several, as typed. It may be the model's current text, edited; arc reads off its own header, operation-emitted `LOAD` lines and `CREATE OR REPLACE TABLE` line." },
            "step": { "type": "string", "description": "The name of the SQL, check or measure step whose file is rewritten." },
            "dir": { "type": "string", "description": "Protocol directory (where arcform.yaml lives). Defaults to the current directory." }
        },
        "required": ["sql", "step"]
    })
}

// ─────────────────────────────────────────────────────────────────────────────
// protocol_create
// ─────────────────────────────────────────────────────────────────────────────

/// Make a new Protocol in `dir` as `arc create-protocol` does: `arcform.yaml`, the
/// ignore list and the log's merge rule, through the one creation both share. An
/// existing spec is refused and left as it was. `files_written` lists only the files
/// written or added to; the tool prints nothing, since standard output is JSON-RPC.
fn protocol_create(args: &Value) -> ToolResult {
    let dir = PathBuf::from(required_string(args, "dir")?);
    let optional = |key: &str| -> std::result::Result<Option<String>, String> {
        match args.get(key) {
            None | Some(Value::Null) => Ok(None),
            Some(Value::String(value)) => Ok(Some(value.clone())),
            Some(other) => Err(format!("`{key}` must be a string, not {other}")),
        }
    };
    let (name, engine, db) = (optional("name")?, optional("engine")?, optional("db")?);
    let history = open_history()?;
    let created = crate::cli::create_protocol_files(&dir, name, engine, db, &history)
        .map_err(|e| e.to_string().replace("pass --name", "pass `name`"))?;
    let mut files_written = vec![crate::spec::MANIFEST_FILENAME];
    if created.ignore == crate::edit::IgnoreList::Written {
        files_written.push(crate::edit::IGNORE_FILENAME);
    }
    if created.merge_rule != crate::edit::MergeRule::Kept {
        files_written.push(crate::edit::ATTRIBUTES_FILENAME);
    }
    Ok(ToolOutput::json(json!({
        "manifest": created.manifest.display().to_string(),
        "files_written": files_written,
    })))
}

fn protocol_create_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "dir": { "type": "string", "description": "The directory to make the Protocol in; arcform.yaml is written there. Made if absent." },
            "name": { "type": "string", "description": "The Protocol's name: a lowercase letter, then lowercase letters, digits or underscores ([a-z][a-z0-9_]*). Defaults to the directory's name." },
            "engine": { "type": "string", "description": "The SQL engine the Protocol targets. Defaults to duckdb." },
            "db": { "type": "string", "description": "The Protocol's working database file, relative to the directory. Defaults to none." }
        },
        "required": ["dir"]
    })
}

// ─────────────────────────────────────────────────────────────────────────────
// protocol_read
// ─────────────────────────────────────────────────────────────────────────────

/// Read a Protocol without running it, as `arc protocol read --json` prints it:
/// each step's kind, operator, statements, reads, creates, changes and declared
/// dependencies, and the pipeline's assets and warnings. Runs no step, opens no
/// database and writes nothing.
fn protocol_read(args: &Value) -> ToolResult {
    let dir = dir_arg(args)?;
    let reading = crate::protocol_reading::read_protocol(
        &dir,
        &crate::protocol_reading::ReadOptions::default(),
    )
    .map_err(|e| e.to_string())?;
    Ok(ToolOutput::json(json!(reading)))
}

fn protocol_read_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "dir": {
                "type": "string",
                "description": "Protocol directory (where arcform.yaml lives). Defaults to the server's working directory."
            }
        }
    })
}

// ─────────────────────────────────────────────────────────────────────────────
// protocol_spec
// ─────────────────────────────────────────────────────────────────────────────

/// Read a Protocol's `arcform.yaml` (and optionally its referenced SQL models)
/// without running anything or opening a database, as `arc protocol spec --json`
/// prints it.
fn protocol_spec(args: &Value) -> ToolResult {
    let dir = dir_arg(args)?;
    let models = match args.get("models") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(models)) => *models,
        Some(other) => return Err(format!("`models` must be a boolean, not {other}")),
    };
    let spec =
        crate::protocol_reading::read_protocol_spec(&dir, models).map_err(|e| e.to_string())?;
    Ok(ToolOutput::json(json!(spec)))
}

fn protocol_spec_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "dir": {
                "type": "string",
                "description": "Protocol directory (where arcform.yaml lives). Defaults to the server's working directory."
            },
            "models": {
                "type": "boolean",
                "description": "Also return the SQL text of each model, check, measure and hook file referenced by arcform.yaml. Defaults to false."
            }
        }
    })
}

// ─────────────────────────────────────────────────────────────────────────────
// protocol_write_file
// ─────────────────────────────────────────────────────────────────────────────

/// Write a schema, chart, dashboard, check query or README file of a Protocol, as
/// `arc protocol write-file` does: both call `write_protocol_file`. `dir` defaults to `.`.
/// The result names the file's `path`, its `kind` and any `warnings`; a refusal
/// is an error result with the folder untouched.
fn protocol_write_file(args: &Value) -> ToolResult {
    let dir = dir_arg(args)?;
    let path = required_string(args, "path")?;
    let content = required_string(args, "content")?;
    let history = open_history()?;
    let written =
        crate::protocol_files::write_protocol_file(&dir, Path::new(path), content, &history)
            .map_err(|e| e.to_string())?;
    Ok(ToolOutput::json(json!({
        "path": written.path.display().to_string(),
        "kind": written.kind.word(),
        "warnings": written.warnings,
    })))
}

fn protocol_write_file_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "path": { "type": "string", "description": "The file's path relative to the Protocol directory: schemas/<name>.json, charts/<name>.yaml, dashboards/<name>.yaml, checks/<name>.sql or README.md." },
            "content": { "type": "string", "description": "The whole file. A schema must be JSON; a chart YAML with one `plot` at its top level; a dashboard YAML holding a `plot` or naming charts with `chart: <name>` entries in a `hconcat` or `vconcat` list; a check one SQL query returning failing rows (DuckDB SQL, or a non-DuckDB dialect declared in `arcform.yaml`)." },
            "dir": { "type": "string", "description": "Protocol directory (where arcform.yaml lives). Defaults to the current directory." }
        },
        "required": ["path", "content"]
    })
}

// ─────────────────────────────────────────────────────────────────────────────
// report_write and report_check
// ─────────────────────────────────────────────────────────────────────────────

fn guard_status_json(status: &crate::report_resolve::GuardStatus) -> Value {
    use crate::report_resolve::GuardStatus;
    match status {
        GuardStatus::Passed => json!({ "status": "passed" }),
        GuardStatus::Failed {
            name,
            risk,
            rows_returned,
        } => json!({
            "status": "failed",
            "name": name,
            "risk": risk,
            "rows_returned": rows_returned,
        }),
        GuardStatus::NotRun { name } => json!({
            "status": "not_run",
            "name": name,
        }),
    }
}

fn diagnostic_json(diag: &crate::report_resolve::ReportDiagnostic) -> Value {
    use crate::report_resolve::DiagnosticSeverity;
    json!({
        "line": diag.line,
        "severity": match diag.severity {
            DiagnosticSeverity::Error => "error",
            DiagnosticSeverity::Warning => "warning",
        },
        "message": crate::report::format_diagnostic(diag),
    })
}

/// Validate and write the Protocol's bound Markdown report, as `arc report write`
/// does: both call `write_report`. `dir` defaults to `.`.
fn report_write(args: &Value) -> ToolResult {
    let dir = dir_arg(args)?;
    let prose = required_string(args, "prose")?;
    let target = target_arg(args)?;
    let history = open_history()?;
    let written = crate::report::write_report(&dir, prose, target.as_deref(), &history)
        .map_err(|e| e.to_string())?;
    let failed_guards: Vec<Value> = written
        .failed_guards
        .iter()
        .map(guard_status_json)
        .collect();
    Ok(ToolOutput::json(json!({
        "path": written.path.display().to_string(),
        "bindings_checked": written.bindings_checked,
        "charts_checked": written.charts_checked,
        "guards_checked": written.guards_checked,
        "warnings": written.warnings,
        "failed_guards": failed_guards,
    })))
}

fn report_write_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "prose": { "type": "string", "description": "The bound Markdown report to write verbatim to `report.md` (or the path in `arcform.yaml`'s `report:` field). May include YAML frontmatter, `{{ measures.<step>.<col> }}` / `{{ tables.<table>... }}` / `{{ run.<field> }}` value bindings, `{{ table(...) }}` directives, `![alt](charts/<name>.yaml)` chart embeds, and `<!-- guard: <check> --> ... <!-- /guard -->` narrative guards; no static sections are appended." },
            "dir": { "type": "string", "description": "Protocol directory (where arcform.yaml lives). Defaults to the current directory." },
            "target": { "type": "string", "description": "Validate against this target's database and newest run, a target arcform.yaml's `targets:` declares. Defaults to ARC_TARGET in the server's environment when set, else the newest run." }
        },
        "required": ["prose"]
    })
}

/// Validate the Protocol's bound Markdown report on disk, as `arc report check`
/// does. Diagnostics and failed guards are returned as structured fields
/// (`ok: false`), not an error.
fn report_check(args: &Value) -> ToolResult {
    let dir = dir_arg(args)?;
    let target = target_arg(args)?;
    let result = crate::report_resolve::check_report_for_target(&dir, target.as_deref())
        .map_err(|e| e.to_string())?;
    let diagnostics: Vec<Value> = result.diagnostics.iter().map(diagnostic_json).collect();
    let failed_guards: Vec<Value> = result.failed_guards.iter().map(guard_status_json).collect();
    Ok(ToolOutput::json(json!({
        "ok": !result.has_errors(),
        "bindings_checked": result.bindings_checked,
        "charts_checked": result.charts_checked,
        "guards_checked": result.guards_checked,
        "diagnostics": diagnostics,
        "failed_guards": failed_guards,
    })))
}

fn report_check_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "dir": { "type": "string", "description": "The Protocol's directory. Defaults to the server's working directory." },
            "target": { "type": "string", "description": "Validate against this target's database and newest run, a target arcform.yaml's `targets:` declares. Defaults to ARC_TARGET in the server's environment when set, else the newest run." }
        }
    })
}

// ─────────────────────────────────────────────────────────────────────────────
// table_describe
// ─────────────────────────────────────────────────────────────────────────────

/// What a table in the Protocol's database holds, as `arc table describe` prints it.
/// The database is opened read-only; the answer is the verb's JSON.
fn table_describe(args: &Value) -> ToolResult {
    let table = required_string(args, "table")?;
    let dir = dir_arg(args)?;
    let target = target_arg(args)?;
    crate::inspect::describe_table(&dir, table, target.as_deref())
        .map(ToolOutput::json)
        .map_err(|e| e.to_string())
}

fn table_describe_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "table": { "type": "string", "description": "The table or view to describe: a bare name, or schema.table." },
            "dir": { "type": "string", "description": "The Protocol's directory. Defaults to the server's working directory." },
            "target": { "type": "string", "description": "Read the database a run on this target uses, a target arcform.yaml's `targets:` declares, as `arc run --target` does. Defaults to ARC_TARGET in the server's environment when set, else the database a run on no target uses." }
        },
        "required": ["table"]
    })
}

// ─────────────────────────────────────────────────────────────────────────────
// chart_check, chart_render and chart_move_panels
// ─────────────────────────────────────────────────────────────────────────────

/// What each chart and dashboard of a Protocol names that the Protocol does not
/// make, as `arc chart check` prints it. A file with findings is a result, not
/// an error. Each file of an old `panels/` folder is also listed under
/// `to_move`, with the place `chart_move_panels` would move it to.
fn chart_check(args: &Value) -> ToolResult {
    let dir = dir_arg(args)?;
    let target = target_arg(args)?;
    let checked = crate::chart_check::check_charts_for_target(&dir, target.as_deref())
        .map_err(|e| e.to_string())?
        .1;
    let files: Vec<Value> = checked
        .iter()
        .map(|(file, findings)| {
            json!({
                "file": file.display().to_string(),
                "findings": findings.iter().map(ToString::to_string).collect::<Vec<_>>(),
            })
        })
        .collect();
    let to_move: Vec<Value> = checked
        .iter()
        .filter(|(file, _)| file.starts_with(crate::chart_check::PANELS_DIR))
        .map(|(file, _)| {
            json!({
                "from": file.display().to_string(),
                "to": crate::chart_check::dashboard_for_panel(file).display().to_string(),
            })
        })
        .collect();
    let clean = checked.iter().all(|(_, findings)| findings.is_empty());
    Ok(ToolOutput::json(
        json!({ "clean": clean, "files": files, "to_move": to_move }),
    ))
}

/// Draw a chart or dashboard with Brightfield, as `arc chart render` does, and
/// return the pictures themselves beside their paths.
fn chart_render(args: &Value) -> ToolResult {
    use crate::chart_render::{Theme, render_chart};
    use base64::Engine as _;

    let dir = dir_arg(args)?;
    let path = required_string(args, "path")?;
    let themes = match optional_string(args, "theme")? {
        None => Theme::ALL.to_vec(),
        Some("light") => vec![Theme::Light],
        Some("dark") => vec![Theme::Dark],
        Some(other) => return Err(format!("`theme` must be light or dark, not {other}")),
    };
    let rendered = render_chart(&dir, Path::new(path), &themes).map_err(|e| e.to_string())?;
    let mut pngs = Vec::new();
    let mut pictures = Vec::new();
    for (theme, png) in &rendered.pictures {
        let bytes = std::fs::read(png).map_err(|e| format!("{}: {e}", png.display()))?;
        pngs.push(base64::engine::general_purpose::STANDARD.encode(bytes));
        pictures.push(json!({ "theme": theme.word(), "path": png.display().to_string() }));
    }
    let mut output =
        ToolOutput::json(json!({ "pictures": pictures, "warnings": rendered.warnings }));
    output.pngs = pngs;
    Ok(output)
}

fn chart_render_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "path": { "type": "string", "description": "The file to draw, relative to the Protocol directory: charts/<name>.yaml or dashboards/<name>.yaml." },
            "theme": { "type": "string", "enum": ["light", "dark"], "description": "Draw in this theme only. Defaults to both." },
            "dir": { "type": "string", "description": "The Protocol's directory. Defaults to the server's working directory." }
        },
        "required": ["path"]
    })
}

/// Move each file of a Protocol's old `panels/` folder to `dashboards/`, as `arc
/// chart move-panels` does: both call `move_panels`.
fn chart_move_panels(args: &Value) -> ToolResult {
    let dir = dir_arg(args)?;
    let history = open_history()?;
    let moves = crate::protocol_files::move_panels(&dir, &history).map_err(|e| e.to_string())?;
    let moved: Vec<Value> = moves
        .iter()
        .map(|(from, to)| {
            json!({ "from": from.display().to_string(), "to": to.display().to_string() })
        })
        .collect();
    Ok(ToolOutput::json(json!({ "moved": moved })))
}

fn chart_move_panels_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "dir": { "type": "string", "description": "The Protocol's directory. Defaults to the server's working directory." }
        }
    })
}

fn chart_check_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "dir": { "type": "string", "description": "The Protocol's directory. Defaults to the server's working directory." },
            "target": { "type": "string", "description": "Read the database a run on this target uses, a target arcform.yaml's `targets:` declares, as `arc run --target` does. Defaults to ARC_TARGET in the server's environment when set, else the database a run on no target uses." }
        }
    })
}

// ─────────────────────────────────────────────────────────────────────────────
// table_profile and table_validate
// ─────────────────────────────────────────────────────────────────────────────

/// FineType's profile of a table in the Protocol's database, as `arc table profile`
/// prints it.
fn table_profile(args: &Value) -> ToolResult {
    let table = required_string(args, "table")?;
    let dir = dir_arg(args)?;
    let format = match args.get("format") {
        None | Some(Value::Null) => crate::inspect::ProfileFormat::Json,
        Some(Value::String(f)) if f == "json" => crate::inspect::ProfileFormat::Json,
        Some(Value::String(f)) if f == "json-schema" => crate::inspect::ProfileFormat::JsonSchema,
        Some(other) => {
            return Err(format!(
                "`format` must be \"json\" or \"json-schema\", not {other}"
            ));
        }
    };
    let sample_size = match args.get("sample_size") {
        None | Some(Value::Null) => None,
        Some(value) => Some(
            value
                .as_u64()
                .and_then(|n| usize::try_from(n).ok())
                .ok_or_else(|| format!("`sample_size` must be a whole number, not {value}"))?,
        ),
    };
    let target = target_arg(args)?;
    crate::inspect::profile_table(&dir, table, format, sample_size, target.as_deref())
        .map(ToolOutput::json)
        .map_err(|e| e.to_string())
}

fn table_profile_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "table": { "type": "string", "description": "The table or view to profile: a bare name, or schema.table." },
            "format": { "type": "string", "enum": ["json", "json-schema"], "default": "json", "description": "json gives each column's type; json-schema gives a JSON Schema the rows pass, which protocol_write_file can save as schemas/<name>.json." },
            "sample_size": { "type": "integer", "minimum": 1, "description": "The most rows to copy and profile. Defaults to FineType's 100." },
            "dir": { "type": "string", "description": "The Protocol's directory. Defaults to the server's working directory." },
            "target": { "type": "string", "description": "Read the database a run on this target uses, a target arcform.yaml's `targets:` declares, as `arc run --target` does. Defaults to ARC_TARGET in the server's environment when set, else the database a run on no target uses." }
        },
        "required": ["table"]
    })
}

/// A table in the Protocol's database checked against a schema file of the
/// Protocol, as `arc table validate` prints it. Rejected rows are an answer
/// (`valid: false`), not an error.
fn table_validate(args: &Value) -> ToolResult {
    let table = required_string(args, "table")?;
    let schema = required_string(args, "schema")?;
    let dir = dir_arg(args)?;
    let target = target_arg(args)?;
    crate::inspect::validate_table(&dir, table, std::path::Path::new(schema), target.as_deref())
        .map(ToolOutput::json)
        .map_err(|e| e.to_string())
}

fn table_validate_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "table": { "type": "string", "description": "The table or view to validate: a bare name, or schema.table." },
            "schema": { "type": "string", "description": "The JSON Schema file, relative to the Protocol's directory and inside it (e.g. schemas/orders.json)." },
            "dir": { "type": "string", "description": "The Protocol's directory. Defaults to the server's working directory." },
            "target": { "type": "string", "description": "Read the database a run on this target uses, a target arcform.yaml's `targets:` declares, as `arc run --target` does. Defaults to ARC_TARGET in the server's environment when set, else the database a run on no target uses." }
        },
        "required": ["table", "schema"]
    })
}

// ─────────────────────────────────────────────────────────────────────────────
// database_browse
// ─────────────────────────────────────────────────────────────────────────────

/// Browse a connection declared under `connections:` in `arcform.yaml`: list its tables,
/// describe one, sample a table with its parent rows, or run one read-only `SELECT` query
/// in the database's SQL or DuckDB SQL. Reads credentials from the environment and
/// `dotenv:` only; takes no secrets.
fn database_browse(args: &Value) -> ToolResult {
    use crate::database::{Limits, QueryIn, Remote, TableRef};

    let connection = required_string(args, "connection")?;
    let action = required_string(args, "do")?;
    let dir = dir_arg(args)?;

    let defaults = Limits::default();
    let rows_limit = match args.get("rows") {
        None | Some(Value::Null) => defaults.rows,
        Some(value) => value
            .as_u64()
            .filter(|&n| n >= 1)
            .ok_or_else(|| format!("`rows` must be a positive whole number, not {value}"))?,
    };
    let seconds = match args.get("seconds") {
        None | Some(Value::Null) => defaults.seconds,
        Some(value) => value
            .as_u64()
            .filter(|&n| n >= 1)
            .ok_or_else(|| format!("`seconds` must be a positive whole number, not {value}"))?,
    };
    let limits = Limits {
        rows: rows_limit,
        seconds,
        bytes: defaults.bytes,
    };

    let parse_table = |key: &str| -> std::result::Result<TableRef, String> {
        let raw = required_string(args, key)?;
        raw.parse::<TableRef>()
    };

    // Validate arguments before opening any connection.
    match action {
        "tables" => {}
        "describe" => {
            let _ = parse_table("table")?;
        }
        "sample" => {
            let _ = parse_table("table")?;
            if let Some(with_val) = args.get("with")
                && !with_val.is_null()
            {
                let items = with_val.as_array().ok_or_else(|| {
                    format!("`with` must be an array of table names, not {with_val}")
                })?;
                for item in items {
                    let raw = item.as_str().ok_or_else(|| {
                        format!("each entry in `with` must be a string, not {item}")
                    })?;
                    let _ = raw.parse::<TableRef>()?;
                }
            }
        }
        "query" => {
            let _ = required_string(args, "sql")?;
            if let Some(in_val) = args.get("in")
                && !in_val.is_null()
            {
                let _ = serde_json::from_value::<QueryIn>(in_val.clone()).map_err(|_| {
                    format!("`in` must be \"database\" or \"duckdb\", not {in_val}")
                })?;
            }
        }
        other => {
            return Err(format!(
                "`do` must be \"tables\", \"describe\", \"sample\" or \"query\", not \"{other}\""
            ));
        }
    }

    // For a Snowflake connection when `SNOWFLAKE_ADBC_DRIVER_PATH` was not already set at
    // `arc mcp` startup, delegate to a child `arc database` process given the resolved
    // driver path in its environment so `arc mcp` never mutates `std::env` after threads
    // may have started.
    let is_snowflake = crate::manifest::Manifest::load(&dir)
        .ok()
        .and_then(|m| m.connections.get(connection).map(|c| c.r#type))
        == Some(crate::connection::ConnectionType::Snowflake);
    if is_snowflake && !crate::database::snowflake::has_valid_process_snowflake_driver() {
        return database_browse_snowflake_child(args, connection, action, &dir, &limits);
    }

    let mut rotated_secret_var: Option<String> = None;
    let opened = crate::database::open_target_with(
        Some(connection),
        None,
        Some(&dir),
        None,
        seconds,
        crate::database::OpenTargetOptions {
            secret_updates: None,
            allow_env_set: false,
            warn_on_rotation: false,
            rotated_secret_out: Some(&mut rotated_secret_var),
            #[cfg(test)]
            snowflake_oauth_base: None,
            #[cfg(test)]
            assume_snowflake_driver_ready: false,
            #[cfg(test)]
            skip_extension_install: false,
        },
    )
    .map_err(|e| format_database_browse_error(connection, &e, rotated_secret_var.as_deref()))?;
    let effective_rotated = opened
        .rotated_secret_var
        .as_deref()
        .or(rotated_secret_var.as_deref());
    let rotation_notice = effective_rotated.map(|var| {
        format!(
            "Snowflake replaced the refresh token in {var}; because database_browse cannot \
             write secret updates, sign in to '{connection}' again before the next run"
        )
    });
    let attach_notice = |mut obj: Value| -> Value {
        if let (Some(notice), Some(map)) = (&rotation_notice, obj.as_object_mut()) {
            map.insert("notice".to_string(), json!(notice));
        }
        obj
    };
    let browse_err = |e: crate::database::DatabaseError| -> String {
        format_database_browse_error(connection, &e, effective_rotated)
    };

    match action {
        "tables" => {
            let tables = opened.attached.tables().map_err(&browse_err)?;
            Ok(ToolOutput::json(attach_notice(json!({ "tables": tables }))))
        }
        "describe" => {
            let table = parse_table("table")?;
            let described = opened.attached.describe(&table).map_err(&browse_err)?;
            let value = serde_json::to_value(&described).map_err(|e| e.to_string())?;
            Ok(ToolOutput::json(attach_notice(value)))
        }
        "sample" => {
            let table = parse_table("table")?;
            let mut also = Vec::new();
            if let Some(items) = args.get("with").and_then(Value::as_array) {
                for item in items {
                    let raw = item.as_str().ok_or_else(|| {
                        format!("each entry in `with` must be a string, not {item}")
                    })?;
                    also.push(raw.parse::<TableRef>()?);
                }
            }
            let tmp = crate::inspect::ScratchDir::new().map_err(|e| e.to_string())?;
            let sample = opened
                .attached
                .sample(&table, &also, tmp.path(), &limits)
                .map_err(&browse_err)?;
            let mut tables = Vec::with_capacity(sample.files.len());
            for file in &sample.files {
                let (columns, rows) =
                    crate::inspect::read_parquet_json(&file.path).map_err(|e| e.to_string())?;
                tables.push(json!({
                    "table": file.table,
                    "parents_of": file.parents_of,
                    "key_columns": file.columns,
                    "references": file.references,
                    "columns": columns,
                    "row_count": rows.len(),
                    "rows": rows,
                }));
            }
            Ok(ToolOutput::json(attach_notice(json!({
                "method": sample.method,
                "stopped_by": sample.stopped_by,
                "tables": tables,
            }))))
        }
        "query" => {
            let sql = required_string(args, "sql")?;
            let query_in = match args.get("in") {
                None | Some(Value::Null) => QueryIn::Database,
                Some(val) => serde_json::from_value::<QueryIn>(val.clone())
                    .map_err(|_| format!("`in` must be \"database\" or \"duckdb\", not {val}"))?,
            };
            let tmp = crate::inspect::ScratchDir::new().map_err(|e| e.to_string())?;
            let sample = match query_in {
                QueryIn::Database => opened.attached.query(sql, tmp.path(), &limits),
                QueryIn::DuckDb => opened.attached.query_duckdb(
                    sql,
                    opened.protocol_db.as_deref(),
                    tmp.path(),
                    &limits,
                ),
            }
            .map_err(&browse_err)?;
            let (columns, rows) = match sample.files.first() {
                Some(file) => {
                    crate::inspect::read_parquet_json(&file.path).map_err(|e| e.to_string())?
                }
                None => (Vec::new(), Vec::new()),
            };
            Ok(ToolOutput::json(attach_notice(json!({
                "in": query_in,
                "columns": columns,
                "row_count": rows.len(),
                "rows": rows,
                "stopped_by": sample.stopped_by,
            }))))
        }
        _ => unreachable!(),
    }
}

/// Format an in-process `database_browse` error, appending the Snowflake refresh-token
/// rotation notice whenever a refresh token rotated before the failure occurred.
pub(crate) fn format_database_browse_error(
    connection: &str,
    err: &crate::database::DatabaseError,
    rotated_secret_var: Option<&str>,
) -> String {
    let base = format!("database_browse ({}): {}", err.code.as_str(), err.message);
    match rotated_secret_var {
        Some(var) => format!(
            "{base} (Snowflake replaced the refresh token in {var}; because database_browse \
             cannot write secret updates, sign in to '{connection}' again before the next run)"
        ),
        None => base,
    }
}

/// Run a Snowflake `database_browse` request in a child `arc database` process that
/// receives `SNOWFLAKE_ADBC_DRIVER_PATH` in its own environment without mutating the
/// long-lived `arc mcp` process environment.
fn database_browse_snowflake_child(
    args: &Value,
    connection: &str,
    action: &str,
    dir: &Path,
    limits: &crate::database::Limits,
) -> ToolResult {
    use crate::database::{QueryIn, Sample};

    if let Some(reason) =
        crate::connection::apple_silicon_refusal(crate::connection::ConnectionType::Snowflake)
    {
        return Err(format!("database_browse (refused): {reason}"));
    }

    let offline = crate::local_assets::run_plan::offline_from_env();
    let driver_path = crate::local_assets::run_plan::ensure_snowflake_driver_path(offline)
        .map_err(|e| format!("database_browse (failed): {e}"))?;

    let tmp = crate::inspect::ScratchDir::new().map_err(|e| e.to_string())?;
    let updates_path = tmp.path().join("rotated.json");
    let data_dir = tmp.path().join("out");

    let mut cmd = std::process::Command::new(crate::shell::arc_executable());
    cmd.arg("database")
        .arg(action)
        .arg("--connection")
        .arg(connection)
        .arg("--dir")
        .arg(dir)
        .arg("--secret-updates")
        .arg(&updates_path)
        .arg("--json");
    match action {
        "tables" => {}
        "describe" => {
            cmd.arg("--").arg(required_string(args, "table")?);
        }
        "sample" => {
            cmd.arg("--into")
                .arg(&data_dir)
                .arg("--rows")
                .arg(limits.rows.to_string())
                .arg("--seconds")
                .arg(limits.seconds.to_string());
            if let Some(items) = args.get("with").and_then(Value::as_array) {
                for item in items {
                    if let Some(raw) = item.as_str() {
                        cmd.arg("--with").arg(raw);
                    }
                }
            }
            cmd.arg("--").arg(required_string(args, "table")?);
        }
        "query" => {
            let sql = required_string(args, "sql")?;
            let query_in = match args.get("in") {
                None | Some(Value::Null) => QueryIn::Database,
                Some(val) => serde_json::from_value::<QueryIn>(val.clone())
                    .map_err(|_| format!("`in` must be \"database\" or \"duckdb\", not {val}"))?,
            };
            cmd.arg("--into")
                .arg(&data_dir)
                .arg("--in")
                .arg(match query_in {
                    QueryIn::Database => "database",
                    QueryIn::DuckDb => "duckdb",
                })
                .arg("--rows")
                .arg(limits.rows.to_string())
                .arg("--seconds")
                .arg(limits.seconds.to_string())
                .arg("--")
                .arg(sql);
        }
        _ => unreachable!(),
    }
    cmd.env(
        crate::local_assets::catalogue::SNOWFLAKE_DRIVER_ENV,
        &driver_path,
    );

    let output = cmd
        .output()
        .map_err(|e| format!("database_browse (failed): could not run arc database: {e}"))?;
    let rotated =
        crate::connection::snowflake_signin::read_secret_updates(&updates_path).unwrap_or_default();
    let _ = std::fs::remove_file(&updates_path);
    let rotation_notice = (!rotated.is_empty()).then(|| {
        let vars: Vec<&str> = rotated.keys().map(String::as_str).collect();
        format!(
            "Snowflake replaced the refresh token in {}; because database_browse cannot \
             write secret updates, sign in to '{connection}' again before the next run",
            vars.join(", ")
        )
    });
    let attach_notice = |mut obj: Value| -> Value {
        if let (Some(notice), Some(map)) = (&rotation_notice, obj.as_object_mut()) {
            map.insert("notice".to_string(), json!(notice));
        }
        obj
    };

    let stdout = String::from_utf8_lossy(&output.stdout);
    let append_notice = |base: String| -> String {
        match &rotation_notice {
            Some(notice) => format!("{base} ({notice})"),
            None => base,
        }
    };
    let parsed: Value = serde_json::from_str(stdout.trim()).map_err(|_| {
        let stderr = String::from_utf8_lossy(&output.stderr);
        append_notice(format!(
            "database_browse (failed): {}",
            stderr
                .trim()
                .if_empty_or("unexpected output from arc database")
        ))
    })?;
    if !output.status.success() {
        let code = parsed["error"].as_str().unwrap_or("failed");
        let msg = parsed["message"]
            .as_str()
            .unwrap_or("Snowflake browse failed");
        return Err(append_notice(format!("database_browse ({code}): {msg}")));
    }

    match action {
        // `arc database tables --json` already serialises `{"tables": [...]}`.
        "tables" | "describe" => Ok(ToolOutput::json(attach_notice(parsed))),
        "sample" => {
            let sample: Sample = serde_json::from_value(parsed).map_err(|e| e.to_string())?;
            let mut tables = Vec::with_capacity(sample.files.len());
            for file in &sample.files {
                let (columns, rows) =
                    crate::inspect::read_parquet_json(&file.path).map_err(|e| e.to_string())?;
                tables.push(json!({
                    "table": file.table,
                    "parents_of": file.parents_of,
                    "key_columns": file.columns,
                    "references": file.references,
                    "columns": columns,
                    "row_count": rows.len(),
                    "rows": rows,
                }));
            }
            Ok(ToolOutput::json(attach_notice(json!({
                "method": sample.method,
                "stopped_by": sample.stopped_by,
                "tables": tables,
            }))))
        }
        "query" => {
            let query_in = match args.get("in") {
                None | Some(Value::Null) => QueryIn::Database,
                Some(val) => {
                    serde_json::from_value::<QueryIn>(val.clone()).unwrap_or(QueryIn::Database)
                }
            };
            let sample: Sample = serde_json::from_value(parsed).map_err(|e| e.to_string())?;
            let (columns, rows) = match sample.files.first() {
                Some(file) => {
                    crate::inspect::read_parquet_json(&file.path).map_err(|e| e.to_string())?
                }
                None => (Vec::new(), Vec::new()),
            };
            Ok(ToolOutput::json(attach_notice(json!({
                "in": query_in,
                "columns": columns,
                "row_count": rows.len(),
                "rows": rows,
                "stopped_by": sample.stopped_by,
            }))))
        }
        _ => unreachable!(),
    }
}

trait StrFallback {
    fn if_empty_or<'a>(&'a self, fallback: &'a str) -> &'a str;
}

impl StrFallback for str {
    fn if_empty_or<'a>(&'a self, fallback: &'a str) -> &'a str {
        if self.is_empty() { fallback } else { self }
    }
}

fn database_browse_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "connection": { "type": "string", "description": "The connection to browse, by its name under `connections:` in arcform.yaml." },
            "dir": { "type": "string", "description": "The Protocol's directory. Defaults to the server's working directory." },
            "do": { "type": "string", "enum": ["tables", "describe", "sample", "query"], "description": "What to do: `tables` lists tables and views, `describe` shows columns, keys, triggers and kept statistics, `sample` returns sampled rows and parent rows as JSON, and `query` runs one read-only SELECT and returns its rows as JSON." },
            "table": { "type": "string", "description": "The table (`name` or `schema.name`) for `describe` or `sample`." },
            "sql": { "type": "string", "description": "One read-only SELECT statement for `query` (or, for MongoDB with `in: \"database\"`, a JSON object `{\"collection\": \"<name>\", \"pipeline\": [...]}` holding a read-only aggregation pipeline)." },
            "with": { "type": "array", "items": { "type": "string" }, "description": "Extra tables to follow candidate links for when `do` is `sample`." },
            "in": { "type": "string", "enum": ["database", "duckdb"], "description": "Where `query` runs: `database` (default, in the database's SQL) or `duckdb` (DuckDB SQL naming the connection and the Protocol's own tables)." },
            "rows": { "type": "integer", "minimum": 1, "description": "The most rows `sample` or `query` returns. Defaults to 1000." },
            "seconds": { "type": "integer", "minimum": 1, "description": "Time limit in seconds. Defaults to 10." }
        },
        "required": ["connection", "do"]
    })
}

// ─────────────────────────────────────────────────────────────────────────────
// sql_query
// ─────────────────────────────────────────────────────────────────────────────

/// The rows SELECT statements return from the Protocol's database, as `arc sql
/// query` prints them. The database is opened read-only, and a text holding
/// anything but SELECTs is refused before any of it runs.
fn sql_query(args: &Value) -> ToolResult {
    let sql = required_string(args, "sql")?;
    let dir = dir_arg(args)?;
    let limit = match args.get("limit") {
        None | Some(Value::Null) => 100,
        Some(value) => value
            .as_u64()
            .and_then(|n| usize::try_from(n).ok())
            .ok_or_else(|| format!("`limit` must be a whole number, not {value}"))?,
    };
    let target = target_arg(args)?;
    crate::inspect::query(&dir, sql, limit, target.as_deref())
        .map(ToolOutput::json)
        .map_err(|e| e.to_string())
}

fn sql_query_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "sql": { "type": "string", "description": "One or more SELECT statements, separated by `;`." },
            "dir": { "type": "string", "description": "The Protocol's directory. Defaults to the server's working directory." },
            "limit": { "type": "integer", "minimum": 0, "maximum": 100000, "description": "The most rows returned for each statement. Defaults to 100; at most 100000." },
            "target": { "type": "string", "description": "Read the database a run on this target uses, a target arcform.yaml's `targets:` declares, as `arc run --target` does. Defaults to ARC_TARGET in the server's environment when set, else the database a run on no target uses." }
        },
        "required": ["sql"]
    })
}

/// The tools native to `arc`.
pub(super) fn tools() -> Vec<ToolDef> {
    vec![
        ToolDef {
            name: "protocol_run",
            description: "Run an arc Protocol and return its live Protocol+Run contract (protocol, engine, params, assets, per-step outcome; a failed step's error sits in status.error and a failed run's error in run.error). A file beside arcform.yaml that may be a copy a synced drive set aside, which the run did not read, is named with its warning in run.protocol.possible_copies.",
            input_schema: protocol_run_schema,
            handler: protocol_run,
            annotations: Annotations::RUNS,
        },
        ToolDef {
            name: "operator_describe",
            description: "Emit an operator's `with:` JSON Schema for authoring — or list the operator catalog when called with no operator.",
            input_schema: operator_describe_schema,
            handler: operator_describe,
            annotations: Annotations::READ_ONLY,
        },
        ToolDef {
            name: "operator_check",
            description: "Validate an operator's `with:` block against both its JSON Schema and its typed config parser without writing or running anything. Accepts a bare name (`parquet_export`) or a versioned reference (`parquet_export@1`), returning `{ valid, faults, assets }` with resolved reads and produces assets when valid.",
            input_schema: operator_check_schema,
            handler: operator_check,
            annotations: Annotations::READ_ONLY,
        },
        ToolDef {
            name: "step_describe",
            description: "Describe one operator step of a Protocol, as `arc step describe` does: the operator's description, the path or columns the step names for each role, and for each value the operator takes, the value the step sets, the value in force when it runs and any bound worked out on the data the step reads (with the step that writes the input and whether a run would run it now, and the run's refusal sentence when a set value is past its bound). Runs nothing, evaluates no precondition and writes nothing.",
            input_schema: step_describe_schema,
            handler: step_describe,
            annotations: Annotations::READ_ONLY,
        },
        ToolDef {
            name: "operation_describe",
            description: "List the SQL operations and explorer-facing operators arc holds when called with no operation — or describe one operation or operator (its `kind`, `stage`, what it does, what its step reads and writes by role, its `parameters` JSON Schema, and on operators its `version` and complete `with_schema`) by its name.",
            input_schema: operation_describe_schema,
            handler: operation_describe,
            annotations: Annotations::READ_ONLY,
        },
        ToolDef {
            name: "operation_search",
            description: "Find the SQL operations and explorer-facing operators a text names, best first: by title, long name, another tool's word for it (such as `keep only`, `fill_null` or `write_parquet`) or its sentence. Each hit gives its long name, kind (`operation` for a SQL step recorded via `operation_record`, or `operator` for an `op:` step recorded via `operator_record`), title, tier (1 best, 6 a sentence match) and what matched, with the alias's word and tool for an alias.",
            input_schema: operation_search_schema,
            handler: operation_search,
            annotations: Annotations::READ_ONLY,
        },
        ToolDef {
            name: "operation_record",
            description: "Record an SQL operation as a new step at the end of a Protocol, from its long name, the table it is applied to, the step's name and its arguments (and optional `secrets` declared under top-level `secrets:`). Writes a generated model and the step naming it; runs nothing.",
            input_schema: operation_record_schema,
            handler: operation_record,
            annotations: Annotations::WRITES,
        },
        ToolDef {
            name: "operation_update",
            description: "Update an existing generated SQL operation step in place, rewriting its model file and updating `extensions:`, `secrets:`, and `description:` in `arcform.yaml` without moving the step or disturbing surrounding comments. Refuses steps not recorded as an operation or hand-edited away from their `-- operation:` record (`as_recorded == false`), and records snapshots in local history. Runs nothing.",
            input_schema: operation_update_schema,
            handler: operation_update,
            annotations: Annotations::EDITS,
        },
        ToolDef {
            name: "operation_read",
            description: "Answer what a step of a Protocol was recorded as: the operation, `on`, `reads` and `arguments` it was recorded with, as operation_record takes them, read from the record its generated model carries, with `as_recorded` saying whether the model is still the SQL arc writes for that record (false after a hand edit under the header). A step not recorded as an operation answers `operation` null. Reads the Protocol's files; writes nothing and runs nothing.",
            input_schema: operation_read_schema,
            handler: operation_read,
            annotations: Annotations::READ_ONLY,
        },
        ToolDef {
            name: "operator_record",
            description: "Record an operator step (a fetch, an entity resolution, an embedding, an export) as a new step at the end of a Protocol, from the operator's name or versioned reference (e.g. `parquet_export@1`), the step's name and its `with:` block. The `with:` is checked against both the operator's JSON Schema and its typed config parser, and a block that does not fit is refused naming the fault, with the Protocol untouched. Writes the step; runs nothing.",
            input_schema: operator_record_schema,
            handler: operator_record,
            annotations: Annotations::WRITES,
        },
        ToolDef {
            name: "operator_update",
            description: "Update an existing operator step's `with:` block (and optionally its `description:`) in place, preserving surrounding manifest comments and sibling steps. Validates `with:` against both the step's operator JSON Schema and typed config parser before writing, and records the change in history. Omit `description` to keep any existing one, pass a string to set or replace it, or pass `null` to clear it (deleting the key when it has its own line in a block mapping, or setting it to `null` otherwise). Runs nothing.",
            input_schema: operator_update_schema,
            handler: operator_update,
            annotations: Annotations::EDITS,
        },
        ToolDef {
            name: "protocol_edit",
            description: "Make one edit to a Protocol's arcform.yaml, as `arc edit-protocol` does: replace a value, rewrite one fragment of it, add a key, append a sequence item, delete an element or reorder a sequence (moving a step by name to before or after another named step, or by index), addressed by a path such as `steps[2].command`, or `steps[name=load].command` for the step named `load` wherever it stands, looked up in the file as it is edited. The edit is applied to the file's bytes, so every byte it does not target survives (comments, key order, quoting), and is checked by the loader before anything is written; one that does not apply or does not load is refused with the file untouched. The state replaced is kept in history. Returns the edited Protocol's steps. Runs nothing.",
            input_schema: protocol_edit_schema,
            handler: protocol_edit,
            annotations: Annotations::EDITS,
        },
        ToolDef {
            name: "run_checks",
            description: "Read how a run's checks fared, from its run log: `outcome`, `status` (passed, warned or failed), `checks_summary`, every check with its `risk`, `severity`, `success`, `rows_returned`, `sample` rows and `sample_columns` (and `error` when its query did not run), every measure under the step that took it, and `notify`, how the webhook went. The newest run's unless `run` names one. Read a failed or warned check's risk and sample to see what is wrong in the data or the Protocol. Changes nothing.",
            input_schema: run_checks_schema,
            handler: run_checks,
            annotations: Annotations::READ_ONLY,
        },
        ToolDef {
            name: "history_list",
            description: "List the recorded states of a Protocol's arcform.yaml, or with `file` of one file beside it, oldest first: each entry's `id`, `kind` (save, checkpoint or unsaved), `at`, `bytes` and `way` arc was reached by. The ids are what history_show and history_restore take. Changes nothing.",
            input_schema: history_list_schema,
            handler: history_list,
            annotations: Annotations::READ_ONLY,
        },
        ToolDef {
            name: "history_show",
            description: "Read the recorded contents of one history_list entry for a Protocol's arcform.yaml, or with `file` for that one file beside it, returning `id`, `file` and `content` (the exact bytes recorded). Inspect a version before rolling back with history_restore. Changes nothing.",
            input_schema: history_show_schema,
            handler: history_show,
            annotations: Annotations::READ_ONLY,
        },
        ToolDef {
            name: "history_restore",
            description: "Roll a Protocol's arcform.yaml, or with `file` that one file alone, back to the state a history_list entry recorded. The state being replaced is kept in history first, so a restore can itself be undone. A restored spec that no longer loads is restored all the same and says so in `note`.",
            input_schema: history_restore_schema,
            handler: history_restore,
            annotations: Annotations::EDITS,
        },
        ToolDef {
            name: "sql_recognise",
            description: "Answer what arc reads one SQL statement as: the operation arc holds that it is, with `operation`, `on` and `arguments` as operation_record takes them, or `operation` null when it is none. Read from DuckDB's own parse; writes no file and runs nothing.",
            input_schema: sql_recognise_schema,
            handler: sql_recognise,
            annotations: Annotations::READ_ONLY,
        },
        ToolDef {
            name: "sql_record",
            description: "Record one SQL statement as a new step at the end of a Protocol. A statement sql_recognise reads as an operation is recorded as the step operation_record writes for it; any other statement DuckDB parses is recorded as a SQL step, whose model has no `-- generated:` line, so arc does not rewrite it: for a SELECT the model's first line is `CREATE OR REPLACE TABLE \"<name>\" AS` and the statement as typed follows it, so the step makes a table of its name when it runs. Writes the step; runs nothing.",
            input_schema: sql_record_schema,
            handler: sql_record,
            annotations: Annotations::WRITES,
        },
        ToolDef {
            name: "sql_rewrite",
            description: "Rewrite an existing SQL step's model in place from new SQL; the step keeps its name, its place in arcform.yaml and its file. A statement sql_recognise reads as an operation (including one preceded by leading `LOAD` lines matching the operation's own extensions) is written as that operation's generated model, header and operation record included, and syncs the operation's own `extensions:` on the step in arcform.yaml while keeping any user-declared extensions. Any other statement, an edit past what the step's operation covers among them, makes the file the explorer's own SQL with no `-- generated:` line (a SELECT behind `CREATE OR REPLACE TABLE \"<step>\" AS`), leaving `step.extensions` intact; any other script of several statements (including one with unrelated leading `LOAD` lines) is written as typed. A `check:` or `measure:` step's file is rewritten in place as typed, once it parses as one query, with no header or table line; the result's `kind` is `check`, `measure` or `sql`. DuckDB parses the SQL first; the text the file held is kept in history. Runs nothing.",
            input_schema: sql_rewrite_schema,
            handler: sql_rewrite,
            annotations: Annotations::EDITS,
        },
        ToolDef {
            name: "protocol_create",
            description: "Make a new Protocol in a directory, as `arc create-protocol` does: writes arcform.yaml with no steps, and the .gitignore and .gitattributes beside it. Refuses a directory that already holds an arcform.yaml and leaves it as it was. Runs nothing.",
            input_schema: protocol_create_schema,
            handler: protocol_create,
            annotations: Annotations::WRITES,
        },
        ToolDef {
            name: "protocol_read",
            description: "Read a Protocol without running it, as `arc protocol read --json` does: each step's kind, resolved operator, per-statement SQL lineage, reads, creates, changes and declared dependencies, plus the pipeline's assets and any graph warnings. Refuses the same defects `arc run` refuses before running; runs no step, opens no database and writes nothing.",
            input_schema: protocol_read_schema,
            handler: protocol_read,
            annotations: Annotations::READ_ONLY,
        },
        ToolDef {
            name: "protocol_spec",
            description: "Read a Protocol's `arcform.yaml` (and with `models: true`, the SQL text of each model, check, measure and hook file it references) without running anything or opening a database, as `arc protocol spec --json` does. Returns the raw `yaml` and parsed `spec` (or `error` when the spec fails to parse or validate), so it works before the first run and even when the spec has an error to fix. Changes nothing.",
            input_schema: protocol_spec_schema,
            handler: protocol_spec,
            annotations: Annotations::READ_ONLY,
        },
        ToolDef {
            name: "protocol_write_file",
            description: "Write one file of a Protocol, as `arc protocol write-file` does: a table's schema (schemas/<name>.json, JSON), a chart (charts/<name>.yaml, YAML with one `plot` at its top level), a dashboard (dashboards/<name>.yaml, YAML holding a `plot`, or arranging charts by name with `chart: <name>` entries in a `hconcat` or `vconcat` list), a check query (checks/<name>.sql, one SQL query returning failing rows in DuckDB SQL or a non-DuckDB dialect declared in `arcform.yaml`) or README.md. panels/ is kept for the Panel and refused. The file is written whole, replacing one already there, and the state it replaces is kept in its history. A path outside the Protocol's folder, any other place and content that does not read as its kind are refused with nothing written; report.md has a tool of its own, report_write. Runs nothing.",
            input_schema: protocol_write_file_schema,
            handler: protocol_write_file,
            annotations: Annotations::EDITS,
        },
        ToolDef {
            name: "report_write",
            description: "Validate and write the Protocol's bound Markdown report (report.md, or the path in arcform.yaml's `report:` field), as `arc report write` does: writes your `prose` verbatim with no static sections appended. Validates YAML frontmatter, `{{ measures.<step>.<col> }}`, `{{ tables.<table>... }}`, `{{ run.<field> }}`, `{{ table(...) }}`, `![alt](charts/<name>.yaml)` chart embeds, and `<!-- guard: <check> -->` narrative guards against the latest green run and database before writing. Refuses syntax, stale-edit, missing-run, chart or binding errors with nothing written; a failing `severity: warn` guard writes the report and reports the guard warning in `warnings` and `failed_guards`. Replaces an existing report and keeps what it replaces in local history. Runs nothing.",
            input_schema: report_write_schema,
            handler: report_write,
            annotations: Annotations::EDITS,
        },
        ToolDef {
            name: "report_check",
            description: "Validate the Protocol's bound Markdown report (report.md, or the path in arcform.yaml's `report:` field) against its latest run, database and charts, as `arc report check` does. Checks syntax, value bindings, table directives, chart embeds, stale edits and narrative guards without writing any file or running any step. Returns `ok`, checked counts, line-numbered `diagnostics` and `failed_guards`.",
            input_schema: report_check_schema,
            handler: report_check,
            annotations: Annotations::READ_ONLY,
        },
        ToolDef {
            name: "chart_check",
            description: "Check each chart (charts/<name>.yaml) and dashboard (dashboards/<name>.yaml) of a Protocol against what the Protocol makes, as `arc chart check` does. A mark's `data.from` must be a key of the file's own `data:` (for a dashboard, also of a chart it names) or a table in the Protocol's database, and a channel written as a bare string (`x: name`) must be a column of that table; marks nested under `hconcat`/`vconcat` are checked too. A dashboard's `chart: <name>` entry must name a file charts/<name>.yaml. Not checked: object-valued channels (expressions and aggregates), a `data:` that is a bare string, and three-part `catalog.schema.table` names. A file that is not YAML, a chart with no `plot` at its top level, and a dashboard with no `plot` that names no chart are reported as findings. Returns `clean` and, for each file, its `findings` as plain sentences. Files under panels/, from a Protocol written before charts/ and dashboards/, are checked as dashboards and listed in `to_move` with where chart_move_panels would put them (Brightfield v0.1.9 and earlier draw only panels/, so move them only for a newer Brightfield). Before the Protocol has run there is no database, so a table is checked against the relations its steps produce and columns are not checked. Opens the database read-only. protocol_write_file reports the same findings as `warnings` when it writes a chart or dashboard.",
            input_schema: chart_check_schema,
            handler: chart_check,
            annotations: Annotations::READS_OPEN,
        },
        ToolDef {
            name: "chart_render",
            description: "Draw a chart (charts/<name>.yaml) or dashboard (dashboards/<name>.yaml) of a Protocol with Brightfield, once in light and once in dark, and return the pictures as images, as `arc chart render` does, so you can look at what you composed before handing it over. chart_check says whether the names in the file exist; this shows whether it reads. Returns `pictures`, each one's `theme` and `path` (PNG files under build/.arcform/renders/, replaced by the next render), in the order of the images, and `warnings`, what Brightfield said it could not draw. The Protocol must have run; the picture reads the database a run on no target uses. Needs a Brightfield release after v0.1.10 on PATH or at BRIGHTFIELD_BIN, and a GPU; without them the call fails saying so.",
            input_schema: chart_render_schema,
            handler: chart_render,
            annotations: Annotations::WRITES,
        },
        ToolDef {
            name: "chart_move_panels",
            description: "Move each file under panels/ of a Protocol written before charts/ and dashboards/ to dashboards/ under the same name, as `arc chart move-panels` does, so panels/ is left for the Panel. Brightfield draws dashboards/ from its first release after v0.1.9; v0.1.9 and earlier draw only panels/, so move only for a user with a newer Brightfield. Each moved file is recorded in its history, and panels/ is removed once empty. Refused with nothing moved when a name is already taken in dashboards/. Returns `moved`, each move's `from` and `to`. Runs nothing.",
            input_schema: chart_move_panels_schema,
            handler: chart_move_panels,
            annotations: Annotations::EDITS,
        },
        ToolDef {
            name: "table_describe",
            description: "Describe a table or view in a Protocol's database: its row count, each column's name, type and null count, and up to five rows as arrays of values in the order of the columns. A bare name is the table in main, or the one schema that holds it; `schema.table` names another. Opens the database read-only and never writes it; a view may read the files and URLs it names, but no extension is installed for it. A database the Protocol has not made yet is refused, and so is one another process holds.",
            input_schema: table_describe_schema,
            handler: table_describe,
            annotations: Annotations::READS_OPEN,
        },
        ToolDef {
            name: "table_profile",
            description: "Profile a table or view in a Protocol's database with FineType: the type of each column (`format` json), or a JSON Schema its rows pass (`format` json-schema, which protocol_write_file can save as schemas/<name>.json). Up to `sample_size` rows (100 by default) are copied to a temporary CSV outside the Protocol and `finetype profile` is run over it; for `json`, `table` and `rows_profiled` are added to what FineType gives, and `json-schema` returns FineType's schema with an `$id` naming the table. A table with no rows says so for `json` and is refused for `json-schema`, which has nothing to infer a schema from. Opens the database read-only; needs finetype on PATH at the version arc requires.",
            input_schema: table_profile_schema,
            handler: table_profile,
            annotations: Annotations::READS_OPEN,
        },
        ToolDef {
            name: "table_validate",
            description: "Validate a table or view in a Protocol's database against a JSON Schema file of the Protocol, in DuckDB with FineType's extension (loaded from FINETYPE_DUCKDB_EXT when set, else DuckDB's community finetype extension on first use). Returns `valid` and, for each column, `total`, `rejects` and a `sample_message`; rejected rows give `valid` false, not an error. A schema outside the Protocol's folder is refused. Opens the database read-only.",
            input_schema: table_validate_schema,
            handler: table_validate,
            annotations: Annotations::READS_OPEN,
        },
        ToolDef {
            name: "sql_query",
            description: "Run SELECT statements against a Protocol's database and return, for each, its columns and types and up to `limit` rows (100 by default, at most 100000) as arrays of values in the order of the columns, with `capped`, `rows_held_back` and `rows_held_back_exact` saying when more rows were there. Each statement runs once in a bounded pass, counting up to 100000 rows past `limit`; `rows_held_back_exact` is false when the count stops at that bound (making `rows_held_back` a lower bound) or when counting fails after the returned rows are fetched (leaving `rows_held_back` null with `rows_held_back_error` explaining why while keeping the rows). Before anything runs, DuckDB reads the whole text, and a text holding anything but SELECTs is refused whole. A statement that fails while fetching its rows gives `{statement, error}` in its place and the others are kept. The SQL may read files and URLs it names; the database is opened read-only and never written. `keep` says how to record a query as a step: the `arc sql record` command, or the sql_record tool.",
            input_schema: sql_query_schema,
            handler: sql_query,
            annotations: Annotations::READS_OPEN,
        },
        ToolDef {
            name: "database_browse",
            description: "Browse a database connection declared under `connections:` in arcform.yaml without a run, mirroring `arc database tables`, `describe`, `sample` and `query`. Always attaches read-only and reads credentials from the process environment and the Protocol's `dotenv:` files only (takes no secrets). `tables` lists tables and views with columns and estimates; `describe` shows columns, keys, triggers and kept statistics without reading rows; `sample` returns sampled rows and matching parent rows as JSON; `query` runs one read-only SELECT either inside the database (`in`: `database`) or in DuckDB SQL over the connection and the Protocol's own tables (`in`: `duckdb`) and returns its rows as JSON.",
            input_schema: database_browse_schema,
            handler: database_browse,
            annotations: Annotations::READS_OPEN,
        },
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    // The tools that read a Protocol's database or run logs take `target`, and read the
    // database a run on it uses; a target that is not a string is refused by name.
    #[test]
    fn the_reading_tools_take_a_target() {
        for schema in [
            table_describe_schema(),
            table_profile_schema(),
            table_validate_schema(),
            sql_query_schema(),
            chart_check_schema(),
            step_describe_schema(),
            run_checks_schema(),
            report_write_schema(),
            report_check_schema(),
        ] {
            assert_eq!(schema["properties"]["target"]["type"], "string", "{schema}");
        }
        assert!(
            chart_move_panels_schema()["properties"]
                .get("target")
                .is_none(),
            "moving panels reads no database"
        );

        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("arcform.yaml"),
            "name: p\ndb: run.duckdb\ntargets:\n  prod:\n    db: prod.duckdb\nsteps: []\n",
        )
        .unwrap();
        crate::scratch_duckdb::open(&dir.path().join("run.duckdb"))
            .unwrap()
            .execute_batch("CREATE TABLE t AS SELECT 'none' AS label")
            .unwrap();
        crate::scratch_duckdb::open(&dir.path().join("prod.duckdb"))
            .unwrap()
            .execute_batch("CREATE TABLE t AS SELECT 'prod' AS label")
            .unwrap();
        let d = dir.path().display().to_string();
        let label = |target: Value| {
            let answer =
                sql_query(&json!({ "sql": "SELECT label FROM t", "dir": d, "target": target }))
                    .unwrap()
                    .structured
                    .unwrap();
            answer["results"][0]["rows"][0][0].clone()
        };
        assert_eq!(label(json!("prod")), json!("prod"));
        let described =
            table_describe(&json!({ "table": "t", "dir": d, "target": "prod" })).unwrap();
        assert_eq!(described.structured.unwrap()["row_count"], 1);

        let err = sql_query(&json!({ "sql": "SELECT 1", "dir": d, "target": 7 })).unwrap_err();
        assert!(err.contains("`target` must be a string"), "{err}");
        let err = sql_query(&json!({ "sql": "SELECT 1", "dir": d, "target": "qa" })).unwrap_err();
        assert!(err.contains("'qa' is not declared"), "{err}");
    }

    #[test]
    fn operator_describe_lists_the_catalog() {
        let result = operator_describe(&json!({})).expect("listing succeeds");
        let operators = result.structured.as_ref().unwrap()["operators"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|v| v.as_str())
            .map(str::to_string)
            .collect::<Vec<_>>();
        assert!(operators.contains(&"parquet_export".to_string()));
        assert!(operators.contains(&"finetype_validate".to_string()));
    }

    #[test]
    fn operator_describe_emits_a_with_schema() {
        let result =
            operator_describe(&json!({ "operator": "http_fetch" })).expect("describe succeeds");
        let schema = result.structured.expect("a structured schema");
        assert_eq!(schema["type"], "object");
        assert!(schema["properties"]["url"].is_object());
        assert!(schema["properties"]["out"].is_object());
        let required: Vec<&str> = schema["required"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|v| v.as_str())
            .collect();
        assert!(required.contains(&"url") && required.contains(&"out"));
    }

    #[test]
    fn operator_describe_unknown_operator_errors() {
        let err = operator_describe(&json!({ "operator": "nope" })).unwrap_err();
        assert!(err.contains("unknown operator"), "message: {err}");
    }

    #[test]
    fn operator_check_returns_assets_on_valid_and_faults_on_invalid() {
        let ok = operator_check(&json!({
            "operator": "parquet_export@1",
            "with": { "input": "orders", "dest": "build/orders.parquet" }
        }))
        .expect("valid check succeeds");
        let structured = ok.structured.expect("structured result");
        assert_eq!(structured["valid"], true);
        assert_eq!(structured["faults"], json!([]));
        assert_eq!(
            structured["assets"],
            json!({
                "reads": [{ "name": "orders", "kind": "table" }],
                "produces": [{ "name": "build/orders.parquet", "kind": "file" }],
            })
        );

        let bad = operator_check(&json!({
            "operator": "dlt@1",
            "with": { "source": {}, "out": "out.jsonl" }
        }))
        .expect("semantic fault is a structured result");
        let bad_body = bad.structured.expect("structured result");
        assert_eq!(bad_body["valid"], false);
        assert!(bad_body["assets"].is_null());
        assert!(
            bad_body["faults"][0]["message"]
                .as_str()
                .is_some_and(|m| m.contains("base_url")),
            "{bad_body}"
        );

        let err = operator_check(&json!({
            "operator": "parquet_export@99",
            "with": {}
        }))
        .unwrap_err();
        assert!(err.contains("not satisfied"), "message: {err}");

        let err = operator_check(&json!({
            "operator": "parquet_export",
            "with": "not-an-object"
        }))
        .unwrap_err();
        assert!(err.contains("must be an object"), "message: {err}");
    }

    #[test]
    fn step_describe_refuses_missing_or_non_string_arguments() {
        for args in [json!({}), json!({ "step": null })] {
            let err = step_describe(&args).unwrap_err();
            assert!(err.contains("`step` is required"), "message: {err}");
        }
        let err = step_describe(&json!({ "step": 7 })).unwrap_err();
        assert!(
            err.contains("`step` must be a string, not 7"),
            "message: {err}"
        );
        let err = step_describe(&json!({ "step": "project", "dir": 7 })).unwrap_err();
        assert!(
            err.contains("`dir` must be a string, not 7"),
            "message: {err}"
        );
    }

    #[test]
    fn operation_describe_lists_each_operation_under_one_key() {
        for args in [json!({}), json!({ "operation": null })] {
            let result = operation_describe(&args).expect("listing succeeds");
            let listed = result.structured.as_ref().expect("a structured listing");
            let object = listed.as_object().expect("the listing is an object");
            assert_eq!(object.len(), 1, "one key only: {listed}");
            let entries = object["operations"]
                .as_array()
                .expect("an array of entries");
            assert!(!entries.is_empty(), "the catalogue holds an operation");
            for entry in entries {
                let keys: Vec<&str> = entry
                    .as_object()
                    .unwrap()
                    .keys()
                    .map(String::as_str)
                    .collect();
                assert_eq!(
                    keys,
                    [
                        "aliases",
                        "kind",
                        "long_name",
                        "sentence",
                        "stage",
                        "summary",
                        "title"
                    ],
                    "entry: {entry}"
                );
            }
            let long_names: Vec<&str> = entries
                .iter()
                .filter_map(|e| e["long_name"].as_str())
                .collect();
            assert!(
                long_names.contains(&"filter-rows"),
                "listed: {long_names:?}"
            );
            assert!(
                long_names.contains(&"parquet_export"),
                "listed: {long_names:?}"
            );
            for internal in ["html_link_discover", "ducklake_write", "lake_descriptor"] {
                assert!(
                    !long_names.contains(&internal),
                    "internal operator `{internal}` listed: {long_names:?}"
                );
            }
        }
    }

    #[test]
    fn operation_describe_returns_the_catalogues_description() {
        let result =
            operation_describe(&json!({ "operation": "filter-rows" })).expect("describe succeeds");
        let described = result.structured.expect("a structured description");
        assert_eq!(described["long_name"], "filter-rows");
        assert!(described["reads"].is_array(), "described: {described}");
        assert!(described["writes"].is_array(), "described: {described}");
        assert!(
            described.get("applied_to").is_none(),
            "described: {described}"
        );
        assert_eq!(described["parameters"]["required"], json!(["where"]));
        // The text an MCP client shows is the same document.
        let from_text: Value = serde_json::from_str(&result.text).expect("text is JSON");
        assert_eq!(from_text, described);
    }

    #[test]
    fn operation_describe_unknown_operation_errors_naming_it() {
        let err = operation_describe(&json!({ "operation": "nope" })).unwrap_err();
        assert!(err.contains("`nope`"), "message: {err}");
        assert!(
            err.contains("no operation or operator called"),
            "message: {err}"
        );
    }

    #[test]
    fn operation_describe_refuses_an_operation_that_is_not_a_string() {
        let err = operation_describe(&json!({ "operation": ["filter-rows"] })).unwrap_err();
        assert!(err.contains("must be a string"), "message: {err}");
        assert!(err.contains("[\"filter-rows\"]"), "message: {err}");
    }

    #[test]
    fn operation_search_answers_the_search_under_one_key() {
        let result = operation_search(&json!({ "text": "keep only" })).expect("search succeeds");
        let found = result.structured.as_ref().expect("a structured answer");
        assert_eq!(
            found,
            &json!({ "operations": crate::words::search_json("keep only") })
        );
        assert!(
            found["operations"].as_array().unwrap().contains(&json!({
                "long_name": "filter-rows",
                "kind": "operation",
                "title": "Filter rows",
                "tier": 3,
                "matched": "alias",
                "word": "Keep Only",
            })),
            "{found}"
        );
        let from_text: Value = serde_json::from_str(&result.text).expect("text is JSON");
        assert_eq!(&from_text, found);

        let op_result =
            operation_search(&json!({ "text": "parquet export" })).expect("search succeeds");
        let op_found = op_result.structured.as_ref().expect("a structured answer");
        assert_eq!(op_found["operations"][0]["long_name"], "parquet_export");
        assert_eq!(op_found["operations"][0]["kind"], "operator");
    }

    #[test]
    fn operation_search_with_no_hit_answers_an_empty_list() {
        let result = operation_search(&json!({ "text": "zzzzqqqq" })).expect("search succeeds");
        assert_eq!(result.structured, Some(json!({ "operations": [] })));
    }

    #[test]
    fn operation_search_refuses_a_missing_or_non_string_text() {
        for args in [json!({}), json!({ "text": null })] {
            let err = operation_search(&args).unwrap_err();
            assert!(err.contains("`text` is required"), "message: {err}");
        }
        let err = operation_search(&json!({ "text": ["filter"] })).unwrap_err();
        assert!(err.contains("must be a string"), "message: {err}");
    }

    #[test]
    fn operation_record_refuses_a_request_missing_a_key_or_of_the_wrong_shape() {
        let dir = tempfile::tempdir().unwrap();
        let request = json!({
            "dir": dir.path().to_str().unwrap(),
            "operation": "filter-rows",
            "on": "orders",
            "name": "big_orders",
            "arguments": { "where": "amount > 100" },
        });
        let refusals = [
            ("operation", Value::Null, "`operation` is required"),
            ("on", json!(null), "`on` is required"),
            (
                "name",
                json!(["big_orders"]),
                "`name` must be a string, not [\"big_orders\"]",
            ),
            (
                "arguments",
                json!("where=amount > 100"),
                "`arguments` must be an object",
            ),
            ("dir", json!(7), "`dir` must be a string, not 7"),
            ("on", json!(7), "`on` must be a string, not 7"),
            (
                "reads",
                json!(["orders"]),
                "`reads` must be an object of each role the operation reads, not [\"orders\"]",
            ),
        ];
        for (key, value, message) in refusals {
            let mut args = request.clone();
            if value.is_null() && key == "operation" {
                args.as_object_mut().unwrap().remove(key);
            } else {
                args[key] = value;
            }
            let err = operation_record(&args).unwrap_err();
            assert!(err.contains(message), "{key}: {err}");
        }
        assert_eq!(
            std::fs::read_dir(dir.path()).unwrap().count(),
            0,
            "a refused request wrote into the directory"
        );
    }

    #[test]
    fn operator_record_refuses_arguments_of_the_wrong_shape_before_anything_is_read() {
        let base = json!({ "operator": "http_fetch", "name": "x", "with": {} });
        for (key, value, message) in [
            ("dir", json!(7), "`dir` must be a string, not 7"),
            ("with", json!("text"), "`with` must be an object"),
            ("with", Value::Null, "`with` is required"),
            (
                "description",
                json!(3),
                "`description` must be a string, not 3",
            ),
            ("operator", json!(null), "`operator` is required"),
        ] {
            let mut args = base.clone();
            args[key] = value;
            let err = operator_record(&args).unwrap_err();
            assert!(err.contains(message), "{key}: {err}");
        }
    }

    #[test]
    fn operator_update_refuses_arguments_of_the_wrong_shape_before_anything_is_read() {
        let base = json!({ "step": "export", "with": {} });
        for (key, value, message) in [
            ("dir", json!(7), "`dir` must be a string, not 7"),
            ("step", json!(null), "`step` is required"),
            ("with", json!("text"), "`with` must be an object"),
            ("with", Value::Null, "`with` is required"),
            (
                "description",
                json!(3),
                "`description` must be a string or null, not 3",
            ),
        ] {
            let mut args = base.clone();
            args[key] = value;
            let err = operator_update(&args).unwrap_err();
            assert!(err.contains(message), "{key}: {err}");
        }
    }

    #[test]
    fn sql_record_refuses_a_dir_that_is_not_a_string() {
        // Not the server's working directory: a mistyped `dir` is refused by name
        // before anything is read or written.
        let err = sql_record(&json!({
            "dir": 7,
            "sql": "SELECT 1 AS one",
            "name": "one",
        }))
        .unwrap_err();
        assert!(
            err.contains("`dir` must be a string, not 7"),
            "message: {err}"
        );
    }

    #[test]
    fn parse_params_accepts_objects_and_arrays() {
        let from_object = parse_params(Some(&json!({ "threshold": "25", "n": 3 }))).unwrap();
        assert!(from_object.contains(&("threshold".to_string(), "25".to_string())));
        assert!(from_object.contains(&("n".to_string(), "3".to_string())));

        let from_array = parse_params(Some(&json!(["date=2026-07-25"]))).unwrap();
        assert_eq!(
            from_array,
            vec![("date".to_string(), "2026-07-25".to_string())]
        );

        assert_eq!(parse_params(None).unwrap(), Vec::new());
        assert!(parse_params(Some(&json!("nope"))).is_err());
    }

    #[test]
    fn parse_params_refuses_a_key_the_command_line_cannot_carry() {
        let err = parse_params(Some(&json!({ "a=b": "c" }))).unwrap_err();
        assert!(err.contains("`a=b`"), "{err}");
        let err = parse_params(Some(&json!({ "": "c" }))).unwrap_err();
        assert!(err.contains("``"), "{err}");
        let err = parse_params(Some(&json!(["=c"]))).unwrap_err();
        assert!(err.contains("`=c`"), "{err}");
    }

    #[test]
    fn strip_ansi_drops_escape_sequences_and_keeps_the_text() {
        assert_eq!(
            strip_ansi("\u{1b}[2m[hook]\u{1b}[0m \u{1b}[1;31msetup\u{1b}[0m ...\nplain"),
            "[hook] setup ...\nplain"
        );
    }

    #[test]
    fn report_tools_refuse_missing_or_non_string_arguments() {
        let err = report_write(&json!({})).unwrap_err();
        assert!(err.contains("`prose` is required"), "{err}");
        let err = report_write(&json!({ "prose": 7 })).unwrap_err();
        assert!(err.contains("`prose` must be a string, not 7"), "{err}");
        let err = report_write(&json!({ "prose": "hi", "dir": 7 })).unwrap_err();
        assert!(err.contains("`dir` must be a string, not 7"), "{err}");
        let err = report_write(&json!({ "prose": "hi", "target": 7 })).unwrap_err();
        assert!(err.contains("`target` must be a string, not 7"), "{err}");
        let err = report_check(&json!({ "dir": 7 })).unwrap_err();
        assert!(err.contains("`dir` must be a string, not 7"), "{err}");
        let err = report_check(&json!({ "target": 7 })).unwrap_err();
        assert!(err.contains("`target` must be a string, not 7"), "{err}");
    }

    #[test]
    fn dir_arg_defaults_to_dot_and_refuses_non_string() {
        assert_eq!(dir_arg(&json!({})).unwrap(), PathBuf::from("."));
        assert_eq!(
            dir_arg(&json!({ "dir": null })).unwrap(),
            PathBuf::from(".")
        );
        assert_eq!(
            dir_arg(&json!({ "dir": "protocols/demo" })).unwrap(),
            PathBuf::from("protocols/demo")
        );
        let err = dir_arg(&json!({ "dir": 7 })).unwrap_err();
        assert_eq!(err, "`dir` must be a string, not 7");

        for (label, err) in [
            (
                "table_describe",
                table_describe(&json!({ "table": "t", "dir": 7 })).unwrap_err(),
            ),
            (
                "sql_query",
                sql_query(&json!({ "sql": "SELECT 1", "dir": 7 })).unwrap_err(),
            ),
            (
                "operation_read",
                operation_read(&json!({ "step": "s", "dir": 7 })).unwrap_err(),
            ),
            (
                "sql_rewrite",
                sql_rewrite(&json!({ "step": "s", "sql": "SELECT 1", "dir": 7 })).unwrap_err(),
            ),
        ] {
            assert_eq!(err, "`dir` must be a string, not 7", "{label}");
        }
    }

    #[test]
    fn history_show_refuses_missing_or_non_string_arguments() {
        for args in [json!({}), json!({ "id": null })] {
            let err = history_show(&args).unwrap_err();
            assert!(err.contains("`id` is required"), "{args}: {err}");
        }
        let err = history_show(&json!({ "id": 7 })).unwrap_err();
        assert!(err.contains("`id` must be a string, not 7"), "{err}");
        let err = history_show(&json!({ "id": "abc", "file": 7 })).unwrap_err();
        assert!(err.contains("`file` must be a string, not 7"), "{err}");
        let err = history_show(&json!({ "id": "abc", "dir": 7 })).unwrap_err();
        assert!(err.contains("`dir` must be a string, not 7"), "{err}");
    }

    #[test]
    fn database_browse_lists_and_queries_a_declared_connection() {
        let dir = tempfile::tempdir().unwrap();
        let source_db = dir.path().join("shop.duckdb");
        crate::scratch_duckdb::open(&source_db)
            .unwrap()
            .execute_batch(
                "CREATE TABLE customers(id BIGINT PRIMARY KEY, name VARCHAR);
                 INSERT INTO customers VALUES (1, 'Ada'), (2, 'Grace');
                 CREATE TABLE orders(id BIGINT PRIMARY KEY, customer_id BIGINT REFERENCES customers(id), amount DOUBLE);
                 INSERT INTO orders VALUES (10, 1, 25.5), (11, 2, 40.0);",
            )
            .unwrap();
        let proto_db = dir.path().join("proto.duckdb");
        crate::scratch_duckdb::open(&proto_db)
            .unwrap()
            .execute_batch("CREATE TABLE targets(customer_id BIGINT, tier VARCHAR); INSERT INTO targets VALUES (1, 'vip');")
            .unwrap();
        std::fs::write(
            dir.path().join("arcform.yaml"),
            "name: browse_demo\ndb: proto.duckdb\nconnections:\n  shop:\n    type: duckdb\n    path: shop.duckdb\nsteps: []\n",
        )
        .unwrap();
        let d = dir.path().display().to_string();

        // tables
        let tables = database_browse(&json!({ "connection": "shop", "dir": d, "do": "tables" }))
            .unwrap()
            .structured
            .unwrap();
        let names: Vec<&str> = tables["tables"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, ["customers", "orders"]);

        // describe
        let described = database_browse(&json!({
            "connection": "shop", "dir": d, "do": "describe", "table": "orders"
        }))
        .unwrap()
        .structured
        .unwrap();
        assert_eq!(described["primary_key"], json!(["id"]));
        assert_eq!(described["foreign_keys"][0]["to"], "main.customers");

        // sample
        let sampled = database_browse(&json!({
            "connection": "shop", "dir": d, "do": "sample", "table": "orders", "rows": 2
        }))
        .unwrap()
        .structured
        .unwrap();
        assert_eq!(sampled["tables"].as_array().unwrap().len(), 2);
        assert_eq!(sampled["tables"][0]["row_count"], 2);
        assert_eq!(sampled["tables"][1]["parents_of"], "main.orders");

        // query in database
        let queried = database_browse(&json!({
            "connection": "shop",
            "dir": d,
            "do": "query",
            "sql": "SELECT id, amount FROM orders ORDER BY id",
            "in": "database"
        }))
        .unwrap()
        .structured
        .unwrap();
        assert_eq!(queried["in"], "database");
        assert_eq!(queried["row_count"], 2);
        assert_eq!(queried["rows"], json!([[10, 25.5], [11, 40.0]]));

        // query in duckdb joining the connection to the Protocol's own table
        let joined = database_browse(&json!({
            "connection": "shop",
            "dir": d,
            "do": "query",
            "sql": "SELECT o.id, t.tier FROM shop.main.orders o JOIN targets t ON o.customer_id = t.customer_id",
            "in": "duckdb"
        }))
        .unwrap()
        .structured
        .unwrap();
        assert_eq!(joined["in"], "duckdb");
        assert_eq!(joined["rows"], json!([[10, "vip"]]));

        // non-SELECT refused
        let err = database_browse(&json!({
            "connection": "shop",
            "dir": d,
            "do": "query",
            "sql": "DELETE FROM orders"
        }))
        .unwrap_err();
        assert!(err.contains("refused"), "{err}");

        // schema carries no secrets argument
        assert!(
            database_browse_schema()["properties"]
                .get("secrets")
                .is_none()
        );
    }
}
