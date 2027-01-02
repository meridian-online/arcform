//! `arc database serve`: one long-lived browsing session over JSON lines on stdin and
//! stdout.
//!
//! The first line opens the session and carries the connections, optional secrets (in the
//! same shape `--secrets-stdin` takes), optional Protocol database file path (`protocol`),
//! and optional base folder (`dir`) for relative database file paths:
//!
//! ```text
//! → {"connections": {"shop_db": {"type": "postgres", ...}}, "secrets": {"PW": "..."}, "protocol": "/path/to/p.duckdb"}
//! ← {"ready": true}
//! ```
//!
//! Every line after that is one JSON request carrying an integer `id` and a `do` verb
//! (`tables`, `describe`, `sample`, `query`, `estimate`), or a cancellation
//! `{"do": "cancel", "id": <target_id>}`. One request runs at a time in arrival order; a
//! reader thread reads stdin concurrently so `cancel` reaches a running request through
//! DuckDB's interrupt handle and, on PostgreSQL, a second short-lived connection calling
//! `pg_cancel_backend`.
//!
//! A connection dropped by its server is re-opened once before the request fails with
//! `unreachable`. The session exits 0 when stdin closes or after five idle minutes
//! without a request. No byte of the opening line is ever echoed in an error.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use serde_json::{Value, json};

use super::{
    ConnectionHandle, DatabaseError, DatabaseErrorCode, Limits, MultiDuckDbQuery, PgCancelInfo,
    QueryIn, Remote, TableRef, cancel_postgres_backend, cancelled_error, open_handle,
    query_duckdb_many,
};
use crate::connection::snowflake_signin::{self, TokenCache};
use crate::connection::{Connection, ConnectionType};
use crate::secrets::{MAX_SECRETS_INPUT_BYTES, SecretInput, SecretResolver};

/// How long a session waits with no incoming request before exiting cleanly.
const IDLE_TIMEOUT: Duration = Duration::from_secs(300);

/// How long a Snowflake browser sign-in session waits for the loopback callback.
const SIGN_IN_TIMEOUT: Duration = Duration::from_secs(300);

/// Maximum size of one request line after the opening handshake (16 MiB).
const MAX_REQUEST_LINE_BYTES: usize = 16 * 1024 * 1024;

/// Process-wide counter giving each PostgreSQL browsing connection a unique
/// `application_name` so `pg_cancel_backend` targets only this connection's backends.
static PG_APP_SEQ: AtomicU64 = AtomicU64::new(1);

fn next_pg_application_name(kind: ConnectionType) -> Option<String> {
    (kind == ConnectionType::Postgres).then(|| {
        let seq = PG_APP_SEQ.fetch_add(1, Ordering::Relaxed);
        format!("arc_browse_{}_{seq}", std::process::id())
    })
}

/// Run `arc database serve` on the process's stdin and `out`.
///
/// Returns `Ok(())` when the session opened and later ended cleanly (EOF or idle
/// timeout). Returns `Err(message)` when the opening handshake failed, after already
/// writing the `{"error": {"code": ..., "message": ...}}` line to `out`.
pub(crate) fn run(default_dir: Option<&Path>, out: &mut impl Write) -> Result<(), String> {
    let stdin = std::io::stdin();
    let reader = BufReader::new(stdin);
    serve_io(reader, out, default_dir, IDLE_TIMEOUT)
}

/// Core session loop over arbitrary `Read` and `Write` streams, with a configurable idle
/// timeout so unit tests can exercise idle exit without waiting five minutes.
fn serve_io<R: Read + Send + 'static>(
    reader: BufReader<R>,
    out: &mut impl Write,
    default_dir: Option<&Path>,
    idle_timeout: Duration,
) -> Result<(), String> {
    serve_io_with(
        reader,
        out,
        default_dir,
        idle_timeout,
        SIGN_IN_TIMEOUT,
        None,
    )
}

fn serve_io_with<R: Read + Send + 'static>(
    mut reader: BufReader<R>,
    out: &mut impl Write,
    default_dir: Option<&Path>,
    idle_timeout: Duration,
    sign_in_timeout: Duration,
    oauth_base: Option<&str>,
) -> Result<(), String> {
    let opening = match read_opening(&mut reader, default_dir) {
        Ok(opening) => opening,
        Err(error) => {
            let _ = write_opening_error(out, &error);
            return Err(format!(
                "database serve ({}): {}",
                error.code.as_str(),
                error.message
            ));
        }
    };

    if let Some(target_name) = opening.sign_in.as_deref() {
        return run_sign_in_session(
            target_name,
            &opening.connections,
            &opening.secret_values,
            out,
            sign_in_timeout,
            oauth_base,
        );
    }

    let mut session = match Session::open_with_oauth(opening, out, oauth_base) {
        Ok(session) => session,
        Err(error) => {
            let _ = write_opening_error(out, &error);
            return Err(format!(
                "database serve ({}): {}",
                error.code.as_str(),
                error.message
            ));
        }
    };

    write_line(out, &json!({ "ready": true })).map_err(|e| e.to_string())?;

    let cancel_state = Arc::new(Mutex::new(CancelState::default()));
    let (tx, rx) = mpsc::channel::<IncomingLine>();

    let reader_cancel = Arc::clone(&cancel_state);
    std::thread::spawn(move || {
        read_loop(reader, tx, reader_cancel);
    });

    while let Ok(line) = rx.recv_timeout(idle_timeout) {
        let reply = session.handle_line_with_out(line, &cancel_state, out);
        if write_line(out, &reply).is_err() {
            break;
        }
    }

    Ok(())
}

/// Handle a Snowflake browser sign-in session (`{"sign_in": "<name>", "connections": ...}`).
///
/// Connects to no database, needs no earlier credentials, prints `{"open": "<url>"}`,
/// waits for the loopback callback, prints `{"signed_in": {"refresh_token", "user"}}`
/// (or `{"error": ...}`), and ends.
fn run_sign_in_session(
    target_name: &str,
    connections: &BTreeMap<String, Connection>,
    secret_values: &[String],
    out: &mut impl Write,
    wait: Duration,
    oauth_base: Option<&str>,
) -> Result<(), String> {
    let fail = |error: DatabaseError, out: &mut dyn Write| -> Result<(), String> {
        let error = scrub_error(error, secret_values);
        let _ = write_line_dyn(
            out,
            &json!({
                "error": {
                    "code": error.code.as_str(),
                    "message": error.message,
                }
            }),
        );
        Err(format!(
            "database serve ({}): {}",
            error.code.as_str(),
            error.message
        ))
    };

    let Some(conn) = connections.get(target_name) else {
        let known: Vec<&str> = connections.keys().map(String::as_str).collect();
        return fail(
            DatabaseError::new(
                DatabaseErrorCode::Refused,
                format!(
                    "unknown connection '{target_name}' for sign_in; opening connections holds: {}",
                    known.join(", ")
                ),
            ),
            out,
        );
    };

    if conn.r#type != ConnectionType::Snowflake {
        return fail(
            DatabaseError::new(
                DatabaseErrorCode::Refused,
                format!(
                    "connection '{target_name}' is {}, not snowflake; only Snowflake uses \
                     browser sign-in",
                    conn.r#type.canonical_name()
                ),
            ),
            out,
        );
    }

    let Some(account) = conn.host.as_deref() else {
        return fail(
            DatabaseError::new(
                DatabaseErrorCode::Refused,
                "a snowflake connection needs host: the account identifier",
            ),
            out,
        );
    };
    let role = conn.options.get("role").map(String::as_str);

    let began = match oauth_base {
        Some(base) => snowflake_signin::snowflake_origin(account)
            .and_then(|_| snowflake_signin::begin_at(base, role)),
        None => snowflake_signin::begin(account, role),
    };
    let (sign_in, pending) = match began {
        Ok(pair) => pair,
        Err(err) => return fail(err.for_connection(target_name), out),
    };

    write_line(out, &json!({ "open": sign_in.url })).map_err(|e| e.to_string())?;

    match pending.finish(wait) {
        Ok(rt) => {
            write_line(
                out,
                &json!({
                    "signed_in": {
                        "refresh_token": rt.refresh_token,
                        "user": rt.user,
                    }
                }),
            )
            .map_err(|e| e.to_string())?;
            Ok(())
        }
        Err(err) => fail(err.for_connection(target_name), out),
    }
}

fn write_line_dyn(out: &mut dyn Write, value: &Value) -> std::io::Result<()> {
    let encoded = serde_json::to_string(value)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    writeln!(out, "{encoded}")?;
    out.flush()
}

/// Parsed opening line of a browsing session.
struct Opening {
    connections: BTreeMap<String, Connection>,
    secrets: SecretResolver,
    /// Every secret value handed on the opening line, scrubbed from every error message.
    secret_values: Vec<String>,
    protocol: Option<PathBuf>,
    dir: PathBuf,
    /// When set, this session performs a Snowflake browser sign-in for the named
    /// connection instead of opening any database.
    sign_in: Option<String>,
}

