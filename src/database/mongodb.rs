//! MongoDB backend for `arc database` browsing (`Remote`), and the shared `uv`
//! invocation helpers used by `mongodb_read@1` and `database_write@1`.
//!
//! MongoDB has no DuckDB extension, so arc reaches it through one pinned Python
//! script (`operators/mongodb/mongodb.py`, `pymongo==4.20.3`) run under `uv run
//! --script`. Every request is sent over stdin as JSON so credentials never appear
//! in command-line arguments or on disk.

use std::cell::RefCell;
use std::collections::{BTreeSet, HashMap};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use super::sample;
use super::{
    DatabaseError, DatabaseErrorCode, Limit, Limits, Remote, Sample, SampleFile, TableDescription,
    TableEntry, TableRef, cancelled_error, failed, literal,
};
use crate::connection::{Connection, ConnectionType, mongodb_sql_refusal};
use crate::operator::packaged_script::materialize_frozen_script_as;

/// The MongoDB connector script, pinned into the binary.
pub(crate) const MONGODB_PY: &str = include_str!("../../operators/mongodb/mongodb.py");

/// File name under the versioned temp cache; does not shadow `pymongo` or `bson`.
const MONGODB_SCRIPT_FILE: &str = "mongodb.py";
const MONGODB_SCRIPT_VERSION: &str = "1.0.0";

/// Writing stages refused anywhere inside a MongoDB aggregation pipeline.
const WRITE_STAGES: [&str; 2] = ["$out", "$merge"];

/// Validate that `pipeline` is a JSON array of non-empty stage objects containing no
/// writing stages (`$out` or `$merge`), including inside nested stages such as
/// `$facet`, `$unionWith` or `$lookup`.
pub(crate) fn validate_pipeline_json(pipeline: &Value) -> std::result::Result<(), String> {
    let Some(stages) = pipeline.as_array() else {
        return Err("aggregation pipeline must be a JSON array of stage objects".to_string());
    };
    for (idx, stage) in stages.iter().enumerate() {
        let Some(obj) = stage.as_object() else {
            return Err(format!(
                "aggregation pipeline stage {idx} must be a JSON object"
            ));
        };
        if obj.is_empty() {
            return Err(format!(
                "aggregation pipeline stage {idx} must be a non-empty JSON object"
            ));
        }
    }
    check_no_write_stages(pipeline)
}

fn check_no_write_stages(node: &Value) -> std::result::Result<(), String> {
    match node {
        Value::Object(map) => {
            for (key, value) in map {
                let lowered = key.trim().to_ascii_lowercase();
                if WRITE_STAGES.contains(&lowered.as_str()) {
                    return Err(format!(
                        "aggregation pipeline stage '{}' writes to the database and is refused; \
                         pipelines must be read-only",
                        key.trim()
                    ));
                }
                check_no_write_stages(value)?;
            }
        }
        Value::Array(items) => {
            for item in items {
                check_no_write_stages(item)?;
            }
        }
        _ => {}
    }
    Ok(())
}

/// Resolve a `TableRef` to a MongoDB collection name. A schema is allowed only when it
/// matches the connection's `database`.
pub(crate) fn collection_name(
    connection: &Connection,
    table: &TableRef,
) -> Result<String, DatabaseError> {
    let db = connection
        .database
        .as_deref()
        .map(str::trim)
        .filter(|d| !d.is_empty())
        .ok_or_else(|| {
            DatabaseError::new(
                DatabaseErrorCode::Refused,
                "a mongodb connection needs database: the database name",
            )
        })?;
    if let Some(schema) = table.schema.as_deref()
        && schema != db
    {
        return Err(DatabaseError::new(
            DatabaseErrorCode::Refused,
            format!(
                "collection '{table}' names database '{schema}', but this connection is for '{db}'"
            ),
        ));
    }
    if table.name.trim().is_empty() {
        return Err(DatabaseError::new(
            DatabaseErrorCode::Refused,
            "collection name must not be empty",
        ));
    }
    Ok(table.name.clone())
}

