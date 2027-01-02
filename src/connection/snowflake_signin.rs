//! Snowflake browser OAuth (`SNOWFLAKE$LOCAL_APPLICATION`) sign-in and refresh-token
//! exchange.
//!
//! `arc` opens no browser itself. [`begin`] listens on `127.0.0.1` on an ephemeral port
//! and returns the Snowflake authorise URL (carrying PKCE `S256` and a random `state`)
//! for the caller to open. [`Pending::finish`] waits for the loopback callback, verifies
//! `state`, and exchanges the authorisation code for a refresh token. [`access_token`]
//! swaps a refresh token for a short-lived access token and returns any replacement
//! refresh token Snowflake issues.
//!
//! No token, authorisation code, PKCE verifier or `state` ever appears in an error
//! message, and HTTP redirects are never followed with credentials.

use std::collections::BTreeMap;
use std::fmt;
use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::time::{Duration, Instant};

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde::Deserialize;
use sha2::{Digest, Sha256};

use crate::database::{DatabaseError, DatabaseErrorCode};
use crate::error::Error;

/// Snowflake's built-in desktop OAuth client identifier (`SNOWFLAKE$LOCAL_APPLICATION`).
const CLIENT_ID: &str = "LOCAL_APPLICATION";

/// Path on `127.0.0.1:<port>` where Snowflake's `SNOWFLAKE$LOCAL_APPLICATION`
/// integration returns the authorisation code (`http://127.0.0.1:<port>` -> `GET /?...`).
const CALLBACK_PATH: &str = "/";

/// Default lifetime when Snowflake's token response omits `expires_in` (ten minutes).
const DEFAULT_EXPIRES_IN: Duration = Duration::from_secs(600);

/// Access tokens are reused within a run or session until two minutes before expiry.
pub(crate) const REFRESH_LEAD: Duration = Duration::from_secs(120);

/// Maximum size of the loopback HTTP request line and headers read from the browser.
const MAX_CALLBACK_LINE_BYTES: usize = 16 * 1024;

/// Maximum size of a JSON body accepted from Snowflake's `/oauth/token-request` endpoint.
#[cfg(feature = "http-fetch")]
const MAX_TOKEN_RESPONSE_BYTES: usize = 1024 * 1024;

/// Connect timeout for Snowflake's token endpoint.
#[cfg(feature = "http-fetch")]
const HTTP_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// Read/write timeout for Snowflake's token endpoint.
#[cfg(feature = "http-fetch")]
const HTTP_IO_TIMEOUT: Duration = Duration::from_secs(30);

/// URL the caller opens in a browser to complete Snowflake sign-in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignIn {
    pub url: String,
}

/// Long-lived refresh token returned once the user signs in at the browser.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RefreshToken {
    pub refresh_token: String,
    pub user: String,
}

/// Short-lived OAuth access token obtained from a refresh token, with any replacement
/// refresh token Snowflake returned alongside it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Access {
    pub token: String,
    pub expires_in: Duration,
    /// A new refresh token, when Snowflake rotates the previous one.
    pub replaced: Option<String>,
}

/// Classification of a Snowflake sign-in or token-exchange failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SignInErrorKind {
    /// Snowflake rejected the refresh token (HTTP 400 / invalid grant); the user must sign in again.
    Expired,
    /// Sign-in or token exchange was rejected by Snowflake or cancelled by the user.
    SignIn,
    /// Caller input or callback validation failed (invalid account/role, mismatched state, redirect).
    Refused,
    /// Could not reach Snowflake's token endpoint.
    Unreachable,
    /// Timed out waiting for the browser callback.
    TimeLimit,
    /// Unexpected local or protocol failure.
    Failed,
}

/// Error returned by Snowflake OAuth sign-in and token exchange.
///
/// Guaranteed never to contain any refresh token, access token, authorisation code,
/// PKCE verifier, or OAuth `state`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignInError {
    pub kind: SignInErrorKind,
    pub message: String,
}

impl SignInError {
    fn new(kind: SignInErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
        }
    }

    fn expired() -> Self {
        Self::new(
            SignInErrorKind::Expired,
            "Snowflake sign-in has expired; sign in again",
        )
    }

    fn scrubbed(mut self, secrets: &[&str]) -> Self {
        self.message = scrub_secrets(&self.message, secrets);
        self
    }

    /// Format this error for a named connection in `arc database` / `arc database serve`.
    pub(crate) fn for_connection(&self, name: &str) -> DatabaseError {
        match self.kind {
            SignInErrorKind::Expired => DatabaseError::new(
                DatabaseErrorCode::SignIn,
                format!("Sign in to '{name}' again"),
            ),
            SignInErrorKind::SignIn => {
                DatabaseError::new(DatabaseErrorCode::SignIn, self.message.clone())
            }
            SignInErrorKind::Refused => {
                DatabaseError::new(DatabaseErrorCode::Refused, self.message.clone())
            }
            SignInErrorKind::Unreachable => {
                DatabaseError::new(DatabaseErrorCode::Unreachable, self.message.clone())
            }
            SignInErrorKind::TimeLimit => {
                DatabaseError::new(DatabaseErrorCode::TimeLimit, self.message.clone())
            }
            SignInErrorKind::Failed => {
                DatabaseError::new(DatabaseErrorCode::Failed, self.message.clone())
            }
        }
    }

    /// Format this error as a pre-step-1 run failure for `arc run`.
    pub(crate) fn into_run_error(self, name: &str) -> Error {
        let reason = match self.kind {
            SignInErrorKind::Expired => format!("Sign in to '{name}' again"),
            _ => self.message,
        };
        Error::ConnectionUnavailable {
            connection: name.to_string(),
            reason,
        }
    }
}

impl fmt::Display for SignInError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for SignInError {}

/// An active loopback listener waiting for Snowflake's browser callback.
pub struct Pending {
    listener: TcpListener,
    base_url: String,
    redirect_uri: String,
    code_verifier: String,
    state: String,
}

/// Normalise a Snowflake `host` value into its bare lowercase account identifier,
/// accepting either `org-acct` or `org-acct.snowflakecomputing.com` in any case.
pub(crate) fn normalize_snowflake_account(account: &str) -> String {
    let trimmed = account.trim();
    let lower = trimmed.to_ascii_lowercase();
    lower
        .strip_suffix(".snowflakecomputing.com")
        .unwrap_or(&lower)
        .to_string()
}

/// Validate a Snowflake account identifier and build its `https://<account>.snowflakecomputing.com`
/// origin.
pub(crate) fn snowflake_origin(account: &str) -> Result<String, SignInError> {
    let normalized = normalize_snowflake_account(account);
    if normalized.is_empty() {
        return Err(SignInError::new(
            SignInErrorKind::Refused,
            "a snowflake connection needs host: the account identifier",
        ));
    }
    let valid_chars = normalized
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'));
    let bad_edges = normalized.starts_with(['.', '-', '_'])
        || normalized.ends_with(['.', '-', '_'])
        || normalized.contains("..");
    if !valid_chars || bad_edges {
        return Err(SignInError::new(
            SignInErrorKind::Refused,
            "give the Snowflake account identifier alone (letters, digits, '-', '_' or '.'), \
             as in orgname-account",
        ));
    }
    Ok(format!("https://{normalized}.snowflakecomputing.com"))
}