/// Read a single `\n`-terminated line up to `max_bytes`, returning `Ok(None)` on clean EOF.
fn read_bounded_line<R: BufRead>(
    reader: &mut R,
    max_bytes: usize,
) -> Result<Option<String>, LineReadError> {
    let mut buf = Vec::new();
    loop {
        let available = reader.fill_buf().map_err(LineReadError::Io)?;
        if available.is_empty() {
            if buf.is_empty() {
                return Ok(None);
            }
            break;
        }
        if let Some(pos) = available.iter().position(|&b| b == b'\n') {
            let take = pos + 1;
            if buf.len().saturating_add(take) > max_bytes {
                // Drain until newline so a later line starts clean if the session stays up.
                reader.consume(take);
                return Err(LineReadError::TooLarge);
            }
            buf.extend_from_slice(&available[..take]);
            reader.consume(take);
            break;
        }
        let len = available.len();
        if buf.len().saturating_add(len) > max_bytes {
            // Drain the rest of the oversized line.
            reader.consume(len);
            drain_to_newline(reader);
            return Err(LineReadError::TooLarge);
        }
        buf.extend_from_slice(available);
        reader.consume(len);
    }
    let text = String::from_utf8(buf).map_err(|_| LineReadError::InvalidUtf8)?;
    Ok(Some(text))
}

fn drain_to_newline<R: BufRead>(reader: &mut R) {
    loop {
        let Ok(available) = reader.fill_buf() else {
            return;
        };
        if available.is_empty() {
            return;
        }
        if let Some(pos) = available.iter().position(|&b| b == b'\n') {
            reader.consume(pos + 1);
            return;
        }
        let len = available.len();
        reader.consume(len);
    }
}

enum LineReadError {
    TooLarge,
    InvalidUtf8,
    Io(std::io::Error),
}

/// Parse and validate the opening line without ever echoing any of its bytes in errors.
fn read_opening<R: BufRead>(
    reader: &mut R,
    default_dir: Option<&Path>,
) -> Result<Opening, DatabaseError> {
    let refused = |message: &str| DatabaseError::new(DatabaseErrorCode::Refused, message);
    let line = match read_bounded_line(reader, MAX_SECRETS_INPUT_BYTES) {
        Ok(Some(line)) => line,
        Ok(None) => {
            return Err(refused(
                "opening line missing: stdin closed before session opened",
            ));
        }
        Err(LineReadError::TooLarge) => {
            return Err(refused("opening line exceeds the 1 MiB limit"));
        }
        Err(LineReadError::InvalidUtf8) => {
            return Err(refused("opening line must be valid UTF-8"));
        }
        Err(LineReadError::Io(e)) => {
            return Err(DatabaseError::new(
                DatabaseErrorCode::Failed,
                format!("could not read opening line: {e}"),
            ));
        }
    };

    // Never echo serde_json's parse error or the line itself: it may carry secrets.
    let parsed: Value = serde_json::from_str(&line).map_err(|_| {
        refused(
            "opening line must be a JSON object with \"connections\" and optional \"secrets\", \
             \"protocol\" and \"dir\"",
        )
    })?;
    let Some(obj) = parsed.as_object() else {
        return Err(refused(
            "opening line must be a JSON object with \"connections\"",
        ));
    };

    // Read secrets first so any later error is scrubbed of them.
    let (secret_input, secret_values) = match obj.get("secrets") {
        None | Some(Value::Null) => (None, Vec::new()),
        Some(Value::Object(map)) => {
            let input = SecretInput::from_json_object(map, "opening secrets")
                .map_err(|e| DatabaseError::new(DatabaseErrorCode::Refused, e.to_string()))?;
            let values = input.all_values();
            (Some(input), values)
        }
        Some(_) => {
            return Err(refused(
                "opening \"secrets\" must be a JSON object mapping variable names to strings",
            ));
        }
    };

    let Some(conns_value) = obj.get("connections").and_then(Value::as_object) else {
        return Err(refused(
            "opening line must include a non-empty \"connections\" object",
        ));
    };
    if conns_value.is_empty() {
        return Err(refused(
            "opening line \"connections\" must name at least one connection",
        ));
    }

    let mut connections = BTreeMap::new();
    for (name, body) in conns_value {
        // Avoid quoting serde_json's error text verbatim in case an inline secret was misplaced.
        let conn: Connection = serde_json::from_value(body.clone()).map_err(|_| {
            DatabaseError::new(
                DatabaseErrorCode::Refused,
                format!(
                    "connections.{name} is not a valid connection entry: give type and its \
                     non-secret settings, with credentials naming environment variables"
                ),
            )
        })?;
        connections.insert(name.clone(), conn);
    }

    let dir = match obj.get("dir") {
        None | Some(Value::Null) => default_dir.unwrap_or(Path::new(".")).to_path_buf(),
        Some(Value::String(path)) if !path.trim().is_empty() => PathBuf::from(path),
        Some(_) => {
            return Err(refused(
                "opening \"dir\" must be a folder path string or null",
            ));
        }
    };

    let protocol = match obj.get("protocol") {
        None | Some(Value::Null) => None,
        Some(Value::String(path)) if !path.trim().is_empty() => {
            let p = PathBuf::from(path);
            Some(if p.is_relative() { dir.join(p) } else { p })
        }
        Some(_) => {
            return Err(refused(
                "opening \"protocol\" must be a file path string or null",
            ));
        }
    };

    let sign_in = match obj.get("sign_in") {
        None | Some(Value::Null) => None,
        Some(Value::String(name)) if !name.trim().is_empty() => Some(name.clone()),
        Some(_) => {
            return Err(refused(
                "opening \"sign_in\" must be a connection name string or null",
            ));
        }
    };

    let secrets = SecretResolver::new(secret_input, HashMap::new());
    Ok(Opening {
        connections,
        secrets,
        secret_values,
        protocol,
        dir,
        sign_in,
    })
}

/// Active cancellation state shared between the stdin reader thread and the worker loop.
#[derive(Default)]
struct CancelState {
    running: Option<RunningCancel>,
    queued_cancels: HashSet<u64>,
}

struct RunningCancel {
    id: u64,
    cancelled: Arc<AtomicBool>,
    interrupt: Option<Arc<duckdb::InterruptHandle>>,
    pg_cancel: Vec<PgCancelInfo>,
    pg_cancel_handles: Vec<std::thread::JoinHandle<()>>,
}

enum IncomingLine {
    Text(String),
    TooLarge,
    InvalidUtf8,
}

/// Reader thread loop: intercepts `{"do": "cancel", "id": N}` immediately to interrupt a
/// running request, and forwards every other line to the worker in order.
fn read_loop<R: Read>(
    mut reader: BufReader<R>,
    tx: mpsc::Sender<IncomingLine>,
    cancel_state: Arc<Mutex<CancelState>>,
) {
    loop {
        let line = match read_bounded_line(&mut reader, MAX_REQUEST_LINE_BYTES) {
            Ok(Some(line)) => line,
            Ok(None) => break,
            Err(LineReadError::TooLarge) => {
                if tx.send(IncomingLine::TooLarge).is_err() {
                    break;
                }
                continue;
            }
            Err(LineReadError::InvalidUtf8) => {
                if tx.send(IncomingLine::InvalidUtf8).is_err() {
                    break;
                }
                continue;
            }
            Err(LineReadError::Io(_)) => break,
        };

        if let Ok(Value::Object(ref map)) = serde_json::from_str::<Value>(&line)
            && map.get("do").and_then(Value::as_str) == Some("cancel")
            && let Some(target_id) = map.get("id").and_then(Value::as_u64)
        {
            trigger_cancel(&cancel_state, target_id);
            continue;
        }

        if tx.send(IncomingLine::Text(line)).is_err() {
            break;
        }
    }
}

/// Signal cancellation for `target_id`. If `target_id` is currently running, interrupts
/// its DuckDB handle under the lock (so no interrupt can leak onto the next request) and
/// spawns best-effort `pg_cancel_backend` calls for any PostgreSQL connections involved,
/// storing their handles on `RunningCancel` so the worker joins them before starting the
/// next request (preventing a late cancel from hitting a subsequent query).
fn trigger_cancel(cancel_state: &Arc<Mutex<CancelState>>, target_id: u64) {
    let mut state = cancel_state.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(running) = state.running.as_mut().filter(|r| r.id == target_id) {
        running.cancelled.store(true, Ordering::SeqCst);
        if let Some(handle) = &running.interrupt {
            handle.interrupt();
        }
        let pg_targets = std::mem::take(&mut running.pg_cancel);
        for info in pg_targets {
            running.pg_cancel_handles.push(std::thread::spawn(move || {
                cancel_postgres_backend(&info);
            }));
        }
    } else {
        state.queued_cancels.insert(target_id);
    }
}

/// Live browsing session holding one or more open connections.
struct Session {
    connections: BTreeMap<String, Connection>,
    remotes: BTreeMap<String, ConnectionHandle>,
    secrets: SecretResolver,
    secret_values: Vec<String>,
    protocol: Option<PathBuf>,
    dir: PathBuf,
    snowflake_tokens: TokenCache,
    /// Generation of the cached Snowflake access token each open handle in `remotes` was
    /// opened with, so a second handle sharing `(account, env_var)` adopts a refreshed
    /// access token without waiting for a failure or causing an extra token exchange.
    snowflake_handle_generations: HashMap<String, u64>,
    /// Rotated secret values overriding the initial opening secrets in memory.
    rotated_secrets: HashMap<String, String>,
}