/// Build the JSON `connection` payload for `mongodb.py` and the list of secret values to
/// scrub from any output or error.
pub(crate) fn connection_payload(
    connection: &Connection,
    env: &HashMap<String, String>,
) -> Result<(Value, Vec<String>), DatabaseError> {
    if connection.r#type != ConnectionType::Mongodb {
        return Err(DatabaseError::new(
            DatabaseErrorCode::Refused,
            format!(
                "expected a mongodb connection, got {}",
                connection.r#type.canonical_name()
            ),
        ));
    }
    let host = connection
        .host
        .as_deref()
        .map(str::trim)
        .filter(|h| !h.is_empty())
        .ok_or_else(|| {
            DatabaseError::new(
                DatabaseErrorCode::Refused,
                "a mongodb connection needs host: the server address",
            )
        })?;
    let database = connection
        .database
        .as_deref()
        .map(str::trim)
        .filter(|d| !d.is_empty())
        .ok_or_else(|| {
            DatabaseError::new(
                DatabaseErrorCode::Refused,
                "a mongodb connection needs database: the database name",
            )
        })?;

    let mut creds: HashMap<&str, String> = HashMap::new();
    for (slot, variable) in &connection.credentials {
        match env.get(variable).filter(|v| !v.trim().is_empty()) {
            Some(value) => {
                creds.insert(slot.as_str(), value.clone());
            }
            None => {
                return Err(DatabaseError::new(
                    DatabaseErrorCode::SignIn,
                    format!(
                        "credentials.{slot} names {variable}, which is not set: arc looked in \
                         the environment, what --secrets-stdin gave, and the Protocol's dotenv: \
                         files"
                    ),
                ));
            }
        }
    }

    let parse_bool = |key: &str| -> Result<Option<bool>, DatabaseError> {
        match connection.options.get(key) {
            None => Ok(None),
            Some(raw) => match raw.trim().to_ascii_lowercase().as_str() {
                "true" => Ok(Some(true)),
                "false" => Ok(Some(false)),
                _ => Err(DatabaseError::new(
                    DatabaseErrorCode::Refused,
                    format!("options.{key} must be \"true\" or \"false\", not {raw:?}"),
                )),
            },
        }
    };
    let tls = parse_bool("tls")?;
    let srv = parse_bool("srv")?.unwrap_or(false);
    if srv && connection.port.is_some() {
        return Err(DatabaseError::new(
            DatabaseErrorCode::Refused,
            "a mongodb connection with options.srv: true cannot set port:",
        ));
    }

    let mut secrets = Vec::new();
    if let Some(pw) = creds.get("password") {
        secrets.push(pw.clone());
    }

    let payload = json!({
        "host": host,
        "port": connection.port,
        "database": database,
        "user": creds.get("user"),
        "password": creds.get("password"),
        "auth_source": connection.options.get("auth_source"),
        "replica_set": connection.options.get("replica_set"),
        "tls": tls,
        "srv": srv,
    });
    Ok((payload, secrets))
}

/// Structured failure from running `mongodb.py`, separating `Unsure` (interrupted or
/// lost during rename/commit or standalone rollback, never auto-retried) from ordinary
/// `DatabaseError`s.
pub(crate) enum ScriptError {
    Database(DatabaseError),
    Unsure(String),
}

impl From<DatabaseError> for ScriptError {
    fn from(err: DatabaseError) -> Self {
        Self::Database(err)
    }
}

/// Run `operators/mongodb/mongodb.py` via `uv run --script`, sending `request` on stdin
/// and decoding the JSON response from stdout.
pub(crate) fn run_script(
    request: &Value,
    secrets: &[String],
    timeout: Option<Duration>,
    cancel: Option<&Arc<AtomicBool>>,
    strip_env: Option<&BTreeSet<String>>,
) -> Result<Value, DatabaseError> {
    run_script_checked(request, secrets, timeout, cancel, strip_env).map_err(|err| match err {
        ScriptError::Database(e) => e,
        ScriptError::Unsure(msg) => DatabaseError::new(DatabaseErrorCode::Failed, msg),
    })
}

/// [`run_script`] preserving [`ScriptError::Unsure`] for `database_write@1`.
pub(crate) fn run_script_checked(
    request: &Value,
    secrets: &[String],
    timeout: Option<Duration>,
    cancel: Option<&Arc<AtomicBool>>,
    strip_env: Option<&BTreeSet<String>>,
) -> Result<Value, ScriptError> {
    let script_path = materialize_frozen_script_as(
        "mongodb",
        MONGODB_SCRIPT_VERSION,
        MONGODB_SCRIPT_FILE,
        MONGODB_PY,
    )
    .map_err(|e| DatabaseError::new(DatabaseErrorCode::Failed, e.to_string()))?;
    run_script_with_program(
        "uv",
        &[
            "run".to_string(),
            "--script".to_string(),
            script_path.to_string_lossy().into_owned(),
        ],
        request,
        secrets,
        timeout,
        cancel,
        strip_env,
    )
}