/// Validate an optional Snowflake role name before placing it in an OAuth `scope`.
/// Rejects whitespace and control characters so a role cannot inject additional scopes.
fn validate_role(role: Option<&str>) -> Result<Option<String>, SignInError> {
    let Some(raw) = role else {
        return Ok(None);
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    if trimmed
        .chars()
        .any(|c| c.is_whitespace() || c.is_control() || matches!(c, '&' | '?' | '#'))
    {
        return Err(SignInError::new(
            SignInErrorKind::Refused,
            "Snowflake options.role cannot contain whitespace or control characters",
        ));
    }
    Ok(Some(trimmed.to_string()))
}

/// Begin a Snowflake browser OAuth sign-in for `account` and optional `role`.
///
/// Binds a loopback listener on `127.0.0.1` on an ephemeral port and returns the URL the
/// caller should open in a browser along with the [`Pending`] handle to await completion.
pub fn begin(account: &str, role: Option<&str>) -> Result<(SignIn, Pending), SignInError> {
    let origin = snowflake_origin(account)?;
    begin_at(&origin, role)
}

/// Same as [`begin`], targeting an explicit OAuth origin (used by tests with a local server).
pub(crate) fn begin_at(
    base_url: &str,
    role: Option<&str>,
) -> Result<(SignIn, Pending), SignInError> {
    let base = base_url.trim_end_matches('/').to_string();
    let role = validate_role(role)?;

    let listener = TcpListener::bind("127.0.0.1:0").map_err(|e| {
        SignInError::new(
            SignInErrorKind::Failed,
            format!("could not listen on 127.0.0.1 for Snowflake sign-in callback: {e}"),
        )
    })?;
    let port = listener
        .local_addr()
        .map_err(|e| {
            SignInError::new(
                SignInErrorKind::Failed,
                format!("could not read local callback port: {e}"),
            )
        })?
        .port();
    let redirect_uri = format!("http://127.0.0.1:{port}");

    let code_verifier = random_token_32()?;
    let code_challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(code_verifier.as_bytes()));
    let state = random_token_32()?;

    let scope = match role {
        Some(role) => format!("refresh_token session:role:{role}"),
        None => "refresh_token".to_string(),
    };

    let mut authorize_url = url::Url::parse(&format!("{base}/oauth/authorize")).map_err(|_| {
        SignInError::new(
            SignInErrorKind::Refused,
            "could not construct Snowflake authorise URL",
        )
    })?;
    authorize_url
        .query_pairs_mut()
        .append_pair("client_id", CLIENT_ID)
        .append_pair("response_type", "code")
        .append_pair("redirect_uri", &redirect_uri)
        .append_pair("code_challenge", &code_challenge)
        .append_pair("code_challenge_method", "S256")
        .append_pair("state", &state)
        .append_pair("scope", &scope);

    let sign_in = SignIn {
        url: authorize_url.into(),
    };
    let pending = Pending {
        listener,
        base_url: base,
        redirect_uri,
        code_verifier,
        state,
    };
    Ok((sign_in, pending))
}