impl Session {
    #[cfg(test)]
    fn open(opening: Opening) -> Result<Self, DatabaseError> {
        let mut sink = Vec::new();
        Self::open_with_oauth(opening, &mut sink, None)
    }

    fn open_with_oauth(
        opening: Opening,
        out: &mut impl Write,
        oauth_base: Option<&str>,
    ) -> Result<Self, DatabaseError> {
        #[cfg(not(test))]
        let _ = oauth_base;
        #[cfg(test)]
        let snowflake_tokens = match oauth_base {
            Some(base) => TokenCache::with_base_url(base),
            None => TokenCache::default(),
        };
        #[cfg(not(test))]
        let snowflake_tokens = TokenCache::default();

        let mut session = Self {
            connections: opening.connections,
            remotes: BTreeMap::new(),
            secrets: opening.secrets,
            secret_values: opening.secret_values,
            protocol: opening.protocol,
            dir: opening.dir,
            snowflake_tokens,
            snowflake_handle_generations: HashMap::new(),
            rotated_secrets: HashMap::new(),
        };

        // Validate every opening connection locally BEFORE preparing drivers, installing
        // extensions, or exchanging any Snowflake OAuth refresh token, so invalid
        // connection settings never contact Snowflake or rotate credentials.
        for (name, conn) in &session.connections {
            crate::connection::validate_standalone(name, conn).map_err(|e| {
                scrub_error(
                    DatabaseError::new(DatabaseErrorCode::Refused, e.to_string()),
                    &session.secret_values,
                )
            })?;
        }

        // Prepare the pinned Snowflake ADBC driver once before opening ANY connection so
        // `std::env::set_var` runs while the process is strictly single-threaded (before
        // any DuckDB instance or helper thread exists). Check Apple silicon first so
        // Intel Macs get the standard `Refused` message rather than a missing-pack error.
        // In unit tests with a local `oauth_base`, skip live driver/env setup and live
        // DuckDB `open_handle` so tests never touch process env or the network.
        #[cfg(test)]
        let skip_live_snowflake_open = oauth_base.is_some();
        #[cfg(not(test))]
        let skip_live_snowflake_open = false;

        if !skip_live_snowflake_open
            && session
                .connections
                .values()
                .any(|c| c.r#type == ConnectionType::Snowflake)
        {
            if let Some(reason) =
                crate::connection::apple_silicon_refusal(ConnectionType::Snowflake)
            {
                return Err(DatabaseError::new(DatabaseErrorCode::Refused, reason));
            }
            let offline = crate::local_assets::run_plan::offline_from_env();
            super::snowflake::ensure_process_snowflake_driver_single_threaded(offline)?;
            // Also check/install DuckDB's `snowflake` extension locally before exchanging
            // any Snowflake OAuth refresh token so offline or extension refusals never
            // rotate a credential.
            let config = duckdb::Config::default()
                .with("autoinstall_known_extensions", "false")
                .map_err(|e| super::failed(&e.to_string(), &session.secret_values))?;
            let scratch = crate::scratch_duckdb::open_in_memory_with_flags(config)
                .map_err(|e| super::failed(&e.to_string(), &session.secret_values))?;
            let env_map = session.secrets.connection_env_map();
            let pins = crate::engine::ExtensionPins::new();
            for (name, conn) in &session.connections {
                if conn.r#type == ConnectionType::Snowflake {
                    super::check_and_install_extensions_for_open(
                        &scratch,
                        name,
                        conn,
                        &session.dir,
                        &env_map,
                        &pins,
                        offline,
                    )
                    .map_err(|e| scrub_error(e, &session.secret_values))?;
                }
            }
        }

        let names: Vec<String> = session.connections.keys().cloned().collect();
        for name in names {
            let conn = session.connections.get(&name).expect("exists").clone();
            let (resolved_conn, resolved_secrets) =
                session.resolve_snowflake_connection(&name, &conn, out)?;
            if skip_live_snowflake_open && conn.r#type == ConnectionType::Snowflake {
                return Err(DatabaseError::new(
                    DatabaseErrorCode::Unreachable,
                    "test oauth_base stops before opening live DuckDB connection",
                ));
            }
            let app_name = next_pg_application_name(conn.r#type);
            let handle = open_handle(
                &name,
                &resolved_conn,
                &resolved_secrets,
                &session.dir,
                Limits::default().seconds,
                app_name,
            )
            .map_err(|e| scrub_error(e, &session.secret_values))?;
            // A browsing session holds connections open across idle intervals; each
            // request starts its own clock rather than inheriting the opening deadline.
            handle.clear_first_deadline();
            session.record_snowflake_handle_generation(&name, &conn);
            session.remotes.insert(name, handle);
        }
        Ok(session)
    }