fn run_script_with_program(
    program: &str,
    args: &[String],
    request: &Value,
    secrets: &[String],
    timeout: Option<Duration>,
    cancel: Option<&Arc<AtomicBool>>,
    strip_env: Option<&BTreeSet<String>>,
) -> Result<Value, ScriptError> {
    if cancel.is_some_and(|flag| flag.load(Ordering::SeqCst)) {
        return Err(ScriptError::Database(cancelled_error()));
    }

    let body = serde_json::to_vec(request)
        .map_err(|e| DatabaseError::new(DatabaseErrorCode::Failed, e.to_string()))?;

    let mut cmd = Command::new(program);
    if let Some(vars) = strip_env {
        crate::secrets::strip_secret_vars(&mut cmd, vars);
    }
    cmd.args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = cmd.spawn().map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            DatabaseError::new(
                DatabaseErrorCode::Failed,
                "MongoDB requires `uv` on PATH to run pymongo (https://docs.astral.sh/uv/)",
            )
        } else {
            DatabaseError::new(
                DatabaseErrorCode::Failed,
                format!("could not start {program} for MongoDB: {e}"),
            )
        }
    })?;

    // Drain stdout and stderr on background threads so pipes never deadlock.
    let stdout_pipe = crate::engine::CapturedPipe::start(child.stdout.take());
    let stderr_pipe = crate::engine::CapturedPipe::start(child.stderr.take());

    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(&body);
    }

    let deadline = timeout.map(|limit| Instant::now() + limit);
    let status = loop {
        if cancel.is_some_and(|flag| flag.load(Ordering::SeqCst)) {
            crate::engine::stop_with_descendants(&mut child);
            let stdout_bytes = stdout_pipe.finish_failed();
            let stdout_text = String::from_utf8_lossy(&stdout_bytes);
            if let Some(ScriptError::Unsure(msg)) = parse_script_error_line(&stdout_text, secrets) {
                return Err(ScriptError::Unsure(msg));
            }
            if saw_unconfirmed_write(&stdout_text) {
                return Err(ScriptError::Unsure(
                    "the write was interrupted while finalizing or rolling back on MongoDB; \
                     check the collection before running again"
                        .to_string(),
                ));
            }
            return Err(ScriptError::Database(cancelled_error()));
        }
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if let Some(end) = deadline {
                    if Instant::now() >= end {
                        crate::engine::stop_with_descendants(&mut child);
                        // If Python had already written an `unsure` verdict or signaled an
                        // unconfirmed write/finalization, preserve `Unsure` so the runner
                        // never auto-retries.
                        let stdout_bytes = stdout_pipe.finish_failed();
                        let stdout_text = String::from_utf8_lossy(&stdout_bytes);
                        if let Some(ScriptError::Unsure(msg)) =
                            parse_script_error_line(&stdout_text, secrets)
                        {
                            return Err(ScriptError::Unsure(msg));
                        }
                        if saw_unconfirmed_write(&stdout_text) {
                            return Err(ScriptError::Unsure(
                                "the write timed out while finalizing or rolling back on MongoDB; \
                                 check the collection before running again"
                                    .to_string(),
                            ));
                        }
                        return Err(ScriptError::Database(DatabaseError::new(
                            DatabaseErrorCode::TimeLimit,
                            "the request ran past its time limit",
                        )));
                    }
                    let sleep_for = end
                        .saturating_duration_since(Instant::now())
                        .min(Duration::from_millis(20));
                    std::thread::sleep(sleep_for);
                } else {
                    std::thread::sleep(Duration::from_millis(20));
                }
            }
            Err(e) => {
                crate::engine::stop_with_descendants(&mut child);
                return Err(ScriptError::Database(failed(&e.to_string(), secrets)));
            }
        }
    };

    let stdout_bytes = stdout_pipe.finish_failed();
    let stderr_bytes = stderr_pipe.finish_failed();
    let stdout_text = String::from_utf8_lossy(&stdout_bytes);
    let stderr_text = String::from_utf8_lossy(&stderr_bytes);

    if cancel.is_some_and(|flag| flag.load(Ordering::SeqCst)) {
        if let Some(ScriptError::Unsure(msg)) = parse_script_error_line(&stdout_text, secrets) {
            return Err(ScriptError::Unsure(msg));
        }
        if saw_unconfirmed_write(&stdout_text) {
            return Err(ScriptError::Unsure(
                "the write was interrupted while finalizing or rolling back on MongoDB; check the \
                 collection before running again"
                    .to_string(),
            ));
        }
        return Err(ScriptError::Database(cancelled_error()));
    }

    // Parse the last non-empty JSON line on stdout (uv itself writes status to stderr).
    let json_line = stdout_text
        .lines()
        .rev()
        .map(str::trim)
        .find(|line| !line.is_empty());
    if let Some(line) = json_line
        && let Ok(parsed) = serde_json::from_str::<Value>(line)
    {
        if let Some(ok) = parsed.get("ok") {
            return Ok(ok.clone());
        }
        if let Some(err) = decode_error_json(&parsed, secrets) {
            return Err(err);
        }
    }

    if saw_unconfirmed_write(&stdout_text) {
        return Err(ScriptError::Unsure(
            "the write exited without confirming after writing or finalizing on MongoDB; check \
             the collection before running again"
                .to_string(),
        ));
    }

    let detail = if !stderr_text.trim().is_empty() {
        stderr_text.trim().to_string()
    } else if !stdout_text.trim().is_empty() {
        stdout_text.trim().to_string()
    } else {
        format!("MongoDB helper exited with status {status}")
    };
    let scrubbed = crate::engine::scrub_secrets(&detail, secrets);
    Err(ScriptError::Database(DatabaseError::new(
        DatabaseErrorCode::Failed,
        scrubbed,
    )))
}