impl Pending {
    /// Wait up to `wait` for Snowflake to redirect the browser to the loopback callback,
    /// verify `state`, and exchange the authorisation code for a [`RefreshToken`].
    pub fn finish(self, wait: Duration) -> Result<RefreshToken, SignInError> {
        let deadline = Instant::now() + wait;
        self.listener.set_nonblocking(true).map_err(|e| {
            SignInError::new(
                SignInErrorKind::Failed,
                format!("could not configure Snowflake callback listener: {e}"),
            )
        })?;

        loop {
            match self.listener.accept() {
                Ok((mut stream, _)) => {
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    let io_timeout = remaining
                        .min(Duration::from_secs(5))
                        .max(Duration::from_millis(100));
                    let _ = stream.set_nonblocking(false);
                    let _ = stream.set_read_timeout(Some(io_timeout));
                    let _ = stream.set_write_timeout(Some(io_timeout));

                    match read_callback_target(&mut stream) {
                        Ok(Some(target)) => {
                            let parsed = match parse_callback_url(&target) {
                                Some(url) => url,
                                None => {
                                    write_http_html(
                                        &mut stream,
                                        "400 Bad Request",
                                        "Invalid sign-in callback request.",
                                    );
                                    return Err(SignInError::new(
                                        SignInErrorKind::Refused,
                                        "Snowflake sign-in callback request was malformed",
                                    ));
                                }
                            };

                            // Real browsers often probe `/favicon.ico` alongside `/callback`.
                            if parsed.path() != CALLBACK_PATH {
                                write_http_html(&mut stream, "404 Not Found", "Not found.");
                                continue;
                            }

                            let mut code: Option<String> = None;
                            let mut returned_state: Option<String> = None;
                            let mut oauth_error: Option<String> = None;
                            for (k, v) in parsed.query_pairs() {
                                match k.as_ref() {
                                    "code" => code = Some(v.into_owned()),
                                    "state" => returned_state = Some(v.into_owned()),
                                    "error" => oauth_error = Some(v.into_owned()),
                                    _ => {}
                                }
                            }

                            if let Some(err_code) = oauth_error {
                                write_http_html(
                                    &mut stream,
                                    "400 Bad Request",
                                    "Snowflake sign-in was cancelled or refused. You can close this tab.",
                                );
                                let safe = safe_oauth_error_code(&err_code);
                                return Err(SignInError::new(
                                    SignInErrorKind::SignIn,
                                    match safe {
                                        Some(c) => format!("Snowflake sign-in was refused ({c})"),
                                        None => "Snowflake sign-in was refused".to_string(),
                                    },
                                )
                                .scrubbed(&[&self.state, &self.code_verifier]));
                            }

                            let state_ok = returned_state.as_deref().is_some_and(|s| {
                                constant_time_eq(s.as_bytes(), self.state.as_bytes())
                            });
                            if !state_ok {
                                write_http_html(
                                    &mut stream,
                                    "400 Bad Request",
                                    "Snowflake sign-in was rejected because the state did not match. You can close this tab.",
                                );
                                let mut secrets: Vec<&str> = vec![&self.state, &self.code_verifier];
                                if let Some(ref c) = code {
                                    secrets.push(c);
                                }
                                if let Some(ref s) = returned_state {
                                    secrets.push(s);
                                }
                                return Err(SignInError::new(
                                    SignInErrorKind::Refused,
                                    "Snowflake sign-in callback state did not match",
                                )
                                .scrubbed(&secrets));
                            }

                            let Some(code) = code.filter(|c| !c.is_empty()) else {
                                write_http_html(
                                    &mut stream,
                                    "400 Bad Request",
                                    "Snowflake sign-in callback did not include an authorisation code.",
                                );
                                return Err(SignInError::new(
                                    SignInErrorKind::SignIn,
                                    "Snowflake sign-in callback omitted the authorisation code",
                                )
                                .scrubbed(&[&self.state, &self.code_verifier]));
                            };

                            let exchanged = exchange_authorization_code(
                                &self.base_url,
                                &code,
                                &self.redirect_uri,
                                &self.code_verifier,
                            );
                            match exchanged {
                                Ok(rt) => {
                                    write_http_html(
                                        &mut stream,
                                        "200 OK",
                                        "Signed in to Snowflake. You can close this tab.",
                                    );
                                    return Ok(rt);
                                }
                                Err(err) => {
                                    write_http_html(
                                        &mut stream,
                                        "500 Internal Server Error",
                                        "Could not complete Snowflake sign-in. You can close this tab.",
                                    );
                                    return Err(err.scrubbed(&[
                                        &self.state,
                                        &self.code_verifier,
                                        &code,
                                    ]));
                                }
                            }
                        }
                        Ok(None) => {
                            // Empty / non-GET probe connection; ignore and keep listening.
                            continue;
                        }
                        Err(_) => {
                            // Transient read failure on a stray local connection; keep waiting until deadline.
                            continue;
                        }
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    if Instant::now() >= deadline {
                        return Err(SignInError::new(
                            SignInErrorKind::TimeLimit,
                            "timed out waiting for Snowflake sign-in in the browser",
                        ));
                    }
                    let sleep_for = deadline
                        .saturating_duration_since(Instant::now())
                        .min(Duration::from_millis(25));
                    std::thread::sleep(sleep_for);
                }
                Err(e) => {
                    return Err(SignInError::new(
                        SignInErrorKind::Failed,
                        format!("Snowflake callback listener failed: {e}"),
                    ));
                }
            }
        }
    }
}

/// Exchange a Snowflake refresh token for a short-lived OAuth access token.
pub fn access_token(account: &str, refresh_token: &str) -> Result<Access, SignInError> {
    let origin = snowflake_origin(account)?;
    access_token_at(&origin, refresh_token)
}

/// Same as [`access_token`], targeting an explicit OAuth origin (used by tests with a local server).
pub(crate) fn access_token_at(base_url: &str, refresh_token: &str) -> Result<Access, SignInError> {
    if refresh_token.trim().is_empty() {
        return Err(SignInError::expired());
    }
    let url = format!("{}/oauth/token-request", base_url.trim_end_matches('/'));
    let form = [
        ("grant_type", "refresh_token"),
        ("refresh_token", refresh_token),
        ("client_id", CLIENT_ID),
    ];
    let body = post_token_request(&url, &form, true, &[refresh_token])?;
    parse_access_response(&body, refresh_token)
}

fn exchange_authorization_code(
    base_url: &str,
    code: &str,
    redirect_uri: &str,
    code_verifier: &str,
) -> Result<RefreshToken, SignInError> {
    let url = format!("{}/oauth/token-request", base_url.trim_end_matches('/'));
    let form = [
        ("grant_type", "authorization_code"),
        ("code", code),
        ("redirect_uri", redirect_uri),
        ("code_verifier", code_verifier),
        ("client_id", CLIENT_ID),
    ];
    let body = post_token_request(&url, &form, false, &[code, code_verifier])?;
    parse_refresh_response(&body, &[code, code_verifier])
}

#[derive(Deserialize)]
struct TokenResponseBody {
    #[serde(default)]
    access_token: Option<String>,
    #[serde(default)]
    refresh_token: Option<String>,
    #[serde(default)]
    expires_in: Option<u64>,
    #[serde(default)]
    username: Option<String>,
    #[serde(default)]
    user: Option<String>,
    #[serde(default)]
    error: Option<String>,
}

fn parse_refresh_response(body: &str, extra_secrets: &[&str]) -> Result<RefreshToken, SignInError> {
    let parsed: TokenResponseBody = serde_json::from_str(body).map_err(|_| {
        SignInError::new(
            SignInErrorKind::Failed,
            "Snowflake returned an unreadable OAuth token response",
        )
        .scrubbed(extra_secrets)
    })?;
    if let Some(err_code) = parsed.error.as_deref().filter(|s| !s.is_empty()) {
        let safe = safe_oauth_error_code(err_code);
        return Err(SignInError::new(
            SignInErrorKind::SignIn,
            match safe {
                Some(c) => format!("Snowflake refused the sign-in ({c})"),
                None => "Snowflake refused the sign-in".to_string(),
            },
        )
        .scrubbed(extra_secrets));
    }
    let Some(refresh_token) = parsed.refresh_token.filter(|s| !s.is_empty()) else {
        return Err(SignInError::new(
            SignInErrorKind::SignIn,
            "Snowflake sign-in did not return a refresh token",
        )
        .scrubbed(extra_secrets));
    };
    let user = parsed
        .username
        .or(parsed.user)
        .map(|s| s.trim().to_string())
        .unwrap_or_default();
    Ok(RefreshToken {
        refresh_token,
        user,
    })
}

fn parse_access_response(body: &str, sent_refresh_token: &str) -> Result<Access, SignInError> {
    let parsed: TokenResponseBody = serde_json::from_str(body).map_err(|_| {
        SignInError::new(
            SignInErrorKind::Failed,
            "Snowflake returned an unreadable OAuth token response",
        )
        .scrubbed(&[sent_refresh_token])
    })?;
    if parsed.error.as_deref().is_some_and(|s| !s.is_empty()) {
        return Err(SignInError::expired());
    }
    let Some(token) = parsed.access_token.filter(|s| !s.is_empty()) else {
        return Err(SignInError::new(
            SignInErrorKind::SignIn,
            "Snowflake OAuth response did not include an access token",
        )
        .scrubbed(&[sent_refresh_token]));
    };
    let expires_in = parsed
        .expires_in
        .map(Duration::from_secs)
        .unwrap_or(DEFAULT_EXPIRES_IN);
    let replaced = parsed
        .refresh_token
        .filter(|rt| !rt.is_empty() && rt != sent_refresh_token);
    Ok(Access {
        token,
        expires_in,
        replaced,
    })
}

#[cfg(feature = "http-fetch")]
fn post_token_request(
    url: &str,
    form: &[(&str, &str)],
    is_refresh: bool,
    secrets: &[&str],
) -> Result<String, SignInError> {
    let agent = ureq::AgentBuilder::new()
        .timeout_connect(HTTP_CONNECT_TIMEOUT)
        .timeout_read(HTTP_IO_TIMEOUT)
        .timeout_write(HTTP_IO_TIMEOUT)
        .redirects(0)
        .user_agent(&crate::user_agent::naming_caller(concat!(
            "arcform/",
            env!("CARGO_PKG_VERSION")
        )))
        .build();

    let mut encoded = url::form_urlencoded::Serializer::new(String::new());
    for (k, v) in form {
        encoded.append_pair(k, v);
    }
    let payload = encoded.finish();

    let response = agent
        .post(url)
        .set("Content-Type", "application/x-www-form-urlencoded")
        .set("Accept", "application/json")
        .send_string(&payload);

    match response {
        Ok(resp) => {
            let status = resp.status();
            if (300..400).contains(&status) {
                return Err(SignInError::new(
                    SignInErrorKind::Refused,
                    format!(
                        "Snowflake token endpoint answered with redirect HTTP {status}, which \
                         arc will not follow with credentials"
                    ),
                )
                .scrubbed(secrets));
            }
            if !(200..300).contains(&status) {
                return Err(SignInError::new(
                    SignInErrorKind::Failed,
                    format!("Snowflake token endpoint answered HTTP {status}"),
                )
                .scrubbed(secrets));
            }
            read_bounded_body(resp, MAX_TOKEN_RESPONSE_BYTES).map_err(|e| e.scrubbed(secrets))
        }
        Err(ureq::Error::Status(code, resp)) => {
            if (300..400).contains(&code) {
                return Err(SignInError::new(
                    SignInErrorKind::Refused,
                    format!(
                        "Snowflake token endpoint answered with redirect HTTP {code}, which \
                         arc will not follow with credentials"
                    ),
                )
                .scrubbed(secrets));
            }
            if is_refresh && matches!(code, 400 | 401) {
                return Err(SignInError::expired());
            }
            let safe_code = read_bounded_body(resp, 64 * 1024)
                .ok()
                .and_then(|text| serde_json::from_str::<TokenResponseBody>(&text).ok())
                .and_then(|body| body.error)
                .and_then(|err| safe_oauth_error_code(&err));
            let kind = if matches!(code, 400 | 401 | 403) {
                SignInErrorKind::SignIn
            } else {
                SignInErrorKind::Failed
            };
            let message = match safe_code {
                Some(c) => {
                    format!("Snowflake token endpoint refused the request (HTTP {code}, {c})")
                }
                None => format!("Snowflake token endpoint answered HTTP {code}"),
            };
            Err(SignInError::new(kind, message).scrubbed(secrets))
        }
        Err(ureq::Error::Transport(transport)) => {
            let detail = transport
                .message()
                .map(|m| scrub_secrets(m, secrets))
                .unwrap_or_else(|| transport.kind().to_string());
            Err(SignInError::new(
                SignInErrorKind::Unreachable,
                format!("could not reach Snowflake token endpoint: {detail}"),
            )
            .scrubbed(secrets))
        }
    }
}

#[cfg(not(feature = "http-fetch"))]
fn post_token_request(
    _url: &str,
    _form: &[(&str, &str)],
    _is_refresh: bool,
    _secrets: &[&str],
) -> Result<String, SignInError> {
    Err(SignInError::new(
        SignInErrorKind::Refused,
        "Snowflake OAuth sign-in is not built into this binary (http-fetch feature is off)",
    ))
}

#[cfg(feature = "http-fetch")]
fn read_bounded_body(resp: ureq::Response, max_bytes: usize) -> Result<String, SignInError> {
    use std::io::Read;
    let mut buf = Vec::new();
    resp.into_reader()
        .take((max_bytes as u64) + 1)
        .read_to_end(&mut buf)
        .map_err(|_| {
            SignInError::new(
                SignInErrorKind::Failed,
                "could not read Snowflake token response",
            )
        })?;
    if buf.len() > max_bytes {
        return Err(SignInError::new(
            SignInErrorKind::Failed,
            "Snowflake token response exceeded the 1 MiB limit",
        ));
    }
    String::from_utf8(buf).map_err(|_| {
        SignInError::new(
            SignInErrorKind::Failed,
            "Snowflake token response was not valid UTF-8",
        )
    })
}

/// Only allow short lowercase ASCII OAuth error codes (e.g. `invalid_grant`, `access_denied`)
/// in user-facing diagnostics, never arbitrary response text that could echo a token.
fn safe_oauth_error_code(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 64 {
        return None;
    }
    trimmed
        .bytes()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'-'))
        .then(|| trimmed.to_string())
}

