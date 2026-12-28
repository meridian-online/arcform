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
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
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

/// Kill a process by PID (SIGTERM, then SIGKILL if needed). Best-effort for `serve` cancel.
pub(super) fn kill_pid(pid: u32) {
    #[cfg(unix)]
    unsafe {
        let _ = libc::kill(pid as libc::pid_t, libc::SIGTERM);
    }
    #[cfg(not(unix))]
    let _ = pid;
}

/// Run `operators/mongodb/mongodb.py` via `uv run --script`, sending `request` on stdin
/// and decoding the JSON response from stdout.
pub(crate) fn run_script(
    request: &Value,
    secrets: &[String],
    timeout: Duration,
    cancel: Option<&Arc<AtomicBool>>,
    active_pid: Option<&Arc<Mutex<Option<u32>>>>,
    strip_env: Option<&BTreeSet<String>>,
) -> Result<Value, DatabaseError> {
    if cancel.is_some_and(|flag| flag.load(Ordering::SeqCst)) {
        return Err(cancelled_error());
    }

    let script_path = materialize_frozen_script_as(
        "mongodb",
        MONGODB_SCRIPT_VERSION,
        MONGODB_SCRIPT_FILE,
        MONGODB_PY,
    )
    .map_err(|e| DatabaseError::new(DatabaseErrorCode::Failed, e.to_string()))?;

    let body = serde_json::to_vec(request)
        .map_err(|e| DatabaseError::new(DatabaseErrorCode::Failed, e.to_string()))?;

    let mut cmd = Command::new("uv");
    if let Some(vars) = strip_env {
        crate::secrets::strip_secret_vars(&mut cmd, vars);
    }
    cmd.arg("run")
        .arg("--script")
        .arg(&script_path)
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
                format!("could not start uv for MongoDB: {e}"),
            )
        }
    })?;

    let pid = child.id();
    if let Some(slot) = active_pid {
        *slot.lock().unwrap_or_else(|e| e.into_inner()) = Some(pid);
    }
    struct PidGuard<'a>(Option<&'a Arc<Mutex<Option<u32>>>>);
    impl Drop for PidGuard<'_> {
        fn drop(&mut self) {
            if let Some(slot) = self.0 {
                *slot.lock().unwrap_or_else(|e| e.into_inner()) = None;
            }
        }
    }
    let _pid_guard = PidGuard(active_pid);

    // Drain stdout and stderr on background threads so pipes never deadlock.
    let stdout_pipe = crate::engine::CapturedPipe::start(child.stdout.take());
    let stderr_pipe = crate::engine::CapturedPipe::start(child.stderr.take());

    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(&body);
    }

    let deadline = Instant::now() + timeout;
    let status = loop {
        if cancel.is_some_and(|flag| flag.load(Ordering::SeqCst)) {
            kill_pid(pid);
            let _ = child.kill();
            let _ = child.wait();
            return Err(cancelled_error());
        }
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if Instant::now() >= deadline {
                    kill_pid(pid);
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(DatabaseError::new(
                        DatabaseErrorCode::TimeLimit,
                        "the request ran past its time limit",
                    ));
                }
                let sleep_for = deadline
                    .saturating_duration_since(Instant::now())
                    .min(Duration::from_millis(20));
                std::thread::sleep(sleep_for);
            }
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(failed(&e.to_string(), secrets));
            }
        }
    };

    let stdout_bytes = stdout_pipe.finish_failed();
    let stderr_bytes = stderr_pipe.finish_failed();
    let stdout_text = String::from_utf8_lossy(&stdout_bytes);
    let stderr_text = String::from_utf8_lossy(&stderr_bytes);

    if cancel.is_some_and(|flag| flag.load(Ordering::SeqCst)) {
        return Err(cancelled_error());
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
        if let Some(code_str) = parsed.get("error").and_then(Value::as_str) {
            let message = parsed
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("MongoDB request failed");
            let scrubbed = crate::engine::scrub_secrets(message, secrets);
            return Err(DatabaseError::new(parse_error_code(code_str), scrubbed));
        }
    }

    let detail = if !stderr_text.trim().is_empty() {
        stderr_text.trim().to_string()
    } else if !stdout_text.trim().is_empty() {
        stdout_text.trim().to_string()
    } else {
        format!("MongoDB helper exited with status {status}")
    };
    let scrubbed = crate::engine::scrub_secrets(&detail, secrets);
    Err(DatabaseError::new(DatabaseErrorCode::Failed, scrubbed))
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
/// preserving embedded documents as `STRUCT`, arrays as `LIST`, and mixed-type fields as
/// `JSON`.
pub(crate) fn jsonl_to_parquet(
    jsonl_path: &Path,
    parquet_path: &Path,
    expected_rows: u64,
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
    let sql = format!(
        "COPY (SELECT * FROM read_json({}, format='newline_delimited', auto_detect=true, \
         sample_size=-1)) TO {} (FORMAT parquet)",
        literal(in_str),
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
    active_pid: Arc<Mutex<Option<u32>>>,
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
            active_pid: Arc::new(Mutex::new(None)),
        })
    }

    pub(crate) fn alias(&self) -> &str {
        &self.alias
    }

    pub(super) fn set_cancel(&self, flag: Option<Arc<AtomicBool>>) {
        *self.cancel.borrow_mut() = flag;
    }

    pub(super) fn cancel_pid(&self) -> Arc<Mutex<Option<u32>>> {
        Arc::clone(&self.active_pid)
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
        run_script(
            &req,
            &self.secrets,
            wall,
            cancel.as_ref(),
            Some(&self.active_pid),
            None,
        )
    }

    fn parse_query_spec(&self, sql: &str) -> Result<(String, Value), DatabaseError> {
        let parsed: Value = serde_json::from_str(sql).map_err(|_| {
            DatabaseError::new(DatabaseErrorCode::Refused, mongodb_sql_refusal(&self.alias))
        })?;
        let Some(obj) = parsed.as_object() else {
            return Err(DatabaseError::new(
                DatabaseErrorCode::Refused,
                mongodb_sql_refusal(&self.alias),
            ));
        };
        let Some(collection) = obj.get("collection").and_then(Value::as_str) else {
            return Err(DatabaseError::new(
                DatabaseErrorCode::Refused,
                mongodb_sql_refusal(&self.alias),
            ));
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
        let method = payload
            .get("method")
            .and_then(Value::as_str)
            .unwrap_or("$sample")
            .to_string();
        let rows = jsonl_to_parquet(&jsonl_path, &parquet_path, expected_rows, &self.secrets)?;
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
        let (collection, pipeline) = self.parse_query_spec(sql)?;
        let into = sample::prepare(into)?;
        let scratch = crate::inspect::ScratchDir::new()
            .map_err(|e| DatabaseError::new(DatabaseErrorCode::Failed, e.to_string()))?;
        let jsonl_path = scratch.path().join("query.jsonl");
        let parquet_path = into.join("query.parquet");

        let payload = match self.call(
            json!({
                "action": "read",
                "collection": collection,
                "pipeline": pipeline,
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
        let rows = jsonl_to_parquet(&jsonl_path, &parquet_path, expected_rows, &self.secrets)?;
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