/// Returns `true` when `mongodb.py` emitted a write milestone whose outcome could no
/// longer be assumed clean on timeout/cancel: either it entered `finalizing` (rename or
/// commit), or standalone `add_new` started writing without confirming `rollback_complete`.
fn saw_unconfirmed_write(stdout_text: &str) -> bool {
    let mut saw_finalizing = false;
    let mut saw_standalone_writing = false;
    let mut saw_rollback_complete = false;
    for line in stdout_text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Ok(v) = serde_json::from_str::<Value>(trimmed)
            && let Some(stage) = v.get("progress").and_then(Value::as_str)
        {
            match stage {
                "finalizing" => saw_finalizing = true,
                "standalone_writing" => saw_standalone_writing = true,
                "rollback_complete" => saw_rollback_complete = true,
                _ => {}
            }
        }
    }
    saw_finalizing || (saw_standalone_writing && !saw_rollback_complete)
}

/// Extract the `column_types` map returned by `mongodb.py`'s `sample` or `read` action.
pub(crate) fn extract_column_types(payload: &Value) -> HashMap<String, String> {
    payload
        .get("column_types")
        .and_then(Value::as_object)
        .map(|obj| {
            obj.iter()
                .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_string())))
                .collect()
        })
        .unwrap_or_default()
}

/// Build a `SELECT` projection that turns raw DuckDB `read_json` columns (read with
/// `dateformat='none', timestampformat='none'`) into DuckDB types matching the actual
/// BSON types observed by `mongodb.py`:
/// - BSON `date` -> `TIMESTAMPTZ`
/// - BSON `varchar` (string, ObjectId, Decimal128, Binary, UUID, etc.) -> `VARCHAR`
/// - BSON `mixed` -> `JSON`
/// - BSON `object` / `array` / `bool` / `int` / `double` -> keep DuckDB's inferred type.
pub(crate) fn build_bson_typed_select(
    raw_cols: &[(String, String)],
    bson_types: &HashMap<String, String>,
) -> String {
    raw_cols
        .iter()
        .map(|(col, raw_ty)| {
            let q = crate::contract::quote_ident(col);
            match bson_types.get(col).map(String::as_str) {
                Some("date") => format!("CAST({q} AS TIMESTAMPTZ) AS {q}"),
                Some("varchar") => format!("CAST({q} AS VARCHAR) AS {q}"),
                Some("mixed") => {
                    if raw_ty.eq_ignore_ascii_case("JSON") {
                        q
                    } else {
                        format!("to_json({q}) AS {q}")
                    }
                }
                _ => q,
            }
        })
        .collect::<Vec<_>>()
        .join(", ")
}

fn parse_script_error_line(stdout_text: &str, secrets: &[String]) -> Option<ScriptError> {
    let line = stdout_text
        .lines()
        .rev()
        .map(str::trim)
        .find(|line| !line.is_empty())?;
    let parsed = serde_json::from_str::<Value>(line).ok()?;
    decode_error_json(&parsed, secrets)
}

fn decode_error_json(parsed: &Value, secrets: &[String]) -> Option<ScriptError> {
    let code_str = parsed.get("error").and_then(Value::as_str)?;
    let message = parsed
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or("MongoDB request failed");
    let scrubbed = crate::engine::scrub_secrets(message, secrets);
    if code_str == "unsure" {
        Some(ScriptError::Unsure(scrubbed))
    } else {
        Some(ScriptError::Database(DatabaseError::new(
            parse_error_code(code_str),
            scrubbed,
        )))
    }
}

fn parse_error_code(code: &str) -> DatabaseErrorCode {
    match code {
        "sign_in" => DatabaseErrorCode::SignIn,
        "unreachable" => DatabaseErrorCode::Unreachable,
        "time_limit" => DatabaseErrorCode::TimeLimit,
        "byte_limit" => DatabaseErrorCode::ByteLimit,
        "cancelled" => DatabaseErrorCode::Cancelled,
        "refused" => DatabaseErrorCode::Refused,
        "not_found" => DatabaseErrorCode::NotFound,
        _ => DatabaseErrorCode::Failed,
    }
}