fn scrub_secrets(text: &str, secrets: &[&str]) -> String {
    let mut out = text.to_string();
    let mut ordered: Vec<&str> = secrets.iter().copied().filter(|s| s.len() >= 4).collect();
    ordered.sort_by_key(|s| std::cmp::Reverse(s.len()));
    for secret in ordered {
        if out.contains(secret) {
            out = out.replace(secret, "[REDACTED]");
        }
        let encoded: String = url::form_urlencoded::byte_serialize(secret.as_bytes()).collect();
        if encoded != secret && out.contains(&encoded) {
            out = out.replace(&encoded, "[REDACTED]");
        }
    }
    out
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// Generate 32 cryptographically random bytes encoded as unpadded base64url (43 chars).
fn random_token_32() -> Result<String, SignInError> {
    let mut bytes = [0u8; 32];
    fill_random_bytes(&mut bytes)?;
    Ok(URL_SAFE_NO_PAD.encode(bytes))
}

#[cfg(feature = "http-fetch")]
fn fill_random_bytes(buf: &mut [u8]) -> Result<(), SignInError> {
    use ring::rand::{SecureRandom, SystemRandom};
    SystemRandom::new().fill(buf).map_err(|_| {
        SignInError::new(
            SignInErrorKind::Failed,
            "could not generate cryptographically random bytes for Snowflake sign-in",
        )
    })
}

#[cfg(all(not(feature = "http-fetch"), unix))]
fn fill_random_bytes(buf: &mut [u8]) -> Result<(), SignInError> {
    use std::io::Read;
    let mut f = std::fs::File::open("/dev/urandom").map_err(|e| {
        SignInError::new(
            SignInErrorKind::Failed,
            format!("could not read /dev/urandom for Snowflake sign-in: {e}"),
        )
    })?;
    f.read_exact(buf).map_err(|e| {
        SignInError::new(
            SignInErrorKind::Failed,
            format!("could not read random bytes for Snowflake sign-in: {e}"),
        )
    })
}

#[cfg(all(not(feature = "http-fetch"), not(unix)))]
fn fill_random_bytes(_buf: &mut [u8]) -> Result<(), SignInError> {
    Err(SignInError::new(
        SignInErrorKind::Refused,
        "Snowflake OAuth sign-in is not built into this binary (http-fetch feature is off)",
    ))
}

/// Read the request target of a `GET <target> HTTP/1.x` callback request, draining headers.
fn read_callback_target(stream: &mut TcpStream) -> std::io::Result<Option<String>> {
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut request_line = Vec::new();
    let mut total = 0usize;
    loop {
        let avail = reader.fill_buf()?;
        if avail.is_empty() {
            return Ok(None);
        }
        if let Some(pos) = avail.iter().position(|&b| b == b'\n') {
            let take = pos + 1;
            if total + take > MAX_CALLBACK_LINE_BYTES {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "callback request line too long",
                ));
            }
            request_line.extend_from_slice(&avail[..take]);
            reader.consume(take);
            break;
        }
        let len = avail.len();
        if total + len > MAX_CALLBACK_LINE_BYTES {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "callback request line too long",
            ));
        }
        request_line.extend_from_slice(avail);
        total += len;
        reader.consume(len);
    }

    // Drain remaining header lines up to the empty line, bounded to MAX_CALLBACK_LINE_BYTES.
    let mut header_bytes = 0usize;
    loop {
        let mut line = String::new();
        let n = reader.read_line(&mut line)?;
        if n == 0 || line == "\r\n" || line == "\n" {
            break;
        }
        header_bytes += n;
        if header_bytes > MAX_CALLBACK_LINE_BYTES {
            break;
        }
    }

    let line = String::from_utf8(request_line)
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidData, "non-UTF-8 request"))?;
    let mut parts = line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let target = parts.next().unwrap_or("");
    if !method.eq_ignore_ascii_case("GET") || target.is_empty() {
        return Ok(None);
    }
    Ok(Some(target.to_string()))
}

fn parse_callback_url(target: &str) -> Option<url::Url> {
    if !target.starts_with('/') {
        return None;
    }
    url::Url::parse(&format!("http://127.0.0.1{target}")).ok()
}

fn write_http_html(stream: &mut TcpStream, status: &str, message: &str) {
    let body = format!(
        "<!doctype html><html><head><meta charset=\"utf-8\"><title>Snowflake sign-in</title>\
         </head><body><p>{message}</p></body></html>"
    );
    let response = format!(
        "HTTP/1.1 {status}\r\n\
         Content-Type: text/html; charset=utf-8\r\n\
         Content-Length: {}\r\n\
         Connection: close\r\n\
         Cache-Control: no-store\r\n\r\n\
         {body}",
        body.len()
    );
    let _ = stream.write_all(response.as_bytes());
    let _ = stream.flush();
}

/// Cached OAuth access token for one `(account, refresh_token_env_var)` pair during a
/// run or browsing session.
struct CachedToken {
    current_refresh_token: String,
    access_token: String,
    expires_at: Instant,
    generation: u64,
}