    fn snowflake_oauth_key(conn: &Connection) -> Option<(String, String)> {
        if conn.r#type != ConnectionType::Snowflake {
            return None;
        }
        if ["password", "private_key", "token"]
            .iter()
            .any(|slot| conn.credentials.contains_key(*slot))
        {
            return None;
        }
        let account = conn.host.clone()?;
        let env_var = conn.credentials.get("refresh_token")?.clone();
        Some((account, env_var))
    }

    fn record_snowflake_handle_generation(&mut self, name: &str, conn: &Connection) {
        if let Some((account, env_var)) = Self::snowflake_oauth_key(conn)
            && let Some(generation) = self.snowflake_tokens.current_generation(&account, &env_var)
        {
            self.snowflake_handle_generations
                .insert(name.to_string(), generation);
        }
    }

    /// Whether the open handle for `target` needs reopening before running a request:
    /// either `TokenCache` itself is within `REFRESH_LEAD` of expiry, or `TokenCache` has
    /// already advanced to a newer access token generation (for example via another
    /// connection or a multi-connection DuckDB query sharing `(account, env_var)`).
    fn snowflake_handle_is_stale(&self, target: &str, account: &str, env_var: &str) -> bool {
        self.snowflake_tokens.needs_refresh(account, env_var)
            || self.snowflake_handle_generations.get(target).copied()
                != self.snowflake_tokens.current_generation(account, env_var)
    }

    /// Exchange a Snowflake connection's `refresh_token` slot for a short-lived access
    /// token, emitting `{"replaced_secrets": {...}}` immediately if Snowflake rotated it.
    fn resolve_snowflake_connection(
        &mut self,
        name: &str,
        conn: &Connection,
        out: &mut impl Write,
    ) -> Result<(Connection, SecretResolver), DatabaseError> {
        let mut extras = Vec::new();
        let rewritten = self.resolve_snowflake_connection_into(name, conn, 0, out, &mut extras)?;
        let resolver = self.effective_secrets_many(extras);
        Ok((rewritten, resolver))
    }

    /// Resolve every Snowflake `refresh_token` connection in `self.connections`, giving
    /// each a distinct synthetic token variable so multiple Snowflake connections can be
    /// attached together in one multi-connection DuckDB query without colliding.
    fn resolve_all_snowflake_connections(
        &mut self,
        out: &mut impl Write,
    ) -> Result<(BTreeMap<String, Connection>, SecretResolver), DatabaseError> {
        let entries: Vec<(String, Connection)> = self
            .connections
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        let mut rewritten = BTreeMap::new();
        let mut extras = Vec::new();
        let mut idx = 0usize;
        for (name, conn) in entries {
            let before = extras.len();
            let updated =
                self.resolve_snowflake_connection_into(&name, &conn, idx, out, &mut extras)?;
            if extras.len() > before {
                idx += 1;
            }
            rewritten.insert(name, updated);
        }
        let resolver = self.effective_secrets_many(extras);
        Ok((rewritten, resolver))
    }

    fn resolve_snowflake_connection_into(
        &mut self,
        name: &str,
        conn: &Connection,
        idx: usize,
        out: &mut impl Write,
        extras: &mut Vec<(String, String)>,
    ) -> Result<Connection, DatabaseError> {
        if conn.r#type != ConnectionType::Snowflake {
            return Ok(conn.clone());
        }
        let Some(env_var) = conn.credentials.get("refresh_token") else {
            return Ok(conn.clone());
        };
        // If another auth slot is also declared, let connection validation/prelude report it.
        if ["password", "private_key", "token"]
            .iter()
            .any(|slot| conn.credentials.contains_key(*slot))
        {
            return Ok(conn.clone());
        }
        let Some(account) = conn.host.as_deref() else {
            return Err(DatabaseError::new(
                DatabaseErrorCode::Refused,
                "a snowflake connection needs host: the account identifier",
            ));
        };
        let env_map = self.effective_env_map();
        let Some(rt) = env_map.get(env_var).filter(|v| !v.trim().is_empty()) else {
            return Err(DatabaseError::new(
                DatabaseErrorCode::SignIn,
                format!("Sign in to '{name}' again"),
            ));
        };
        let resolved = self
            .snowflake_tokens
            .resolve(name, account, env_var, rt)
            .map_err(|e| scrub_error(e.for_connection(name), &self.secret_values))?;
        self.secret_values.extend(resolved.secrets_to_scrub);
        if let Some((var, new_rt)) = resolved.replaced {
            self.rotated_secrets.insert(var.clone(), new_rt.clone());
            let mut map = serde_json::Map::new();
            map.insert(var, Value::String(new_rt));
            let _ = write_line(out, &json!({ "replaced_secrets": map }));
        }
        let mut rewritten = conn.clone();
        rewritten.credentials.remove("refresh_token");
        let synthetic_var = format!("__ARC_SNOWFLAKE_ACCESS_TOKEN_{idx}");
        rewritten
            .credentials
            .insert("token".to_string(), synthetic_var.clone());
        extras.push((synthetic_var, resolved.access_token));
        Ok(rewritten)
    }

    fn effective_env_map(&self) -> HashMap<String, String> {
        let mut map = self.secrets.connection_env_map();
        for (k, v) in &self.rotated_secrets {
            map.insert(k.clone(), v.clone());
        }
        map
    }

    fn effective_secrets_many(&self, extras: Vec<(String, String)>) -> SecretResolver {
        let mut map = self.effective_env_map();
        for (k, v) in extras {
            map.insert(k, v);
        }
        SecretResolver::from_resolved_map(map)
    }

    #[cfg(test)]
    fn handle_line(
        &mut self,
        incoming: IncomingLine,
        cancel_state: &Arc<Mutex<CancelState>>,
    ) -> Value {
        let mut sink = Vec::new();
        self.handle_line_with_out(incoming, cancel_state, &mut sink)
    }

    fn handle_line_with_out(
        &mut self,
        incoming: IncomingLine,
        cancel_state: &Arc<Mutex<CancelState>>,
        out: &mut impl Write,
    ) -> Value {
        let text = match incoming {
            IncomingLine::Text(t) => t,
            IncomingLine::TooLarge => {
                return error_reply(
                    None,
                    DatabaseError::new(
                        DatabaseErrorCode::Refused,
                        "request line exceeds the 16 MiB limit",
                    ),
                    &self.secret_values,
                );
            }
            IncomingLine::InvalidUtf8 => {
                return error_reply(
                    None,
                    DatabaseError::new(
                        DatabaseErrorCode::Refused,
                        "request line must be valid UTF-8",
                    ),
                    &self.secret_values,
                );
            }
        };

        let parsed: Value = match serde_json::from_str(&text) {
            Ok(val) => val,
            Err(e) => {
                return error_reply(
                    None,
                    DatabaseError::new(
                        DatabaseErrorCode::Refused,
                        format!("invalid JSON request: {e}"),
                    ),
                    &self.secret_values,
                );
            }
        };

        let Some(obj) = parsed.as_object() else {
            return error_reply(
                None,
                DatabaseError::new(
                    DatabaseErrorCode::Refused,
                    "each request line must be a JSON object",
                ),
                &self.secret_values,
            );
        };

        let id = obj.get("id").and_then(Value::as_u64);
        let Some(id) = id else {
            return error_reply(
                None,
                DatabaseError::new(
                    DatabaseErrorCode::Refused,
                    "request must include an integer \"id\"",
                ),
                &self.secret_values,
            );
        };

        // If `cancel` arrived while this request was waiting in the queue, answer at once.
        let already_cancelled = {
            let mut state = cancel_state.lock().unwrap_or_else(|e| e.into_inner());
            state.queued_cancels.remove(&id)
        };
        if already_cancelled {
            return error_reply(
                Some(id),
                DatabaseError::new(DatabaseErrorCode::Cancelled, "the request was cancelled"),
                &self.secret_values,
            );
        }

        let request = match parse_request(obj) {
            Ok(req) => req,
            Err(err) => return error_reply(Some(id), err, &self.secret_values),
        };

        match self.execute(id, request, cancel_state, out) {
            Ok(value) => json!({ "id": id, "ok": value }),
            Err(err) => error_reply(Some(id), err, &self.secret_values),
        }
    }

    fn resolve_target_name(&self, on: Option<&str>) -> Result<String, DatabaseError> {
        match on {
            Some(name) => {
                if self.remotes.contains_key(name) {
                    Ok(name.to_string())
                } else {
                    let known: Vec<&str> = self.remotes.keys().map(String::as_str).collect();
                    Err(DatabaseError::new(
                        DatabaseErrorCode::Refused,
                        format!(
                            "unknown connection '{name}'; this session holds: {}",
                            known.join(", ")
                        ),
                    ))
                }
            }
            None if self.remotes.len() == 1 => {
                Ok(self.remotes.keys().next().cloned().unwrap_or_default())
            }
            None => {
                let known: Vec<&str> = self.remotes.keys().map(String::as_str).collect();
                Err(DatabaseError::new(
                    DatabaseErrorCode::Refused,
                    format!(
                        "name which connection with \"on\"; this session holds: {}",
                        known.join(", ")
                    ),
                ))
            }
        }
    }

    fn execute(
        &mut self,
        id: u64,
        request: Request,
        cancel_state: &Arc<Mutex<CancelState>>,
        out: &mut impl Write,
    ) -> Result<Value, DatabaseError> {
        let cancelled = Arc::new(AtomicBool::new(false));
        let _guard = ActiveRequestGuard {
            cancel_state: Arc::clone(cancel_state),
        };

        // Multi-connection DuckDB query (or a DuckDB query on a MongoDB-only session,
        // which opens a fresh in-memory DuckDB rather than reusing an attached handle)
        // runs through `query_duckdb_many` so the opened DuckDB's interrupt handle is
        // registered for `cancel`.
        if let Request::Query {
            on,
            query_in: QueryIn::DuckDb,
            sql,
            into,
            limits,
        } = &request
            && (self.remotes.len() > 1
                || self
                    .remotes
                    .values()
                    .next()
                    .is_some_and(|r| matches!(r, ConnectionHandle::MongoDb(_))))
        {
            if let Some(name) = on.as_deref() {
                let _ = self.resolve_target_name(Some(name))?;
            }
            let pg_app_name = self
                .connections
                .values()
                .any(|c| c.r#type == ConnectionType::Postgres)
                .then(|| next_pg_application_name(ConnectionType::Postgres).unwrap_or_default());
            let pg_cancel: Vec<PgCancelInfo> = pg_app_name
                .as_ref()
                .map(|app| {
                    let env = self.secrets.connection_env_map();
                    self.connections
                        .values()
                        .filter(|c| c.r#type == ConnectionType::Postgres)
                        .map(|c| PgCancelInfo {
                            connection: c.clone(),
                            dir: self.dir.clone(),
                            env: env.clone(),
                            application_name: app.clone(),
                        })
                        .collect()
                })
                .unwrap_or_default();

            {
                let mut state = cancel_state.lock().unwrap_or_else(|e| e.into_inner());
                if state.queued_cancels.remove(&id) || cancelled.load(Ordering::SeqCst) {
                    return Err(cancelled_error());
                }
                state.running = Some(RunningCancel {
                    id,
                    cancelled: Arc::clone(&cancelled),
                    interrupt: None,
                    pg_cancel,
                    pg_cancel_handles: Vec::new(),
                });
            }

            let (resolved_connections, resolved_secrets) =
                self.resolve_all_snowflake_connections(out)?;
            let cancel_for_open = Arc::clone(cancel_state);
            let sample = query_duckdb_many(
                MultiDuckDbQuery {
                    connections: &resolved_connections,
                    secrets: &resolved_secrets,
                    dir: &self.dir,
                    protocol: self.protocol.as_deref(),
                    sql,
                    into,
                    limits,
                    cancel: Some(Arc::clone(&cancelled)),
                    application_name: pg_app_name.as_deref(),
                },
                move |handle| {
                    let mut state = cancel_for_open.lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(running) = state.running.as_mut().filter(|r| r.id == id) {
                        if running.cancelled.load(Ordering::SeqCst) {
                            handle.interrupt();
                        }
                        running.interrupt = Some(handle);
                    }
                },
            )?;
            return serde_json::to_value(&sample)
                .map_err(|e| DatabaseError::new(DatabaseErrorCode::Failed, e.to_string()));
        }

        let target = self.resolve_target_name(request.on())?;
        let sf_oauth_key = self
            .connections
            .get(&target)
            .and_then(Self::snowflake_oauth_key);
        // Proactively renew a Snowflake OAuth access token before it expires (within
        // `REFRESH_LEAD`), or adopt a newer already-cached access token generation
        // refreshed by another connection sharing `(account, env_var)`.
        if let Some((ref account, ref env_var)) = sf_oauth_key
            && self.snowflake_handle_is_stale(&target, account, env_var)
            && !cancelled.load(Ordering::SeqCst)
        {
            let conn_cfg = self
                .connections
                .get(&target)
                .expect("connection exists")
                .clone();
            let (resolved_conn, resolved_secrets) =
                self.resolve_snowflake_connection(&target, &conn_cfg, out)?;
            let app_name = next_pg_application_name(conn_cfg.r#type);
            let fresh = open_handle(
                &target,
                &resolved_conn,
                &resolved_secrets,
                &self.dir,
                request.timeout_seconds(),
                app_name,
            )?;
            fresh.clear_first_deadline();
            self.record_snowflake_handle_generation(&target, &conn_cfg);
            self.remotes.insert(target.clone(), fresh);
        }
        let mut retried = false;
        loop {
            let (interrupt, pg_cancel, is_network) = {
                let remote = self.remotes.get(&target).expect("target resolved");
                (
                    remote.interrupt_handle(),
                    remote.pg_cancel_info().into_iter().collect::<Vec<_>>(),
                    remote.is_network(),
                )
            };

            // Register this handle under the lock; if cancel arrived between parsing and
            // execution (or between retry attempts), stop immediately before running.
            {
                let mut state = cancel_state.lock().unwrap_or_else(|e| e.into_inner());
                if state.queued_cancels.remove(&id) || cancelled.load(Ordering::SeqCst) {
                    // Clear any armed opening deadline (for example from a reconnect just
                    // completed) so the next request on this handle gets a fresh clock.
                    if let Some(remote) = self.remotes.get(&target) {
                        remote.clear_first_deadline();
                    }
                    return Err(cancelled_error());
                }
                state.running = Some(RunningCancel {
                    id,
                    cancelled: Arc::clone(&cancelled),
                    interrupt,
                    pg_cancel,
                    pg_cancel_handles: Vec::new(),
                });
            }

            let result = {
                let remote = self.remotes.get(&target).expect("target resolved");
                remote.set_cancel(Some(Arc::clone(&cancelled)));
                let res = run_on_attached(remote, &request, self.protocol.as_deref());
                remote.set_cancel(None);
                res
            };

            match result {
                Ok(value) => return Ok(value),
                Err(err)
                    if !retried
                        && is_network
                        && (err.code == DatabaseErrorCode::Unreachable
                            || (sf_oauth_key.is_some()
                                && err.code == DatabaseErrorCode::SignIn))
                        && !cancelled.load(Ordering::SeqCst) =>
                {
                    retried = true;
                    // On SignIn failure, invalidate TokenCache only if this handle was
                    // already on the latest cached generation; otherwise adopt the newer
                    // already-cached token without forcing an extra HTTP rotation.
                    if err.code == DatabaseErrorCode::SignIn
                        && let Some((ref account, ref env_var)) = sf_oauth_key
                        && self.snowflake_handle_generations.get(&target).copied()
                            == self.snowflake_tokens.current_generation(account, env_var)
                    {
                        self.snowflake_tokens.invalidate(account, env_var);
                    }
                    // Drop the dead connection before opening a fresh one so any lock or
                    // socket is released cleanly.
                    let conn_cfg = self
                        .connections
                        .get(&target)
                        .expect("connection exists")
                        .clone();
                    let (resolved_conn, resolved_secrets) =
                        self.resolve_snowflake_connection(&target, &conn_cfg, out)?;
                    let app_name = next_pg_application_name(conn_cfg.r#type);
                    let fresh = open_handle(
                        &target,
                        &resolved_conn,
                        &resolved_secrets,
                        &self.dir,
                        request.timeout_seconds(),
                        app_name,
                    )?;
                    self.record_snowflake_handle_generation(&target, &conn_cfg);
                    if cancelled.load(Ordering::SeqCst) {
                        fresh.clear_first_deadline();
                        self.remotes.insert(target.clone(), fresh);
                        return Err(cancelled_error());
                    }
                    self.remotes.insert(target.clone(), fresh);
                }
                Err(err) => return Err(err),
            }
        }
    }
}

/// Clears `CancelState::running` under the lock as soon as the request ends so no late
/// `cancel` interrupt can land on the next request.
struct ActiveRequestGuard {
    cancel_state: Arc<Mutex<CancelState>>,
}

impl Drop for ActiveRequestGuard {
    fn drop(&mut self) {
        let handles = {
            let mut state = self.cancel_state.lock().unwrap_or_else(|e| e.into_inner());
            state
                .running
                .take()
                .map(|r| r.pg_cancel_handles)
                .unwrap_or_default()
        };
        for handle in handles {
            let _ = handle.join();
        }
    }
}

fn run_on_attached(
    remote: &ConnectionHandle,
    request: &Request,
    protocol: Option<&Path>,
) -> Result<Value, DatabaseError> {
    let encode = |res: serde_json::Result<Value>| {
        res.map_err(|e| DatabaseError::new(DatabaseErrorCode::Failed, e.to_string()))
    };
    match request {
        Request::Tables { .. } => {
            let tables = remote.tables()?;
            encode(serde_json::to_value(&tables))
        }
        Request::Describe { table, .. } => {
            let described = remote.describe(table)?;
            encode(serde_json::to_value(&described))
        }
        Request::Sample {
            table,
            also,
            into,
            limits,
            ..
        } => {
            let sample = remote.sample(table, also, into, limits)?;
            encode(serde_json::to_value(&sample))
        }
        Request::Query {
            query_in: QueryIn::Database,
            sql,
            into,
            limits,
            ..
        } => {
            let sample = remote.query(sql, into, limits)?;
            encode(serde_json::to_value(&sample))
        }
        Request::Query {
            query_in: QueryIn::DuckDb,
            sql,
            into,
            limits,
            ..
        } => {
            let sample = remote.query_duckdb(sql, protocol, into, limits)?;
            encode(serde_json::to_value(&sample))
        }
        Request::Estimate { sql, .. } => {
            let bytes = remote.estimate(sql)?;
            Ok(json!({ "bytes": bytes }))
        }
    }
}

enum Request {
    Tables {
        on: Option<String>,
    },
    Describe {
        on: Option<String>,
        table: TableRef,
    },
    Sample {
        on: Option<String>,
        table: TableRef,
        also: Vec<TableRef>,
        into: PathBuf,
        limits: Limits,
    },
    Query {
        on: Option<String>,
        query_in: QueryIn,
        sql: String,
        into: PathBuf,
        limits: Limits,
    },
    Estimate {
        on: Option<String>,
        sql: String,
    },
}

impl Request {
    fn on(&self) -> Option<&str> {
        match self {
            Self::Tables { on }
            | Self::Describe { on, .. }
            | Self::Sample { on, .. }
            | Self::Query { on, .. }
            | Self::Estimate { on, .. } => on.as_deref(),
        }
    }

    fn timeout_seconds(&self) -> u64 {
        match self {
            Self::Sample { limits, .. } | Self::Query { limits, .. } => limits.seconds,
            _ => Limits::default().seconds,
        }
    }
}

fn parse_request(obj: &serde_json::Map<String, Value>) -> Result<Request, DatabaseError> {
    let refused = |message: String| DatabaseError::new(DatabaseErrorCode::Refused, message);
    let action = obj
        .get("do")
        .and_then(Value::as_str)
        .ok_or_else(|| refused("request must include a string \"do\"".to_string()))?;

    let on = match obj.get("on") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) if !s.trim().is_empty() => Some(s.clone()),
        Some(_) => return Err(refused("\"on\" must be a non-empty string".to_string())),
    };

    let req_string = |key: &str| -> Result<String, DatabaseError> {
        obj.get(key)
            .and_then(Value::as_str)
            .map(str::to_string)
            .ok_or_else(|| refused(format!("request \"{action}\" requires string \"{key}\"")))
    };

    let parse_table =
        |raw: &str| -> Result<TableRef, DatabaseError> { raw.parse::<TableRef>().map_err(refused) };

    let parse_limits = || -> Result<Limits, DatabaseError> {
        let defaults = Limits::default();
        let read_u64 = |key: &str, default: u64| -> Result<u64, DatabaseError> {
            match obj.get(key) {
                None | Some(Value::Null) => Ok(default),
                Some(v) => v
                    .as_u64()
                    .ok_or_else(|| refused(format!("\"{key}\" must be a whole number"))),
            }
        };
        Ok(Limits {
            rows: read_u64("rows", defaults.rows)?,
            seconds: read_u64("seconds", defaults.seconds)?,
            bytes: read_u64("bytes", defaults.bytes)?,
        })
    };

    match action {
        "tables" => Ok(Request::Tables { on }),
        "describe" => {
            let table = parse_table(&req_string("table")?)?;
            Ok(Request::Describe { on, table })
        }
        "sample" => {
            let table = parse_table(&req_string("table")?)?;
            let into = PathBuf::from(req_string("into")?);
            let also = match obj.get("with") {
                None | Some(Value::Null) => Vec::new(),
                Some(Value::Array(items)) => items
                    .iter()
                    .map(|item| {
                        let raw = item.as_str().ok_or_else(|| {
                            refused("\"with\" must be an array of table name strings".to_string())
                        })?;
                        parse_table(raw)
                    })
                    .collect::<Result<Vec<_>, _>>()?,
                Some(_) => {
                    return Err(refused(
                        "\"with\" must be an array of table name strings".to_string(),
                    ));
                }
            };
            let limits = parse_limits()?;
            Ok(Request::Sample {
                on,
                table,
                also,
                into,
                limits,
            })
        }
        "query" => {
            let sql = req_string("sql")?;
            let into = PathBuf::from(req_string("into")?);
            let query_in = match obj.get("in") {
                None | Some(Value::Null) => QueryIn::Database,
                Some(val) => serde_json::from_value::<QueryIn>(val.clone()).map_err(|_| {
                    refused("\"in\" must be \"database\" or \"duckdb\"".to_string())
                })?,
            };
            let limits = parse_limits()?;
            Ok(Request::Query {
                on,
                query_in,
                sql,
                into,
                limits,
            })
        }
        "estimate" => {
            let sql = req_string("sql")?;
            Ok(Request::Estimate { on, sql })
        }
        other => Err(refused(format!(
            "unknown request \"{other}\"; expected tables, describe, sample, query, estimate or cancel"
        ))),
    }
}

fn scrub_error(mut err: DatabaseError, secrets: &[String]) -> DatabaseError {
    if !secrets.is_empty() {
        err.message = crate::engine::scrub_secrets(&err.message, secrets);
    }
    err
}

fn error_reply(id: Option<u64>, err: DatabaseError, secrets: &[String]) -> Value {
    let err = scrub_error(err, secrets);
    json!({
        "id": id,
        "error": {
            "code": err.code,
            "message": err.message,
        }
    })
}

fn write_opening_error(out: &mut impl Write, err: &DatabaseError) -> std::io::Result<()> {
    write_line(
        out,
        &json!({
            "error": {
                "code": err.code,
                "message": err.message,
            }
        }),
    )
}

fn write_line(out: &mut impl Write, value: &Value) -> std::io::Result<()> {
    serde_json::to_writer(&mut *out, value).map_err(std::io::Error::other)?;
    out.write_all(b"\n")?;
    out.flush()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn idle_timeout_ends_the_session_cleanly() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("shop.duckdb");
        crate::scratch_duckdb::open(&db)
            .unwrap()
            .execute_batch("CREATE TABLE t(id INT); INSERT INTO t VALUES (1);")
            .unwrap();

        // Keep the writer open past the short idle timeout so only idle expiry ends it.
        let (rx, mut tx) = std::io::pipe().unwrap();
        writeln!(
            tx,
            r#"{{"connections": {{"shop": {{"type": "duckdb", "path": "shop.duckdb"}}}}}}"#
        )
        .unwrap();
        tx.flush().unwrap();

        let mut out = Vec::new();
        let started = std::time::Instant::now();
        let result = serve_io(
            BufReader::new(rx),
            &mut out,
            Some(dir.path()),
            Duration::from_millis(80),
        );
        assert!(result.is_ok(), "{result:?}");
        assert!(started.elapsed() < Duration::from_secs(2));
        let line = String::from_utf8(out).unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(line.trim()).unwrap(),
            json!({ "ready": true })
        );
        drop(tx);
    }

    #[test]
    fn malformed_opening_line_never_echoes_secret_bytes() {
        let bad = r#"{"connections": {"db": {"type": "duckdb", "path": "a.duckdb"}}, "secrets": {"PW": "ultra-secret-token-98765""#;
        let mut out = Vec::new();
        let res = serve_io(
            BufReader::new(bad.as_bytes()),
            &mut out,
            None,
            Duration::from_secs(5),
        );
        let err = res.unwrap_err();
        let stdout = String::from_utf8(out).unwrap();
        assert!(!err.contains("ultra-secret-token-98765"), "{err}");
        assert!(!stdout.contains("ultra-secret-token-98765"), "{stdout}");
        let parsed: Value = serde_json::from_str(stdout.trim()).unwrap();
        assert_eq!(parsed["error"]["code"], "refused");
    }

    #[test]
    fn queued_cancel_answers_cancelled_without_running() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("shop.duckdb");
        crate::scratch_duckdb::open(&db)
            .unwrap()
            .execute_batch("CREATE TABLE t(id INT);")
            .unwrap();

        let cancel_state = Arc::new(Mutex::new(CancelState::default()));
        let opening = read_opening(
            &mut BufReader::new(
                r#"{"connections": {"shop": {"type": "duckdb", "path": "shop.duckdb"}}}"#
                    .as_bytes(),
            ),
            Some(dir.path()),
        )
        .unwrap();
        let mut session = Session::open(opening).unwrap();
        trigger_cancel(&cancel_state, 42);
        let reply = session.handle_line(
            IncomingLine::Text(r#"{"id": 42, "do": "tables"}"#.to_string()),
            &cancel_state,
        );
        assert_eq!(reply["id"], 42);
        assert_eq!(reply["error"]["code"], "cancelled");
    }

    #[test]
    fn first_request_after_open_starts_its_own_clock() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("shop.duckdb");
        crate::scratch_duckdb::open(&db)
            .unwrap()
            .execute_batch("CREATE TABLE t(id INT); INSERT INTO t VALUES (1);")
            .unwrap();

        let opening = read_opening(
            &mut BufReader::new(
                r#"{"connections": {"shop": {"type": "duckdb", "path": "shop.duckdb"}}}"#
                    .as_bytes(),
            ),
            Some(dir.path()),
        )
        .unwrap();
        let session = Session::open(opening).unwrap();
        let ConnectionHandle::Attached(remote) = session.remotes.get("shop").unwrap() else {
            panic!("expected attached DuckDB handle");
        };
        // A session connection clears its opening deadline so a request asking for 30s
        // gets a fresh ~30s budget rather than being clamped to the opening 10s budget.
        let left = remote.clock(30).left().unwrap();
        assert!(
            left > Duration::from_secs(20),
            "expected fresh ~30s budget, got {left:?}"
        );
    }

    #[test]
    fn relative_protocol_path_resolves_against_dir() {
        let dir = tempfile::tempdir().unwrap();
        let shop = dir.path().join("shop.duckdb");
        crate::scratch_duckdb::open(&shop)
            .unwrap()
            .execute_batch("CREATE TABLE orders(id INT); INSERT INTO orders VALUES (1);")
            .unwrap();
        let proto = dir.path().join("proto.duckdb");
        crate::scratch_duckdb::open(&proto)
            .unwrap()
            .execute_batch(
                "CREATE TABLE tags(id INT, label VARCHAR); INSERT INTO tags VALUES (1, 'ok');",
            )
            .unwrap();

        let line = json!({
            "connections": { "shop": { "type": "duckdb", "path": "shop.duckdb" } },
            "protocol": "proto.duckdb",
            "dir": dir.path().to_str().unwrap(),
        })
        .to_string();
        let opening = read_opening(&mut BufReader::new(line.as_bytes()), None).unwrap();
        assert_eq!(opening.protocol.as_deref(), Some(proto.as_path()));

        let mut session = Session::open(opening).unwrap();
        let out_dir = dir.path().join("out");
        let cancel_state = Arc::new(Mutex::new(CancelState::default()));
        let reply = session.handle_line(
            IncomingLine::Text(
                json!({
                    "id": 1,
                    "do": "query",
                    "in": "duckdb",
                    "sql": "SELECT o.id, t.label FROM shop.main.orders o JOIN tags t ON o.id = t.id",
                    "into": out_dir.to_str().unwrap()
                })
                .to_string(),
            ),
            &cancel_state,
        );
        assert_eq!(reply["id"], 1, "{reply:#}");
        assert_eq!(reply["ok"]["files"][0]["rows"], 1, "{reply:#}");
    }

    #[test]
    fn cancel_interrupts_duckdb_query_on_mongodb_only_session() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let dir = tempfile::tempdir().unwrap();
        let proto = dir.path().join("proto.duckdb");
        crate::scratch_duckdb::open(&proto)
            .unwrap()
            .execute_batch("CREATE TABLE local_rows(id INT); INSERT INTO local_rows VALUES (7);")
            .unwrap();

        let line = json!({
            "connections": {
                "docs": {
                    "type": "mongodb",
                    "host": "127.0.0.1",
                    "port": port,
                    "database": "app"
                }
            },
            "protocol": "proto.duckdb",
            "dir": dir.path().to_str().unwrap(),
        })
        .to_string();
        let opening = read_opening(&mut BufReader::new(line.as_bytes()), None).unwrap();
        let mut session = Session::open(opening).unwrap();
        drop(listener);

        let cancel_state = Arc::new(Mutex::new(CancelState::default()));
        let cancel_trigger = Arc::clone(&cancel_state);
        // Wait until request 1 registers its DuckDB interrupt handle, then cancel it.
        let canceller = std::thread::spawn(move || {
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            loop {
                let ready = {
                    let state = cancel_trigger.lock().unwrap_or_else(|e| e.into_inner());
                    state
                        .running
                        .as_ref()
                        .is_some_and(|r| r.id == 1 && r.interrupt.is_some())
                };
                if ready {
                    trigger_cancel(&cancel_trigger, 1);
                    break;
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "DuckDB interrupt handle was never registered for MongoDB-only session"
                );
                std::thread::sleep(Duration::from_millis(10));
            }
        });

        let out_slow = dir.path().join("out_slow");
        let started = std::time::Instant::now();
        let slow_reply = session.handle_line(
            IncomingLine::Text(
                json!({
                    "id": 1,
                    "do": "query",
                    "on": "docs",
                    "in": "duckdb",
                    "sql": "SELECT sum(i) FROM range(100000000000) t(i)",
                    "seconds": 30,
                    "into": out_slow.to_str().unwrap()
                })
                .to_string(),
            ),
            &cancel_state,
        );
        let elapsed = started.elapsed();
        canceller.join().unwrap();
        assert_eq!(slow_reply["id"], 1, "{slow_reply:#}");
        assert_eq!(
            slow_reply["error"]["code"], "cancelled",
            "expected cancelled reply, got: {slow_reply:#}"
        );
        assert!(
            elapsed < Duration::from_secs(5),
            "cancel took too long: {elapsed:?}"
        );
        assert!(
            !out_slow.join("query.parquet").exists(),
            "cancelled query left query.parquet behind"
        );

        // Next request on the same session still succeeds cleanly.
        let out_fast = dir.path().join("out_fast");
        let fast_reply = session.handle_line(
            IncomingLine::Text(
                json!({
                    "id": 2,
                    "do": "query",
                    "on": "docs",
                    "in": "duckdb",
                    "sql": "SELECT id FROM local_rows",
                    "into": out_fast.to_str().unwrap()
                })
                .to_string(),
            ),
            &cancel_state,
        );
        assert_eq!(fast_reply["id"], 2, "{fast_reply:#}");
        assert_eq!(fast_reply["ok"]["files"][0]["rows"], 1, "{fast_reply:#}");
    }

    /// Spawn a tiny local OAuth token server for `serve_io_with` tests.
    fn spawn_oauth_server(
        status: u16,
        body: &'static str,
    ) -> (String, std::thread::JoinHandle<()>) {
        use std::io::Read as _;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = std::thread::spawn(move || {
            let deadline = std::time::Instant::now() + Duration::from_secs(10);
            let mut stream = loop {
                match listener.accept() {
                    Ok((stream, _)) => break stream,
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        if std::time::Instant::now() >= deadline {
                            return;
                        }
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => return,
                }
            };
            let _ = stream.set_nonblocking(false);
            let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut content_len = 0usize;
            loop {
                let mut line = String::new();
                let n = reader.read_line(&mut line).unwrap_or(0);
                if n == 0 || line == "\r\n" || line == "\n" {
                    break;
                }
                if let Some((k, v)) = line.split_once(':')
                    && k.trim().eq_ignore_ascii_case("content-length")
                {
                    content_len = v.trim().parse().unwrap_or(0);
                }
            }
            if content_len > 0 {
                let mut sink = vec![0u8; content_len];
                let _ = reader.read_exact(&mut sink);
            }
            let reason = if status == 200 { "OK" } else { "Bad Request" };
            let resp = format!(
                "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\n\
                 Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(resp.as_bytes());
            let _ = stream.flush();
        });
        (format!("http://{addr}"), handle)
    }

    #[test]
    fn signing_in_needs_no_earlier_sign_in() {
        let (base, srv) = spawn_oauth_server(
            200,
            r#"{"access_token":"at_1","refresh_token":"rt_brand_new","username":"ARCFORM_TEST","expires_in":600}"#,
        );

        let opening = json!({
            "sign_in": "warehouse",
            "connections": {
                "warehouse": {
                    "type": "snowflake",
                    "host": "acme-prod",
                    "options": { "role": "ARCFORM_TEST" },
                    "credentials": { "refresh_token": "SF_REFRESH_TOKEN" }
                }
            }
        })
        .to_string()
            + "\n";

        // Pipe stdout of `serve_io_with` so a helper thread can read `{"open": ...}` and
        // simulate the browser callback.
        let (line_tx, line_rx) = mpsc::channel::<String>();
        struct ChannelWriter {
            buf: Vec<u8>,
            tx: mpsc::Sender<String>,
        }
        impl Write for ChannelWriter {
            fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
                self.buf.extend_from_slice(data);
                while let Some(pos) = self.buf.iter().position(|&b| b == b'\n') {
                    let line: Vec<u8> = self.buf.drain(..=pos).collect();
                    let text = String::from_utf8_lossy(&line).trim().to_string();
                    let _ = self.tx.send(text);
                }
                Ok(data.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let serve_thread = std::thread::spawn(move || {
            let mut out = ChannelWriter {
                buf: Vec::new(),
                tx: line_tx,
            };
            serve_io_with(
                BufReader::new(std::io::Cursor::new(opening.into_bytes())),
                &mut out,
                None,
                Duration::from_secs(5),
                Duration::from_secs(5),
                Some(&base),
            )
        });

        let open_line: Value =
            serde_json::from_str(&line_rx.recv_timeout(Duration::from_secs(5)).unwrap()).unwrap();
        let open_url = open_line["open"].as_str().expect("open URL");
        let parsed = url::Url::parse(open_url).unwrap();
        let params: HashMap<String, String> = parsed.query_pairs().into_owned().collect();
        assert_eq!(params["client_id"], "LOCAL_APPLICATION");
        assert_eq!(params["code_challenge_method"], "S256");

        let redirect = url::Url::parse(&params["redirect_uri"]).unwrap();
        let host = redirect.host_str().unwrap();
        let port = redirect.port().unwrap();
        let mut stream = std::net::TcpStream::connect((host, port)).unwrap();
        write!(
            stream,
            "GET {}?code=code_ok_1&state={} HTTP/1.1\r\nHost: {host}:{port}\r\nConnection: close\r\n\r\n",
            redirect.path(),
            params["state"]
        )
        .unwrap();

        let signed_line: Value =
            serde_json::from_str(&line_rx.recv_timeout(Duration::from_secs(5)).unwrap()).unwrap();
        assert_eq!(signed_line["signed_in"]["refresh_token"], "rt_brand_new");
        assert_eq!(signed_line["signed_in"]["user"], "ARCFORM_TEST");

        serve_thread.join().unwrap().unwrap();
        srv.join().unwrap();
    }

    #[test]
    fn a_replaced_refresh_token_is_reported_by_a_session() {
        let (base, srv) = spawn_oauth_server(
            200,
            r#"{"access_token":"at_session_1","refresh_token":"rt_rotated_session_2","expires_in":600}"#,
        );
        let opening = json!({
            "connections": {
                "warehouse": {
                    "type": "snowflake",
                    "host": "acme-prod",
                    "credentials": { "refresh_token": "SF_REFRESH_TOKEN" }
                }
            },
            "secrets": {
                "SF_REFRESH_TOKEN": "rt_old_session_1"
            }
        })
        .to_string()
            + "\n";

        let mut out = Vec::new();
        let _ = serve_io_with(
            BufReader::new(std::io::Cursor::new(opening.into_bytes())),
            &mut out,
            None,
            Duration::from_secs(5),
            Duration::from_secs(5),
            Some(&base),
        );
        srv.join().unwrap();

        let text = String::from_utf8(out).unwrap();
        let lines: Vec<Value> = text
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert!(
            lines
                .iter()
                .any(|l| { l["replaced_secrets"]["SF_REFRESH_TOKEN"] == "rt_rotated_session_2" }),
            "expected replaced_secrets line, got: {lines:#?}"
        );
    }

    #[test]
    fn invalid_snowflake_connection_in_serve_refuses_before_contacting_oauth() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let hits_clone = Arc::clone(&hits);
        let _srv = std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                hits_clone.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let body = r#"{"access_token":"at","refresh_token":"rt","expires_in":600}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = std::io::Write::write_all(&mut stream, resp.as_bytes());
            }
        });
        let base = format!("http://{addr}");
        let opening = json!({
            "connections": {
                "warehouse": {
                    "type": "snowflake",
                    "host": "acme-prod",
                    "options": { "not_a_valid_option": "oops" },
                    "credentials": { "refresh_token": "SF_REFRESH_TOKEN" }
                }
            },
            "secrets": {
                "SF_REFRESH_TOKEN": "rt_invalid_conn_must_not_exchange"
            }
        })
        .to_string()
            + "\n";

        let mut out = Vec::new();
        let _ = serve_io_with(
            BufReader::new(std::io::Cursor::new(opening.into_bytes())),
            &mut out,
            None,
            Duration::from_secs(5),
            Duration::from_secs(5),
            Some(&base),
        );
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("refused"), "expected refused error: {text}");
        assert!(
            !text.contains("rt_invalid_conn_must_not_exchange"),
            "secret must not leak: {text}"
        );
        assert_eq!(
            hits.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "OAuth server must not be contacted when connection validation fails"
        );
    }

    #[test]
    fn validation_error_in_serve_scrubs_secret_misplaced_in_option_value() {
        let opening = json!({
            "connections": {
                "app_mongo": {
                    "type": "mongodb",
                    "host": "mongo.internal",
                    "database": "app",
                    "options": { "tls": "super_secret_misplaced_pw_999" },
                    "credentials": { "password": "MONGO_PW" }
                }
            },
            "secrets": {
                "MONGO_PW": "super_secret_misplaced_pw_999"
            }
        })
        .to_string()
            + "\n";

        let mut out = Vec::new();
        let res = serve_io_with(
            BufReader::new(std::io::Cursor::new(opening.into_bytes())),
            &mut out,
            None,
            Duration::from_secs(5),
            Duration::from_secs(5),
            None,
        );
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("refused"), "expected refused reply: {text}");
        assert!(
            !text.contains("super_secret_misplaced_pw_999"),
            "misplaced secret leaked in serve stdout: {text}"
        );
        if let Err(err) = res {
            assert!(
                !err.to_string().contains("super_secret_misplaced_pw_999"),
                "misplaced secret leaked in serve Err: {err}"
            );
        }
    }

    #[test]
    fn an_expired_sign_in_in_a_session_gives_sign_in_code() {
        let (base, srv) = spawn_oauth_server(
            400,
            r#"{"error":"invalid_grant","message":"Refresh token expired"}"#,
        );
        let opening = json!({
            "connections": {
                "warehouse": {
                    "type": "snowflake",
                    "host": "acme-prod",
                    "credentials": { "refresh_token": "SF_REFRESH_TOKEN" }
                }
            },
            "secrets": {
                "SF_REFRESH_TOKEN": "rt_expired_session_1"
            }
        })
        .to_string()
            + "\n";

        let mut out = Vec::new();
        let res = serve_io_with(
            BufReader::new(std::io::Cursor::new(opening.into_bytes())),
            &mut out,
            None,
            Duration::from_secs(5),
            Duration::from_secs(5),
            Some(&base),
        );
        srv.join().unwrap();

        assert!(res.is_err());
        let text = String::from_utf8(out).unwrap();
        let reply: Value = serde_json::from_str(text.lines().next().unwrap()).unwrap();
        assert_eq!(reply["error"]["code"], "sign_in", "{reply:#}");
        assert_eq!(
            reply["error"]["message"], "Sign in to 'warehouse' again",
            "{reply:#}"
        );
        assert!(!text.contains("rt_expired_session_1"), "{text}");
    }

    #[test]
    fn multi_connection_snowflake_resolution_uses_distinct_synthetic_token_vars() {
        use std::io::Read as _;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = std::thread::spawn(move || {
            for body in [
                r#"{"access_token":"at_alpha","expires_in":600}"#,
                r#"{"access_token":"at_beta","expires_in":600}"#,
            ] {
                let Ok((mut stream, _)) = listener.accept() else {
                    break;
                };
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut content_len = 0usize;
                loop {
                    let mut line = String::new();
                    let n = reader.read_line(&mut line).unwrap_or(0);
                    if n == 0 || line == "\r\n" || line == "\n" {
                        break;
                    }
                    if let Some((k, v)) = line.split_once(':')
                        && k.trim().eq_ignore_ascii_case("content-length")
                    {
                        content_len = v.trim().parse().unwrap_or(0);
                    }
                }
                if content_len > 0 {
                    let mut sink = vec![0u8; content_len];
                    let _ = reader.read_exact(&mut sink);
                }
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\
                     Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes());
                let _ = stream.flush();
            }
        });

        let line = json!({
            "connections": {
                "alpha": {
                    "type": "snowflake",
                    "host": "acct-alpha",
                    "credentials": { "refresh_token": "SF_RT_ALPHA" }
                },
                "beta": {
                    "type": "snowflake",
                    "host": "acct-beta",
                    "credentials": { "refresh_token": "SF_RT_BETA" }
                }
            },
            "secrets": {
                "SF_RT_ALPHA": "rt_alpha_1",
                "SF_RT_BETA": "rt_beta_1"
            }
        })
        .to_string();
        let opening = read_opening(&mut BufReader::new(line.as_bytes()), None).unwrap();
        let mut session = Session {
            connections: opening.connections,
            remotes: BTreeMap::new(),
            secrets: opening.secrets,
            secret_values: opening.secret_values,
            protocol: opening.protocol,
            dir: opening.dir,
            snowflake_tokens: TokenCache::with_base_url(format!("http://{addr}")),
            snowflake_handle_generations: HashMap::new(),
            rotated_secrets: HashMap::new(),
        };
        let mut out = Vec::new();
        let (rewritten, resolver) = session.resolve_all_snowflake_connections(&mut out).unwrap();
        srv.join().unwrap();

        let alpha_var = rewritten["alpha"].credentials["token"].as_str();
        let beta_var = rewritten["beta"].credentials["token"].as_str();
        assert_ne!(alpha_var, beta_var);
        assert_eq!(
            resolver.resolve_value(alpha_var).as_deref(),
            Some("at_alpha")
        );
        assert_eq!(resolver.resolve_value(beta_var).as_deref(), Some("at_beta"));
    }

    #[cfg(feature = "http-fetch")]
    #[test]
    fn second_snowflake_handle_detects_stale_generation_and_adopts_cached_token_without_extra_http()
    {
        use std::net::TcpListener;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_bg = Arc::clone(&hits);
        let srv = std::thread::spawn(move || {
            // Serve exactly two exchanges: AT1 (expires_in=1 so it is immediately inside
            // REFRESH_LEAD) and AT2 (expires_in=600 so it stays fresh).
            for body in [
                r#"{"access_token":"at_gen_1","expires_in":1}"#,
                r#"{"access_token":"at_gen_2","expires_in":600}"#,
            ] {
                let Ok((mut stream, _)) = listener.accept() else {
                    break;
                };
                hits_bg.fetch_add(1, Ordering::SeqCst);
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut content_len = 0usize;
                loop {
                    let mut line = String::new();
                    let n = reader.read_line(&mut line).unwrap_or(0);
                    if n == 0 || line == "\r\n" || line == "\n" {
                        break;
                    }
                    if let Some((k, v)) = line.split_once(':')
                        && k.trim().eq_ignore_ascii_case("content-length")
                    {
                        content_len = v.trim().parse().unwrap_or(0);
                    }
                }
                if content_len > 0 {
                    let mut sink = vec![0u8; content_len];
                    let _ = reader.read_exact(&mut sink);
                }
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\
                     Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes());
                let _ = stream.flush();
            }
        });

        let line = json!({
            "connections": {
                "conn_a": {
                    "type": "snowflake",
                    "host": "acct-shared",
                    "credentials": { "refresh_token": "SF_RT_SHARED" }
                },
                "conn_b": {
                    "type": "snowflake",
                    "host": "acct-shared",
                    "credentials": { "refresh_token": "SF_RT_SHARED" }
                }
            },
            "secrets": { "SF_RT_SHARED": "rt_shared_1" }
        })
        .to_string();
        let opening = read_opening(&mut BufReader::new(line.as_bytes()), None).unwrap();
        let mut session = Session {
            connections: opening.connections,
            remotes: BTreeMap::new(),
            secrets: opening.secrets,
            secret_values: opening.secret_values,
            protocol: opening.protocol,
            dir: opening.dir,
            snowflake_tokens: TokenCache::with_base_url(format!("http://{addr}")),
            snowflake_handle_generations: HashMap::new(),
            rotated_secrets: HashMap::new(),
        };
        let mut out = Vec::new();
        let conn_a = session.connections["conn_a"].clone();
        let conn_b = session.connections["conn_b"].clone();

        // 1. Both handles start on generation 1 (AT1, expires_in=1).
        let _ = session
            .resolve_snowflake_connection("conn_a", &conn_a, &mut out)
            .unwrap();
        session.record_snowflake_handle_generation("conn_a", &conn_a);
        session.record_snowflake_handle_generation("conn_b", &conn_b);
        assert_eq!(hits.load(Ordering::SeqCst), 1);

        // 2. conn_a refreshes TokenCache to generation 2 (AT2, expires_in=600).
        let (_, resolver_a2) = session
            .resolve_snowflake_connection("conn_a", &conn_a, &mut out)
            .unwrap();
        session.record_snowflake_handle_generation("conn_a", &conn_a);
        assert_eq!(
            resolver_a2
                .resolve_value("__ARC_SNOWFLAKE_ACCESS_TOKEN_0")
                .as_deref(),
            Some("at_gen_2")
        );
        assert_eq!(hits.load(Ordering::SeqCst), 2);
        assert!(!session.snowflake_handle_is_stale("conn_a", "acct-shared", "SF_RT_SHARED"));

        // 3. conn_b is still on generation 1 even though TokenCache itself is fresh (AT2),
        //    so `snowflake_handle_is_stale` MUST return true and resolving conn_b adopts AT2
        //    with ZERO extra HTTP calls!
        assert!(session.snowflake_handle_is_stale("conn_b", "acct-shared", "SF_RT_SHARED"));
        let (_, resolver_b2) = session
            .resolve_snowflake_connection("conn_b", &conn_b, &mut out)
            .unwrap();
        session.record_snowflake_handle_generation("conn_b", &conn_b);
        srv.join().unwrap();

        assert_eq!(
            resolver_b2
                .resolve_value("__ARC_SNOWFLAKE_ACCESS_TOKEN_0")
                .as_deref(),
            Some("at_gen_2")
        );
        assert_eq!(
            hits.load(Ordering::SeqCst),
            2,
            "stale handle must adopt cached AT2 with zero extra HTTP calls"
        );
        assert!(!session.snowflake_handle_is_stale("conn_b", "acct-shared", "SF_RT_SHARED"));
    }
}