/// Convert a JSON Lines file written by `mongodb.py` into a Parquet file using DuckDB,
/// preserving embedded documents as `STRUCT`, arrays as `LIST`, BSON dates as
/// `TIMESTAMPTZ`, BSON strings/UUIDs/ObjectIds as `VARCHAR`, and mixed-type fields as
/// `JSON`.
pub(crate) fn jsonl_to_parquet(
    jsonl_path: &Path,
    parquet_path: &Path,
    expected_rows: u64,
    column_types: &HashMap<String, String>,
    secrets: &[String],
) -> Result<u64, DatabaseError> {
    let config = duckdb::Config::default()
        .with("autoinstall_known_extensions", "false")
        .map_err(|e| failed(&e.to_string(), secrets))?;
    let conn = crate::scratch_duckdb::open_in_memory_with_flags(config)
        .map_err(|e| failed(&e.to_string(), secrets))?;
    let out_str = sample::path_text(parquet_path)?;
    if expected_rows == 0 || std::fs::metadata(jsonl_path).is_ok_and(|m| m.len() == 0) {
        conn.execute_batch(&format!(
            "COPY (SELECT CAST(NULL AS VARCHAR) AS _id WHERE false) TO {} (FORMAT parquet)",
            literal(out_str)
        ))
        .map_err(|e| failed(&e.to_string(), secrets))?;
        return Ok(0);
    }
    let in_str = sample::path_text(jsonl_path)?;
    conn.execute_batch(&format!(
        "CREATE TEMP TABLE __arc_mongo_raw AS \
         SELECT * FROM read_json({}, format='newline_delimited', auto_detect=true, \
         sample_size=-1, dateformat='none', timestampformat='none');",
        literal(in_str)
    ))
    .map_err(|e| failed(&e.to_string(), secrets))?;
    let raw_cols: Vec<(String, String)> = conn
        .prepare("DESCRIBE __arc_mongo_raw")
        .and_then(|mut stmt| {
            stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
                .collect::<duckdb::Result<Vec<_>>>()
        })
        .map_err(|e| failed(&e.to_string(), secrets))?;
    let select = build_bson_typed_select(&raw_cols, column_types);
    let sql = format!(
        "COPY (SELECT {select} FROM __arc_mongo_raw) TO {} (FORMAT parquet)",
        literal(out_str)
    );
    conn.execute_batch(&sql)
        .map_err(|e| failed(&e.to_string(), secrets))?;
    let rows: i64 = conn
        .query_row(
            &format!("SELECT count(*) FROM read_parquet({})", literal(out_str)),
            [],
            |r| r.get(0),
        )
        .map_err(|e| failed(&e.to_string(), secrets))?;
    Ok(u64::try_from(rows).unwrap_or(0))
}

/// An opened MongoDB browsing handle implementing [`Remote`].
pub(crate) struct MongoDb {
    alias: String,
    connection: Connection,
    conn_payload: Value,
    secrets: Vec<String>,
    cancel: RefCell<Option<Arc<AtomicBool>>>,
}

impl MongoDb {
    pub(crate) fn open(
        alias: &str,
        connection: &Connection,
        env: &HashMap<String, String>,
        seconds: u64,
    ) -> Result<Self, DatabaseError> {
        crate::connection::validate_standalone(alias, connection)
            .map_err(|e| DatabaseError::new(DatabaseErrorCode::Refused, e.to_string()))?;
        let (conn_payload, secrets) = connection_payload(connection, env)?;
        // Probe TCP reachability on non-SRV connections within the opening timeout so an
        // unreachable address fails quickly without waiting on uv.
        let srv = connection
            .options
            .get("srv")
            .is_some_and(|v| v.trim().eq_ignore_ascii_case("true"));
        if !srv {
            probe_tcp(connection, seconds)?;
        }
        Ok(Self {
            alias: alias.to_string(),
            connection: connection.clone(),
            conn_payload,
            secrets,
            cancel: RefCell::new(None),
        })
    }

    pub(crate) fn alias(&self) -> &str {
        &self.alias
    }

    pub(super) fn connection(&self) -> &Connection {
        &self.connection
    }

    pub(super) fn cancel_flag(&self) -> Option<Arc<AtomicBool>> {
        self.cancel.borrow().clone()
    }

    pub(super) fn set_cancel(&self, flag: Option<Arc<AtomicBool>>) {
        *self.cancel.borrow_mut() = flag;
    }

    fn call(&self, mut req: Value, seconds: u64) -> Result<Value, DatabaseError> {
        let timeout_ms = seconds.max(1).saturating_mul(1_000);
        if let Some(map) = req.as_object_mut() {
            map.insert("connection".to_string(), self.conn_payload.clone());
            map.insert("timeout_ms".to_string(), json!(timeout_ms));
        }
        let cancel = self.cancel.borrow().clone();
        // Give uv a small startup buffer beyond MongoDB's own timeout so MongoDB's
        // server-side timeout maps cleanly while still bounding total wall time.
        let wall = Duration::from_secs(seconds.max(1)).saturating_add(Duration::from_secs(5));
        run_script(&req, &self.secrets, Some(wall), cancel.as_ref(), None)
    }