/// Result of resolving a Snowflake connection's `refresh_token` slot into an access token.
pub(crate) struct ResolvedAccess {
    pub access_token: String,
    /// Present when this exchange received a rotated refresh token from Snowflake.
    pub replaced: Option<(String, String)>,
    /// Every sensitive value touched by this resolution, for central scrubbing.
    pub secrets_to_scrub: Vec<String>,
}

/// Within-run / within-session cache of Snowflake OAuth access tokens.
///
/// Keyed by `(account, env_var)` so multiple connections pointing at the same Snowflake
/// account with the same refresh-token variable share one cached access token and always
/// see the latest rotated refresh token. Reuses each access token until [`REFRESH_LEAD`]
/// (two minutes) before expiry and records every rotated `(env_var, new_value)` pair.
#[derive(Default)]
pub(crate) struct TokenCache {
    entries: BTreeMap<(String, String), CachedToken>,
    replaced_secrets: BTreeMap<String, String>,
    next_generation: u64,
    #[cfg(test)]
    base_url_override: Option<String>,
}

impl TokenCache {
    #[cfg(test)]
    pub(crate) fn with_base_url(base_url: impl Into<String>) -> Self {
        Self {
            entries: BTreeMap::new(),
            replaced_secrets: BTreeMap::new(),
            next_generation: 0,
            base_url_override: Some(base_url.into()),
        }
    }

    /// Return a valid access token for `(account, env_var)`, reusing the cached token when
    /// more than two minutes remain before expiry and exchanging the refresh token otherwise.
    pub(crate) fn resolve(
        &mut self,
        conn_name: &str,
        account: &str,
        env_var: &str,
        initial_refresh_token: &str,
    ) -> Result<ResolvedAccess, SignInError> {
        self.resolve_at(
            conn_name,
            account,
            env_var,
            initial_refresh_token,
            Instant::now(),
        )
    }

    pub(crate) fn resolve_at(
        &mut self,
        _conn_name: &str,
        account: &str,
        env_var: &str,
        initial_refresh_token: &str,
        now: Instant,
    ) -> Result<ResolvedAccess, SignInError> {
        let normalized_account = normalize_snowflake_account(account);
        let key = (normalized_account.clone(), env_var.to_string());
        if let Some(entry) = self.entries.get(&key)
            && now + REFRESH_LEAD < entry.expires_at
        {
            return Ok(ResolvedAccess {
                access_token: entry.access_token.clone(),
                replaced: None,
                secrets_to_scrub: vec![
                    initial_refresh_token.to_string(),
                    entry.current_refresh_token.clone(),
                    entry.access_token.clone(),
                ],
            });
        }

        // Prefer the latest rotated refresh token recorded for `env_var` so two
        // connections sharing a refresh-token variable never send a revoked token.
        let current_rt = self
            .replaced_secrets
            .get(env_var)
            .cloned()
            .or_else(|| {
                self.entries
                    .get(&key)
                    .map(|e| e.current_refresh_token.clone())
            })
            .unwrap_or_else(|| initial_refresh_token.to_string());

        let access = self.exchange(&normalized_account, &current_rt)?;
        let expires_at = now + access.expires_in;

        let mut secrets_to_scrub = vec![
            initial_refresh_token.to_string(),
            current_rt.clone(),
            access.token.clone(),
        ];

        let mut next_rt = current_rt;
        let mut replaced = None;
        if let Some(new_rt) = access.replaced {
            secrets_to_scrub.push(new_rt.clone());
            self.replaced_secrets
                .insert(env_var.to_string(), new_rt.clone());
            replaced = Some((env_var.to_string(), new_rt.clone()));
            next_rt = new_rt;
        }

        self.next_generation = self.next_generation.wrapping_add(1);
        let generation = self.next_generation;
        self.entries.insert(
            key,
            CachedToken {
                current_refresh_token: next_rt,
                access_token: access.token.clone(),
                expires_at,
                generation,
            },
        );

        Ok(ResolvedAccess {
            access_token: access.token,
            replaced,
            secrets_to_scrub,
        })
    }

    fn exchange(&self, account: &str, refresh_token: &str) -> Result<Access, SignInError> {
        #[cfg(test)]
        if let Some(ref base_url) = self.base_url_override {
            let _ = snowflake_origin(account)?;
            return access_token_at(base_url, refresh_token);
        }
        access_token(account, refresh_token)
    }

    /// All replaced refresh tokens accumulated so far (`env_var -> new_value`).
    pub(crate) fn replaced_secrets(&self) -> &BTreeMap<String, String> {
        &self.replaced_secrets
    }

    /// Whether the cached access token for `(account, env_var)` is absent or within
    /// [`REFRESH_LEAD`] (two minutes) of expiry.
    pub(crate) fn needs_refresh(&self, account: &str, env_var: &str) -> bool {
        let normalized_account = normalize_snowflake_account(account);
        let key = (normalized_account.clone(), env_var.to_string());
        match self.entries.get(&key) {
            Some(entry) => Instant::now() + REFRESH_LEAD >= entry.expires_at,
            None => true,
        }
    }

    /// The generation of the currently cached access token for `(account, env_var)`, if any.
    pub(crate) fn current_generation(&self, account: &str, env_var: &str) -> Option<u64> {
        let normalized_account = normalize_snowflake_account(account);
        let key = (normalized_account.clone(), env_var.to_string());
        self.entries.get(&key).map(|e| e.generation)
    }

    /// Drop any cached access token for `(account, env_var)` while keeping its latest
    /// rotated refresh token, so the next `resolve` performs a fresh exchange.
    pub(crate) fn invalidate(&mut self, account: &str, env_var: &str) {
        let normalized_account = normalize_snowflake_account(account);
        let key = (normalized_account.clone(), env_var.to_string());
        self.entries.remove(&key);
    }

    /// Record a rotated refresh token learned from a child `run_protocol` run so future
    /// refreshes use the newest token and `--secret-updates` receives it.
    pub(crate) fn record_external_replacement(&mut self, env_var: String, new_rt: String) {
        self.replaced_secrets
            .insert(env_var.clone(), new_rt.clone());
        for ((_, cached_var), entry) in &mut self.entries {
            if cached_var == &env_var {
                entry.current_refresh_token = new_rt.clone();
            }
        }
    }
}

/// Check that `--secret-updates` `path` can be written atomically BEFORE exchanging any
/// refresh token, so a mistyped path, missing folder, directory, symlink or unwritable
/// parent refuses the run without rotating and losing a refresh token.
pub(crate) fn validate_secret_updates_path(path: &Path) -> std::io::Result<()> {
    if let Ok(meta) = std::fs::symlink_metadata(path) {
        if meta.file_type().is_symlink() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!(
                    "refusing to write --secret-updates through symbolic link {}",
                    path.display()
                ),
            ));
        }
        if meta.is_dir() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!(
                    "--secret-updates target {} is a directory, not a file",
                    path.display()
                ),
            ));
        }
    }

    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let suffix = random_token_32().unwrap_or_else(|_| format!("{}", std::process::id()));
    let probe_name = format!(
        ".arc-secret-updates-probe-{}-{}.tmp",
        std::process::id(),
        &suffix[..suffix.len().min(12)]
    );
    let probe_path = parent.join(probe_name);

    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);

    let file = options.open(&probe_path)?;
    drop(file);
    let _ = std::fs::remove_file(&probe_path);
    Ok(())
}

/// Read a JSON object of rotated secrets from a private temp file written by a child run.
/// Returns an empty map if the file was never created (no token rotated).
pub(crate) fn read_secret_updates(path: &Path) -> std::io::Result<BTreeMap<String, String>> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!(
                    "refusing to read secret updates through symbolic link {}",
                    path.display()
                ),
            ));
        }
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
        Err(e) => return Err(e),
    }
    let bytes = std::fs::read(path)?;
    serde_json::from_slice(&bytes)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))
}