    fn parse_query_spec(&self, sql: &str) -> Result<(String, Value), DatabaseError> {
        parse_query_spec(&self.alias, sql)
    }
}

fn parse_query_spec(alias: &str, sql: &str) -> Result<(String, Value), DatabaseError> {
    let query_refusal = || {
        DatabaseError::new(
            DatabaseErrorCode::Refused,
            format!(
                "{}, or pass JSON {{\"collection\": \"<name>\", \"pipeline\": [...]}}",
                mongodb_sql_refusal(alias)
            ),
        )
    };
    let parsed: Value = serde_json::from_str(sql).map_err(|_| query_refusal())?;
    let Some(obj) = parsed.as_object() else {
        return Err(query_refusal());
    };
    let Some(collection) = obj.get("collection").and_then(Value::as_str) else {
        return Err(query_refusal());
    };
    if collection.trim().is_empty() {
        return Err(DatabaseError::new(
            DatabaseErrorCode::Refused,
            "collection name must not be empty",
        ));
    }
    let pipeline = obj
        .get("pipeline")
        .cloned()
        .unwrap_or_else(|| Value::Array(Vec::new()));
    validate_pipeline_json(&pipeline)
        .map_err(|why| DatabaseError::new(DatabaseErrorCode::Refused, why))?;
    Ok((collection.to_string(), pipeline))
}

fn probe_tcp(connection: &Connection, seconds: u64) -> Result<(), DatabaseError> {
    use std::net::{TcpStream, ToSocketAddrs};
    let Some(host) = connection.host.as_deref().map(str::trim) else {
        return Ok(());
    };
    if host.is_empty() || host.contains(',') || host.starts_with('/') {
        return Ok(());
    }
    let port = connection.port.unwrap_or(27017);
    let deadline = Instant::now() + Duration::from_secs(seconds.max(1));
    let unreachable = |why: &str| {
        DatabaseError::new(
            DatabaseErrorCode::Unreachable,
            format!("nothing answered at {host}:{port}: {why}"),
        )
    };
    let (tx, rx) = std::sync::mpsc::channel();
    let name = (host.to_string(), port);
    std::thread::spawn(move || {
        let _ = tx.send(name.to_socket_addrs().map(|a| a.collect::<Vec<_>>()));
    });
    let left = deadline.saturating_duration_since(Instant::now());
    let addrs = match rx.recv_timeout(left) {
        Ok(Ok(addrs)) => addrs,
        Ok(Err(e)) => return Err(unreachable(&e.to_string())),
        Err(_) => return Err(unreachable("its name was not found in time")),
    };
    let mut last = None;
    for addr in addrs {
        let left = deadline.saturating_duration_since(Instant::now());
        match TcpStream::connect_timeout(&addr, left) {
            Ok(_) => return Ok(()),
            Err(e) => last = Some(e.to_string()),
        }
    }
    Err(unreachable(
        last.as_deref().unwrap_or("the host name has no address"),
    ))
}

/// Safe filename for a MongoDB collection inside `into`.
fn collection_parquet_name(collection: &str) -> String {
    let mut out = String::with_capacity(collection.len() + 8);
    for ch in collection.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' {
            out.push(ch);
        } else {
            out.push('_');
        }
    }
    if out.is_empty() {
        out.push_str("collection");
    }
    out.push_str(".parquet");
    out
}

impl Remote for MongoDb {
    fn tables(&self) -> Result<Vec<TableEntry>, DatabaseError> {
        let payload = self.call(json!({ "action": "list" }), Limits::default().seconds)?;
        let tables = payload
            .get("tables")
            .cloned()
            .unwrap_or_else(|| Value::Array(Vec::new()));
        serde_json::from_value(tables)
            .map_err(|e| DatabaseError::new(DatabaseErrorCode::Failed, e.to_string()))
    }

    fn describe(&self, table: &TableRef) -> Result<TableDescription, DatabaseError> {
        let collection = collection_name(&self.connection, table)?;
        let payload = self.call(
            json!({ "action": "describe", "collection": collection }),
            Limits::default().seconds,
        )?;
        serde_json::from_value(payload)
            .map_err(|e| DatabaseError::new(DatabaseErrorCode::Failed, e.to_string()))
    }

    fn sample(
        &self,
        table: &TableRef,
        _also: &[TableRef],
        into: &Path,
        limits: &Limits,
    ) -> Result<Sample, DatabaseError> {
        let collection = collection_name(&self.connection, table)?;
        let into = sample::prepare(into)?;
        let scratch = crate::inspect::ScratchDir::new()
            .map_err(|e| DatabaseError::new(DatabaseErrorCode::Failed, e.to_string()))?;
        let jsonl_path: PathBuf = scratch.path().join("sample.jsonl");
        let parquet_path = into.join(collection_parquet_name(&collection));

        let payload = match self.call(
            json!({
                "action": "sample",
                "collection": collection,
                "out_path": jsonl_path.to_string_lossy(),
                "rows": limits.rows.max(1),
            }),
            limits.seconds,
        ) {
            Ok(payload) => payload,
            Err(e) if e.code == DatabaseErrorCode::TimeLimit => {
                return Ok(Sample {
                    files: Vec::new(),
                    method: "$sample".to_string(),
                    stopped_by: Some(Limit::Time),
                });
            }
            Err(e) => return Err(e),
        };

        let expected_rows = payload.get("rows").and_then(Value::as_u64).unwrap_or(0);
        let column_types = extract_column_types(&payload);
        let method = payload
            .get("method")
            .and_then(Value::as_str)
            .unwrap_or("$sample")
            .to_string();
        let rows = jsonl_to_parquet(
            &jsonl_path,
            &parquet_path,
            expected_rows,
            &column_types,
            &self.secrets,
        )?;
        Ok(Sample {
            files: vec![SampleFile {
                table: collection,
                path: parquet_path,
                rows,
                parents_of: None,
                columns: Vec::new(),
                references: Vec::new(),
            }],
            method,
            stopped_by: None,
        })
    }

    fn query(&self, sql: &str, into: &Path, limits: &Limits) -> Result<Sample, DatabaseError> {
        // Validate in Rust first, then forward the raw `sql` text as `query_json` so
        // object key order inside `$sort` / `$match` is preserved verbatim by Python.
        let _ = self.parse_query_spec(sql)?;
        let into = sample::prepare(into)?;
        let scratch = crate::inspect::ScratchDir::new()
            .map_err(|e| DatabaseError::new(DatabaseErrorCode::Failed, e.to_string()))?;
        let jsonl_path = scratch.path().join("query.jsonl");
        let parquet_path = into.join("query.parquet");

        let payload = match self.call(
            json!({
                "action": "read",
                "query_json": sql,
                "out_path": jsonl_path.to_string_lossy(),
                "limit": limits.rows.max(1),
            }),
            limits.seconds,
        ) {
            Ok(payload) => payload,
            Err(e) if e.code == DatabaseErrorCode::TimeLimit => {
                return Ok(Sample {
                    files: Vec::new(),
                    method: "mongodb".to_string(),
                    stopped_by: Some(Limit::Time),
                });
            }
            Err(e) => return Err(e),
        };
        let expected_rows = payload.get("rows").and_then(Value::as_u64).unwrap_or(0);
        let column_types = extract_column_types(&payload);
        let rows = jsonl_to_parquet(
            &jsonl_path,
            &parquet_path,
            expected_rows,
            &column_types,
            &self.secrets,
        )?;
        Ok(Sample {
            files: vec![SampleFile {
                table: "query".to_string(),
                path: parquet_path,
                rows,
                parents_of: None,
                columns: Vec::new(),
                references: Vec::new(),
            }],
            method: "mongodb".to_string(),
            stopped_by: None,
        })
    }