/// Atomically write replaced secrets as JSON to `path` at mode `0600` on Unix.
///
/// Refuses to write through an existing symbolic link.
pub(crate) fn write_secret_updates(
    path: &Path,
    updates: &BTreeMap<String, String>,
) -> std::io::Result<()> {
    if let Ok(meta) = std::fs::symlink_metadata(path) {
        if meta.file_type().is_symlink() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!(
                    "refusing to write --secret-updates through symbolic link {}",
                    path.display()
                ),
            ));
        }
        if meta.is_dir() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!(
                    "--secret-updates target {} is a directory, not a file",
                    path.display()
                ),
            ));
        }
    }

    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let payload = serde_json::to_vec(updates)
        .map_err(|e| std::io::Error::other(format!("failed to encode secret updates: {e}")))?;

    let suffix = random_token_32().unwrap_or_else(|_| format!("{}", std::process::id()));
    let tmp_name = format!(
        ".arc-secret-updates-{}-{}.tmp",
        std::process::id(),
        &suffix[..suffix.len().min(12)]
    );
    let tmp_path = parent.join(tmp_name);

    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);

    let write_res = (|| -> std::io::Result<()> {
        let mut file = options.open(&tmp_path)?;
        file.write_all(&payload)?;
        file.write_all(b"\n")?;
        file.sync_all()?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&tmp_path, std::fs::Permissions::from_mode(0o600))?;
        }
        std::fs::rename(&tmp_path, path)?;
        Ok(())
    })();

    if write_res.is_err() {
        let _ = std::fs::remove_file(&tmp_path);
    }
    write_res
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::io::Read;
    use std::sync::{Arc, Mutex};

    struct RecordedRequest {
        path: String,
        body: String,
    }

    type MockResponse = (u16, Vec<(String, String)>, String);

    /// Spawn a tiny single-or-multi-request local HTTP server returning canned responses in order.
    fn spawn_token_server(
        responses: Vec<MockResponse>,
    ) -> (
        String,
        Arc<Mutex<Vec<RecordedRequest>>>,
        std::thread::JoinHandle<()>,
    ) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let recorded = Arc::new(Mutex::new(Vec::new()));
        let rec_clone = Arc::clone(&recorded);
        let handle = std::thread::spawn(move || {
            for (status, headers, body) in responses {
                let Ok((mut stream, _)) = listener.accept() else {
                    break;
                };
                let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                let req = read_http_request(&mut stream);
                rec_clone.lock().unwrap().push(req);
                let reason = match status {
                    200 => "OK",
                    302 => "Found",
                    400 => "Bad Request",
                    401 => "Unauthorized",
                    500 => "Internal Server Error",
                    _ => "Status",
                };
                let mut raw = format!(
                    "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\n\
                     Content-Length: {}\r\nConnection: close\r\n",
                    body.len()
                );
                for (k, v) in headers {
                    raw.push_str(&format!("{k}: {v}\r\n"));
                }
                raw.push_str("\r\n");
                raw.push_str(&body);
                let _ = stream.write_all(raw.as_bytes());
                let _ = stream.flush();
            }
        });
        (format!("http://{addr}"), recorded, handle)
    }

    fn read_http_request(stream: &mut TcpStream) -> RecordedRequest {
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut first_line = String::new();
        let _ = reader.read_line(&mut first_line);
        let path = first_line
            .split_whitespace()
            .nth(1)
            .unwrap_or("")
            .to_string();
        let mut content_length = 0usize;
        loop {
            let mut line = String::new();
            let n = reader.read_line(&mut line).unwrap_or(0);
            if n == 0 || line == "\r\n" || line == "\n" {
                break;
            }
            if let Some((k, v)) = line.split_once(':')
                && k.trim().eq_ignore_ascii_case("content-length")
            {
                content_length = v.trim().parse().unwrap_or(0);
            }
        }
        let mut body_bytes = vec![0u8; content_length];
        if content_length > 0 {
            let _ = reader.read_exact(&mut body_bytes);
        }
        RecordedRequest {
            path,
            body: String::from_utf8_lossy(&body_bytes).into_owned(),
        }
    }

    fn parse_form(body: &str) -> HashMap<String, String> {
        url::form_urlencoded::parse(body.as_bytes())
            .into_owned()
            .collect()
    }

    fn send_get(url_str: &str) -> String {
        let parsed = url::Url::parse(url_str).unwrap();
        let host = parsed.host_str().unwrap();
        let port = parsed.port().unwrap();
        let mut target = parsed.path().to_string();
        if let Some(q) = parsed.query() {
            target.push('?');
            target.push_str(q);
        }
        let mut stream = TcpStream::connect((host, port)).unwrap();
        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
        write!(
            stream,
            "GET {target} HTTP/1.1\r\nHost: {host}:{port}\r\nConnection: close\r\n\r\n"
        )
        .unwrap();
        let mut resp = String::new();
        let _ = stream.read_to_string(&mut resp);
        resp
    }

    #[test]
    fn the_address_carries_pkce_and_state() {
        let (sign_in, _pending) = begin("acme-prod", Some("ANALYST")).unwrap();
        let parsed = url::Url::parse(&sign_in.url).unwrap();
        assert_eq!(parsed.scheme(), "https");
        assert_eq!(parsed.host_str(), Some("acme-prod.snowflakecomputing.com"));
        assert_eq!(parsed.path(), "/oauth/authorize");

        let params: HashMap<String, String> = parsed.query_pairs().into_owned().collect();
        assert_eq!(
            params.get("client_id").map(String::as_str),
            Some("LOCAL_APPLICATION")
        );
        assert_eq!(
            params.get("response_type").map(String::as_str),
            Some("code")
        );
        assert_eq!(
            params.get("code_challenge_method").map(String::as_str),
            Some("S256")
        );
        let challenge = params.get("code_challenge").unwrap();
        assert_eq!(challenge.len(), 43);
        let state = params.get("state").unwrap();
        assert_eq!(state.len(), 43);
        assert_ne!(challenge, state);
        assert_eq!(
            params.get("scope").map(String::as_str),
            Some("refresh_token session:role:ANALYST")
        );
        let redirect = url::Url::parse(params.get("redirect_uri").unwrap()).unwrap();
        assert_eq!(redirect.scheme(), "http");
        assert_eq!(redirect.host_str(), Some("127.0.0.1"));
        assert_eq!(redirect.path(), "/");
        assert!(redirect.port().unwrap() > 0);
        assert!(
            !params["redirect_uri"].ends_with("/callback"),
            "SNOWFLAKE$LOCAL_APPLICATION expects http://127.0.0.1:<port>, got {}",
            params["redirect_uri"]
        );

        // Without a role, scope omits `session:role:`.
        let (no_role, _pending2) = begin("acme-prod", None).unwrap();
        let no_role_params: HashMap<String, String> = url::Url::parse(&no_role.url)
            .unwrap()
            .query_pairs()
            .into_owned()
            .collect();
        assert_eq!(
            no_role_params.get("scope").map(String::as_str),
            Some("refresh_token")
        );

        // Round-trip: code_verifier sent to /oauth/token-request hashes to code_challenge.
        let (base, recorded, srv) = spawn_token_server(vec![(
            200,
            vec![],
            r#"{"access_token":"at_1","refresh_token":"rt_fresh_1","username":"ARCFORM_TEST","expires_in":600}"#
                .to_string(),
        )]);
        let (si, pending) = begin_at(&base, Some("ARCFORM_TEST")).unwrap();
        let si_params: HashMap<String, String> = url::Url::parse(&si.url)
            .unwrap()
            .query_pairs()
            .into_owned()
            .collect();
        let redirect_uri = si_params["redirect_uri"].clone();
        let expected_challenge = si_params["code_challenge"].clone();
        let sent_state = si_params["state"].clone();

        let callback_thread = std::thread::spawn(move || {
            // Simulate a browser requesting /favicon.ico before the OAuth redirect to `/`.
            let favicon = format!("{redirect_uri}/favicon.ico");
            let fav_resp = send_get(&favicon);
            assert!(fav_resp.starts_with("HTTP/1.1 404"), "{fav_resp}");

            let cb = format!("{redirect_uri}/?code=auth_code_99&state={sent_state}");
            let cb_resp = send_get(&cb);
            assert!(cb_resp.starts_with("HTTP/1.1 200"), "{cb_resp}");
        });

        let rt = pending.finish(Duration::from_secs(5)).unwrap();
        callback_thread.join().unwrap();
        srv.join().unwrap();

        assert_eq!(rt.refresh_token, "rt_fresh_1");
        assert_eq!(rt.user, "ARCFORM_TEST");

        let reqs = recorded.lock().unwrap();
        assert_eq!(reqs.len(), 1);
        assert_eq!(reqs[0].path, "/oauth/token-request");
        let form = parse_form(&reqs[0].body);
        assert_eq!(
            form.get("grant_type").map(String::as_str),
            Some("authorization_code")
        );
        assert_eq!(
            form.get("client_id").map(String::as_str),
            Some("LOCAL_APPLICATION")
        );
        assert_eq!(form.get("code").map(String::as_str), Some("auth_code_99"));
        let verifier = form.get("code_verifier").unwrap();
        let computed = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
        assert_eq!(computed, expected_challenge);
    }

    #[test]
    fn a_wrong_state_is_refused() {
        let (si, pending) = begin_at("http://127.0.0.1:1", None).unwrap();
        let si_params: HashMap<String, String> = url::Url::parse(&si.url)
            .unwrap()
            .query_pairs()
            .into_owned()
            .collect();
        let redirect_uri = si_params["redirect_uri"].clone();
        let real_state = si_params["state"].clone();

        let cb_thread = std::thread::spawn(move || {
            let resp = send_get(&format!(
                "{redirect_uri}/?code=secret_code_12345&state=wrong_state_99999"
            ));
            assert!(resp.starts_with("HTTP/1.1 400"), "{resp}");
        });

        let err = pending.finish(Duration::from_secs(5)).unwrap_err();
        cb_thread.join().unwrap();

        assert_eq!(err.kind, SignInErrorKind::Refused);
        assert!(err.message.contains("state"), "{}", err.message);
        assert!(!err.message.contains(&real_state), "{}", err.message);
        assert!(
            !err.message.contains("wrong_state_99999"),
            "{}",
            err.message
        );
        assert!(
            !err.message.contains("secret_code_12345"),
            "{}",
            err.message
        );
    }

    #[test]
    fn a_refresh_token_becomes_an_access_token() {
        let (base, recorded, srv) = spawn_token_server(vec![(
            200,
            vec![],
            r#"{"access_token":"at_live_1","expires_in":600}"#.to_string(),
        )]);

        let access = access_token_at(&base, "rt_seed_12345").unwrap();
        srv.join().unwrap();

        assert_eq!(access.token, "at_live_1");
        assert_eq!(access.expires_in, Duration::from_secs(600));
        assert_eq!(access.replaced, None);

        let reqs = recorded.lock().unwrap();
        assert_eq!(reqs.len(), 1);
        assert_eq!(reqs[0].path, "/oauth/token-request");
        let form = parse_form(&reqs[0].body);
        assert_eq!(
            form.get("grant_type").map(String::as_str),
            Some("refresh_token")
        );
        assert_eq!(
            form.get("refresh_token").map(String::as_str),
            Some("rt_seed_12345")
        );
        assert_eq!(
            form.get("client_id").map(String::as_str),
            Some("LOCAL_APPLICATION")
        );
    }

    #[test]
    fn access_token_is_reused_until_two_minutes_before_expiry() {
        let (base, recorded, srv) = spawn_token_server(vec![
            (
                200,
                vec![],
                r#"{"access_token":"at_first","expires_in":600,"refresh_token":"rt_second"}"#
                    .to_string(),
            ),
            (
                200,
                vec![],
                r#"{"access_token":"at_second","expires_in":600}"#.to_string(),
            ),
        ]);

        let mut cache = TokenCache::with_base_url(base);
        let t0 = Instant::now();
        let first = cache
            .resolve_at("warehouse", "acme-prod", "SF_RT", "rt_initial", t0)
            .unwrap();
        assert_eq!(first.access_token, "at_first");
        assert_eq!(
            first.replaced,
            Some(("SF_RT".to_string(), "rt_second".to_string()))
        );

        // 7 minutes in (3 minutes remaining > 2 minute lead): reuses cached token.
        let reused = cache
            .resolve_at(
                "warehouse",
                "acme-prod",
                "SF_RT",
                "rt_initial",
                t0 + Duration::from_secs(420),
            )
            .unwrap();
        assert_eq!(reused.access_token, "at_first");
        assert_eq!(reused.replaced, None);
        assert_eq!(recorded.lock().unwrap().len(), 1);

        // 8 minutes in (2 minutes remaining <= 2 minute lead): refreshes using `rt_second`.
        let refreshed = cache
            .resolve_at(
                "warehouse",
                "acme-prod",
                "SF_RT",
                "rt_initial",
                t0 + Duration::from_secs(480),
            )
            .unwrap();
        srv.join().unwrap();

        assert_eq!(refreshed.access_token, "at_second");
        let reqs = recorded.lock().unwrap();
        assert_eq!(reqs.len(), 2);
        let second_form = parse_form(&reqs[1].body);
        assert_eq!(
            second_form.get("refresh_token").map(String::as_str),
            Some("rt_second")
        );
    }

    #[test]
    fn an_expired_sign_in_says_to_sign_in_again() {
        let (base, _recorded, srv) = spawn_token_server(vec![(
            400,
            vec![],
            r#"{"error":"invalid_grant","message":"Refresh token expired"}"#.to_string(),
        )]);

        let err = access_token_at(&base, "rt_expired_12345").unwrap_err();
        srv.join().unwrap();

        assert_eq!(err.kind, SignInErrorKind::Expired);
        let db_err = err.for_connection("warehouse");
        assert_eq!(db_err.code, DatabaseErrorCode::SignIn);
        assert_eq!(db_err.message, "Sign in to 'warehouse' again");

        let run_err = err.into_run_error("warehouse");
        assert!(
            run_err.to_string().contains("Sign in to 'warehouse' again"),
            "{run_err}"
        );
    }

    #[test]
    fn no_token_appears_in_any_error() {
        let rt_secret = "rt_super_secret_token_987654";
        let at_secret = "at_super_secret_token_123456";
        let code_secret = "code_super_secret_value_555";

        // 1. HTTP 400 echoing the refresh token back in the body.
        let (base, _, srv) = spawn_token_server(vec![(
            400,
            vec![],
            format!(r#"{{"error":"invalid_grant","message":"bad {rt_secret}"}}"#),
        )]);
        let err = access_token_at(&base, rt_secret).unwrap_err();
        srv.join().unwrap();
        assert!(!err.message.contains(rt_secret), "{}", err.message);

        // 2. HTTP 500 echoing the refresh token in an arbitrary error field.
        let (base, _, srv) = spawn_token_server(vec![(
            500,
            vec![],
            format!(r#"{{"error":"{rt_secret}","detail":"{at_secret}"}}"#),
        )]);
        let err = access_token_at(&base, rt_secret).unwrap_err();
        srv.join().unwrap();
        assert!(!err.message.contains(rt_secret), "{}", err.message);
        assert!(!err.message.contains(at_secret), "{}", err.message);

        // 3. HTTP 302 redirect carrying credentials is refused (never followed).
        let (base, _, srv) = spawn_token_server(vec![(
            302,
            vec![(
                "Location".to_string(),
                format!("https://evil.example/?tok={rt_secret}"),
            )],
            format!("redirecting {rt_secret}"),
        )]);
        let err = access_token_at(&base, rt_secret).unwrap_err();
        srv.join().unwrap();
        assert_eq!(err.kind, SignInErrorKind::Refused);
        assert!(!err.message.contains(rt_secret), "{}", err.message);

        // 4. Malformed 200 body containing the secret.
        let (base, _, srv) =
            spawn_token_server(vec![(200, vec![], format!("not json {rt_secret}"))]);
        let err = access_token_at(&base, rt_secret).unwrap_err();
        srv.join().unwrap();
        assert!(!err.message.contains(rt_secret), "{}", err.message);

        // 5. Authorization code exchange failure never leaks code or code_verifier.
        let (base, recorded, srv) = spawn_token_server(vec![(
            400,
            vec![],
            format!(r#"{{"error":"bad {code_secret}"}}"#),
        )]);
        let (si, pending) = begin_at(&base, None).unwrap();
        let params: HashMap<String, String> = url::Url::parse(&si.url)
            .unwrap()
            .query_pairs()
            .into_owned()
            .collect();
        let redirect_uri = params["redirect_uri"].clone();
        let state = params["state"].clone();
        let cb = std::thread::spawn(move || {
            let _ = send_get(&format!("{redirect_uri}/?code={code_secret}&state={state}"));
        });
        let err = pending.finish(Duration::from_secs(5)).unwrap_err();
        cb.join().unwrap();
        srv.join().unwrap();
        let sent_verifier = parse_form(&recorded.lock().unwrap()[0].body)
            .remove("code_verifier")
            .unwrap();
        assert!(!err.message.contains(code_secret), "{}", err.message);
        assert!(!err.message.contains(&sent_verifier), "{}", err.message);
    }

    #[test]
    fn write_secret_updates_sets_0600_and_refuses_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("updates.json");
        let mut map = BTreeMap::new();
        map.insert("SF_REFRESH".to_string(), "rt_new_value".to_string());
        write_secret_updates(&target, &map).unwrap();

        let text = std::fs::read_to_string(&target).unwrap();
        let parsed: BTreeMap<String, String> = serde_json::from_str(&text).unwrap();
        assert_eq!(parsed, map);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&target).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "mode was {mode:o}");

            let link = dir.path().join("link.json");
            std::os::unix::fs::symlink(&target, &link).unwrap();
            assert!(write_secret_updates(&link, &map).is_err());
        }
    }

    #[test]
    fn invalid_account_and_role_injection_are_refused() {
        for bad in [
            "",
            ".snowflakecomputing.com",
            "https://acme",
            "acme/foo",
            "acme@evil",
            "acme..prod",
            "-acme",
        ] {
            assert!(
                snowflake_origin(bad).is_err(),
                "expected refusal for {bad:?}"
            );
        }
        assert!(begin("acme-prod", Some("ANALYST session:role:ACCOUNTADMIN")).is_err());
        assert!(begin("acme-prod", Some("ANALYST\nfoo")).is_err());

        // Fully qualified `.snowflakecomputing.com` hosts normalise to the same origin and
        // cache key as bare account identifiers.
        assert_eq!(
            snowflake_origin("Org-Acct.SnowflakeComputing.com").unwrap(),
            "https://org-acct.snowflakecomputing.com"
        );
        assert_eq!(
            normalize_snowflake_account("Org-Acct.SnowflakeComputing.com"),
            "org-acct"
        );
    }

    #[test]
    fn two_connections_sharing_one_refresh_token_var_share_cache_and_rotation() {
        let (base, recorded, srv) = spawn_token_server(vec![
            (
                200,
                vec![],
                r#"{"access_token":"at_shared_1","expires_in":600,"refresh_token":"rt_shared_2"}"#
                    .to_string(),
            ),
            (
                200,
                vec![],
                r#"{"access_token":"at_shared_2","expires_in":600,"refresh_token":"rt_shared_3"}"#
                    .to_string(),
            ),
        ]);

        let mut cache = TokenCache::with_base_url(base);
        let t0 = Instant::now();

        // Connection A exchanges `rt_shared_1` -> gets `at_shared_1` and rotates to `rt_shared_2`.
        let a1 = cache
            .resolve_at("sales_db", "acme-prod", "SF_RT", "rt_shared_1", t0)
            .unwrap();
        assert_eq!(a1.access_token, "at_shared_1");
        assert_eq!(
            a1.replaced,
            Some(("SF_RT".to_string(), "rt_shared_2".to_string()))
        );

        // Connection B on the same account and env var reuses `at_shared_1` with no extra HTTP call.
        let b1 = cache
            .resolve_at(
                "finance_db",
                "ACME-PROD",
                "SF_RT",
                "rt_shared_1",
                t0 + Duration::from_secs(60),
            )
            .unwrap();
        assert_eq!(b1.access_token, "at_shared_1");
        assert_eq!(b1.replaced, None);
        assert_eq!(recorded.lock().unwrap().len(), 1);

        // After entering the 2-minute refresh window, Connection A refreshes using `rt_shared_2`
        // (never the revoked `rt_shared_1`).
        let a2 = cache
            .resolve_at(
                "sales_db",
                "acme-prod",
                "SF_RT",
                "rt_shared_1",
                t0 + Duration::from_secs(480),
            )
            .unwrap();
        srv.join().unwrap();

        assert_eq!(a2.access_token, "at_shared_2");
        assert_eq!(
            a2.replaced,
            Some(("SF_RT".to_string(), "rt_shared_3".to_string()))
        );
        let reqs = recorded.lock().unwrap();
        assert_eq!(reqs.len(), 2);
        let second_form = parse_form(&reqs[1].body);
        assert_eq!(
            second_form.get("refresh_token").map(String::as_str),
            Some("rt_shared_2")
        );
    }

    #[test]
    fn validate_secret_updates_path_checks_parent_dir_and_symlink_before_exchange() {
        let dir = tempfile::tempdir().unwrap();
        let valid = dir.path().join("updates.json");
        validate_secret_updates_path(&valid).unwrap();
        assert!(
            !valid.exists(),
            "probe must not leave target file behind before rotation"
        );

        let missing = dir.path().join("missing/dir/updates.json");
        assert!(validate_secret_updates_path(&missing).is_err());

        assert!(validate_secret_updates_path(dir.path()).is_err());

        #[cfg(unix)]
        {
            let real = dir.path().join("real.json");
            std::fs::write(&real, "{}\n").unwrap();
            let link = dir.path().join("link.json");
            std::os::unix::fs::symlink(&real, &link).unwrap();
            assert!(validate_secret_updates_path(&link).is_err());
        }
    }
}