    fn estimate(&self, sql: &str) -> Result<Option<u64>, DatabaseError> {
        let _ = self.parse_query_spec(sql)?;
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn run_script_stops_descendant_processes_on_timeout() {
        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("child.pid");
        let fake_uv = dir.path().join("fake_uv.sh");
        std::fs::write(
            &fake_uv,
            format!(
                "#!/bin/sh\nsleep 30 &\necho $! > {}\nwait\n",
                pid_file.display()
            ),
        )
        .unwrap();
        let err = run_script_with_program(
            "/bin/sh",
            &[fake_uv.to_string_lossy().into_owned()],
            &json!({"action": "list"}),
            &[],
            Some(Duration::from_millis(300)),
            None,
            None,
        )
        .expect_err("should time out");
        assert!(
            matches!(err, ScriptError::Database(ref e) if e.code == DatabaseErrorCode::TimeLimit),
            "expected TimeLimit"
        );
        let child_pid: i32 = std::fs::read_to_string(&pid_file)
            .expect("child pid recorded")
            .trim()
            .parse()
            .expect("valid pid");
        // Signal 0 checks whether the descendant process still exists.
        let alive = unsafe { libc::kill(child_pid as libc::pid_t, 0) } == 0;
        assert!(
            !alive,
            "descendant process {child_pid} must be stopped before run_script returns"
        );
    }

    #[cfg(unix)]
    #[test]
    fn run_script_returns_unsure_when_timed_out_after_finalizing() {
        let dir = tempfile::tempdir().unwrap();
        let fake_uv = dir.path().join("fake_finalize.sh");
        std::fs::write(
            &fake_uv,
            "#!/bin/sh\nprintf '{\"progress\":\"finalizing\"}\\n'\nsleep 30\n",
        )
        .unwrap();
        let err = run_script_with_program(
            "/bin/sh",
            &[fake_uv.to_string_lossy().into_owned()],
            &json!({"action": "write"}),
            &[],
            Some(Duration::from_millis(300)),
            None,
            None,
        )
        .expect_err("should return unsure after finalizing");
        assert!(
            matches!(err, ScriptError::Unsure(ref msg) if msg.contains("finalizing")),
            "expected Unsure after finalizing"
        );
    }

    #[cfg(unix)]
    #[test]
    fn run_script_distinguishes_unconfirmed_and_rolled_back_standalone_writes_on_timeout() {
        let dir = tempfile::tempdir().unwrap();

        // 1. Timeout after `standalone_writing` with SIGTERM ignored (no rollback_complete)
        // must return `Unsure` so the runner never auto-retries.
        let hung_rollback = dir.path().join("hung_rollback.sh");
        std::fs::write(
            &hung_rollback,
            "#!/bin/sh\ntrap '' TERM\nprintf '{\"progress\":\"standalone_writing\"}\\n'\nsleep 30\n",
        )
        .unwrap();
        let err = run_script_with_program(
            "/bin/sh",
            &[hung_rollback.to_string_lossy().into_owned()],
            &json!({"action": "write"}),
            &[],
            Some(Duration::from_millis(250)),
            None,
            None,
        )
        .expect_err("hung standalone rollback must return Unsure");
        assert!(
            matches!(err, ScriptError::Unsure(_)),
            "expected Unsure when rollback did not confirm"
        );

        // 2. Timeout after `standalone_writing` followed by `rollback_complete` stays TimeLimit.
        let clean_rollback = dir.path().join("clean_rollback.sh");
        std::fs::write(
            &clean_rollback,
            "#!/bin/sh\nprintf '{\"progress\":\"standalone_writing\"}\\n'\n\
             printf '{\"progress\":\"rollback_complete\"}\\n'\nsleep 30\n",
        )
        .unwrap();
        let err2 = run_script_with_program(
            "/bin/sh",
            &[clean_rollback.to_string_lossy().into_owned()],
            &json!({"action": "write"}),
            &[],
            Some(Duration::from_millis(250)),
            None,
            None,
        )
        .expect_err("confirmed rollback should return TimeLimit");
        assert!(
            matches!(err2, ScriptError::Database(ref e) if e.code == DatabaseErrorCode::TimeLimit),
            "expected TimeLimit after confirmed rollback"
        );
    }

    #[test]
    fn parse_query_spec_accepts_read_only_pipeline_and_refuses_sql_or_writes() {
        let (coll, pipe) = parse_query_spec(
            "docs",
            r#"{"collection": "orders", "pipeline": [{"$match": {"open": true}}]}"#,
        )
        .unwrap();
        assert_eq!(coll, "orders");
        assert_eq!(pipe, json!([{"$match": {"open": true}}]));

        // Omitting `pipeline` defaults to an empty array.
        let (coll2, pipe2) = parse_query_spec("docs", r#"{"collection": "orders"}"#).unwrap();
        assert_eq!(coll2, "orders");
        assert_eq!(pipe2, json!([]));

        // Plain SQL points to `mongodb_read` and the JSON form.
        let sql_err = parse_query_spec("docs", "SELECT * FROM docs.orders").unwrap_err();
        assert_eq!(sql_err.code, DatabaseErrorCode::Refused);
        assert!(
            sql_err.message.contains("mongodb_read"),
            "{}",
            sql_err.message
        );
        assert!(
            sql_err.message.contains("\"collection\""),
            "{}",
            sql_err.message
        );

        // Malformed JSON and empty collection name are refused.
        assert_eq!(
            parse_query_spec("docs", "{bad json").unwrap_err().code,
            DatabaseErrorCode::Refused
        );
        assert_eq!(
            parse_query_spec("docs", r#"{"collection": "   "}"#)
                .unwrap_err()
                .code,
            DatabaseErrorCode::Refused
        );

        // Writing stages (`$out` / `$merge`) are refused recursively.
        for bad in [
            r#"{"collection": "orders", "pipeline": [{"$out": "target"}]}"#,
            r#"{"collection": "orders", "pipeline": [{"$facet": {"a": [{"$merge": {"into": "t"}}]}}]}"#,
        ] {
            let err = parse_query_spec("docs", bad).unwrap_err();
            assert_eq!(err.code, DatabaseErrorCode::Refused);
            assert!(
                err.message.contains("writes to the database"),
                "{}",
                err.message
            );
        }
    }
}
