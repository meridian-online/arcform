//! Shared Apache OpenDAL storage module and `arc storage ls` listing bridge.
//!
//! Owns [`OpendalCredential`], credential validation (including GCS HMAC
//! S3-interop dispatch alongside native OAuth2/service-account GCS), OpenDAL
//! operator construction shared with `opendal_fetch@1`, one-level directory
//! listing with deterministic pagination, and scrubbed structured errors.
//!
//! Private to the crate and free of `clap` types so library builds stay lean.

use std::collections::BTreeMap;
#[cfg(any(feature = "opendal", test))]
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
#[cfg(feature = "opendal")]
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};
#[cfg(any(feature = "opendal", test))]
use crate::secrets::SecretResolver;
use crate::secrets::{SecretInput, SecretRequirement, SecretScrubber};

/// Default page size for `arc storage ls`.
pub(crate) const DEFAULT_LIST_LIMIT: usize = 200;

/// Hard ceiling for `arc storage ls --limit`.
#[cfg(feature = "opendal")]
pub(crate) const MAX_LIST_LIMIT: usize = 1000;

/// Maximum immediate entries scanned per `arc storage ls` call so very large
/// buckets never exhaust memory or hang the desktop browser.
#[cfg(feature = "opendal")]
const MAX_SCAN_ENTRIES: usize = 10_000;

/// GCS XML API S3-interop endpoint used when a `gcs` credential supplies HMAC
/// `key_id` + `secret` keys (matching DuckDB's `httpfs` `TYPE gcs` secret).
#[cfg(feature = "opendal")]
pub(crate) const GCS_S3_INTEROP_ENDPOINT: &str = "https://storage.googleapis.com";

/// Per-request HTTP timeout for interactive `arc storage ls` calls.
#[cfg(feature = "opendal")]
const STORAGE_LS_TIMEOUT: Duration = Duration::from_secs(30);

/// Ambient cloud secret environment variables included in the `arc storage ls`
/// scrubber when present so anonymous/ambient errors cannot leak credentials.
#[cfg(any(feature = "opendal", test))]
const AMBIENT_CLOUD_SECRET_VARS: &[&str] = &[
    "AWS_ACCESS_KEY_ID",
    "AWS_SECRET_ACCESS_KEY",
    "AWS_SESSION_TOKEN",
    "AZURE_STORAGE_KEY",
    "AZURE_STORAGE_SAS_TOKEN",
    "AZURE_STORAGE_CONNECTION_STRING",
    "GOOGLE_CLOUD_TOKEN",
];

// Without `opendal`, manifests carrying `opendal_fetch@1` are still validated
// identically in every build.
#[derive(Deserialize, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(test, derive(Debug))]
#[serde(rename_all = "lowercase")]
pub(crate) enum OpendalCredentialKind {
    S3,
    R2,
    Gcs,
    Azure,
    Http,
    Ftp,
    Sftp,
    Webhdfs,
}

impl OpendalCredentialKind {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            OpendalCredentialKind::S3 => "s3",
            OpendalCredentialKind::R2 => "r2",
            OpendalCredentialKind::Gcs => "gcs",
            OpendalCredentialKind::Azure => "azure",
            OpendalCredentialKind::Http => "http",
            OpendalCredentialKind::Ftp => "ftp",
            OpendalCredentialKind::Sftp => "sftp",
            OpendalCredentialKind::Webhdfs => "webhdfs",
        }
    }
}

#[derive(Deserialize)]
#[cfg_attr(test, derive(Debug))]
#[cfg_attr(not(feature = "opendal"), allow(dead_code))]
#[serde(deny_unknown_fields)]
pub(crate) struct OpendalCredential {
    #[serde(rename = "type")]
    pub(crate) kind: OpendalCredentialKind,
    /// Optional non-secret region (`s3`, `r2`).
    #[serde(default)]
    pub(crate) region: Option<String>,
    /// Optional non-secret endpoint URL.
    #[serde(default)]
    pub(crate) endpoint: Option<String>,
    /// Optional non-secret Cloudflare R2 account identifier (`r2`).
    #[serde(default)]
    pub(crate) account_id: Option<String>,
    /// Optional non-secret Azure Storage account name (`azure`).
    #[serde(default)]
    pub(crate) account_name: Option<String>,
    /// Optional non-secret fingerprint of the server's key, `SHA256:…` (`sftp`).
    #[serde(default)]
    pub(crate) host_key: Option<String>,
    /// Logical credential slot -> environment-variable name (`[A-Za-z_][A-Za-z0-9_]*`).
    #[serde(default)]
    pub(crate) env: BTreeMap<String, String>,
}

impl OpendalCredential {
    pub(crate) fn check_non_secret(context: &str, field: &str, value: &str) -> Result<()> {
        if value.trim().is_empty() {
            return Err(Error::ManifestValidation(format!(
                "{context}: `credential.{field}` cannot be empty"
            )));
        }
        if value.bytes().any(|b| b == 0 || b == b'\r' || b == b'\n') {
            return Err(Error::ManifestValidation(format!(
                "{context}: `credential.{field}` cannot contain control characters"
            )));
        }
        if crate::connection::holds_inline_secret(value) {
            return Err(Error::ManifestValidation(format!(
                "{context}: `credential.{field}` appears to carry inline credentials; \
                 declare environment variables under `credential.env:` instead"
            )));
        }
        Ok(())
    }

    pub(crate) fn validate(&self, context: &str) -> Result<()> {
        if let Some(ref region) = self.region {
            if !matches!(
                self.kind,
                OpendalCredentialKind::S3 | OpendalCredentialKind::R2
            ) {
                return Err(Error::ManifestValidation(format!(
                    "{context}: `credential.region` is not supported for type `{}`",
                    self.kind.as_str()
                )));
            }
            Self::check_non_secret(context, "region", region)?;
        }
        if let Some(ref endpoint) = self.endpoint {
            if matches!(
                self.kind,
                OpendalCredentialKind::Ftp
                    | OpendalCredentialKind::Sftp
                    | OpendalCredentialKind::Webhdfs
            ) {
                return Err(Error::ManifestValidation(format!(
                    "{context}: `credential.endpoint` is not supported for type `{}`; the URL \
                     names the server",
                    self.kind.as_str()
                )));
            }
            Self::check_non_secret(context, "endpoint", endpoint)?;
        }
        if let Some(ref host_key) = self.host_key {
            if self.kind != OpendalCredentialKind::Sftp {
                return Err(Error::ManifestValidation(format!(
                    "{context}: `credential.host_key` is only supported for type `sftp`, not `{}`",
                    self.kind.as_str()
                )));
            }
            let digest = host_key.strip_prefix("SHA256:").unwrap_or_default();
            if digest.len() != 43
                || !digest
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/'))
            {
                return Err(Error::ManifestValidation(format!(
                    "{context}: `credential.host_key` must be a fingerprint as `ssh-keygen -l` \
                     prints it: `SHA256:` and 43 characters"
                )));
            }
        }
        if let Some(ref account_id) = self.account_id {
            if self.kind != OpendalCredentialKind::R2 {
                return Err(Error::ManifestValidation(format!(
                    "{context}: `credential.account_id` is only supported for type `r2`, not `{}`",
                    self.kind.as_str()
                )));
            }
            Self::check_non_secret(context, "account_id", account_id)?;
        }
        if let Some(ref account_name) = self.account_name {
            if self.kind != OpendalCredentialKind::Azure {
                return Err(Error::ManifestValidation(format!(
                    "{context}: `credential.account_name` is only supported for type `azure`, not `{}`",
                    self.kind.as_str()
                )));
            }
            Self::check_non_secret(context, "account_name", account_name)?;
        }

        let allowed: &[&str] = match self.kind {
            OpendalCredentialKind::S3 => {
                &["key_id", "secret", "session_token", "region", "endpoint"]
            }
            OpendalCredentialKind::R2 => &["key_id", "secret", "account_id", "endpoint", "region"],
            OpendalCredentialKind::Gcs => &[
                "key_id",
                "secret",
                "credential",
                "credential_path",
                "token",
                "endpoint",
            ],
            OpendalCredentialKind::Azure => &[
                "connection_string",
                "account_name",
                "account_key",
                "sas_token",
                "endpoint",
            ],
            OpendalCredentialKind::Http => &["token", "username", "password"],
            OpendalCredentialKind::Ftp => &["username", "password"],
            OpendalCredentialKind::Sftp => &[
                "username",
                "password",
                "private_key",
                "private_key_path",
                "passphrase",
            ],
            OpendalCredentialKind::Webhdfs => &["username", "token"],
        };
        for (slot, env_var) in &self.env {
            if !allowed.contains(&slot.as_str()) {
                return Err(Error::ManifestValidation(format!(
                    "{context}: unknown `credential.env.{slot}` slot for type `{}` (allowed: {})",
                    self.kind.as_str(),
                    allowed.join(", ")
                )));
            }
            if !crate::secrets::is_env_var_name(env_var) {
                return Err(Error::ManifestValidation(format!(
                    "{context}: `credential.env.{slot}` must reference an environment-variable \
                     name matching [A-Za-z_][A-Za-z0-9_]*"
                )));
            }
        }

        match self.kind {
            OpendalCredentialKind::S3 => {
                if !self.env.contains_key("key_id") || !self.env.contains_key("secret") {
                    return Err(Error::ManifestValidation(format!(
                        "{context}: `credential` of type `s3` requires `env.key_id` and `env.secret`"
                    )));
                }
            }
            OpendalCredentialKind::R2 => {
                if !self.env.contains_key("key_id") || !self.env.contains_key("secret") {
                    return Err(Error::ManifestValidation(format!(
                        "{context}: `credential` of type `r2` requires `env.key_id` and `env.secret`"
                    )));
                }
                if self.account_id.is_none()
                    && !self.env.contains_key("account_id")
                    && self.endpoint.is_none()
                    && !self.env.contains_key("endpoint")
                {
                    return Err(Error::ManifestValidation(format!(
                        "{context}: `credential` of type `r2` requires `account_id` or `endpoint` \
                         (literal or under `env:`)"
                    )));
                }
            }
            OpendalCredentialKind::Gcs => {
                let has_key_id = self.env.contains_key("key_id");
                let has_secret = self.env.contains_key("secret");
                let has_hmac = has_key_id || has_secret;
                let has_oauth = self.env.contains_key("credential")
                    || self.env.contains_key("credential_path")
                    || self.env.contains_key("token");
                if has_hmac && has_oauth {
                    return Err(Error::ManifestValidation(format!(
                        "{context}: `credential` of type `gcs` cannot combine HMAC \
                         (`env.key_id`/`env.secret`) with OAuth2/service-account \
                         (`env.credential`/`env.credential_path`/`env.token`)"
                    )));
                }
                if has_key_id ^ has_secret {
                    return Err(Error::ManifestValidation(format!(
                        "{context}: `credential` of type `gcs` HMAC mode requires both \
                         `env.key_id` and `env.secret`"
                    )));
                }
                if !has_hmac && !has_oauth {
                    return Err(Error::ManifestValidation(format!(
                        "{context}: `credential` of type `gcs` requires `env.key_id` and \
                         `env.secret`, or `env.credential`, `env.credential_path`, or `env.token`"
                    )));
                }
            }
            OpendalCredentialKind::Azure => {
                let has_conn = self.env.contains_key("connection_string");
                let has_acct = self.account_name.is_some() || self.env.contains_key("account_name");
                let has_auth =
                    self.env.contains_key("account_key") || self.env.contains_key("sas_token");
                if !(has_conn || (has_acct && has_auth)) {
                    return Err(Error::ManifestValidation(format!(
                        "{context}: `credential` of type `azure` requires `env.connection_string`, \
                         or `account_name` with `env.account_key` or `env.sas_token`"
                    )));
                }
            }
            OpendalCredentialKind::Http => {
                let has_tok = self.env.contains_key("token");
                let has_basic =
                    self.env.contains_key("username") && self.env.contains_key("password");
                let partial_basic =
                    self.env.contains_key("username") ^ self.env.contains_key("password");
                if partial_basic || (!has_tok && !has_basic) {
                    return Err(Error::ManifestValidation(format!(
                        "{context}: `credential` of type `http` requires `env.token` or both \
                         `env.username` and `env.password`"
                    )));
                }
            }
            OpendalCredentialKind::Ftp => {
                if !self.env.contains_key("username") || !self.env.contains_key("password") {
                    return Err(Error::ManifestValidation(format!(
                        "{context}: `credential` of type `ftp` requires `env.username` and \
                         `env.password`; leave `credential` out to sign in as `anonymous`"
                    )));
                }
            }
            OpendalCredentialKind::Sftp => {
                let ways = ["password", "private_key", "private_key_path"]
                    .iter()
                    .filter(|slot| self.env.contains_key(**slot))
                    .count();
                if !self.env.contains_key("username") || ways != 1 {
                    return Err(Error::ManifestValidation(format!(
                        "{context}: `credential` of type `sftp` requires `env.username` and one \
                         of `env.password`, `env.private_key` or `env.private_key_path`"
                    )));
                }
                if self.env.contains_key("passphrase") && self.env.contains_key("password") {
                    return Err(Error::ManifestValidation(format!(
                        "{context}: `credential.env.passphrase` opens a private key, and this \
                         `credential` signs in with a password"
                    )));
                }
            }
            OpendalCredentialKind::Webhdfs => {
                if self.env.contains_key("username") == self.env.contains_key("token") {
                    return Err(Error::ManifestValidation(format!(
                        "{context}: `credential` of type `webhdfs` requires `env.username` or \
                         `env.token` (a delegation token), not both"
                    )));
                }
            }
        }
        Ok(())
    }

    /// True when this is a GCS credential configured with HMAC keys (`key_id` + `secret`)
    /// rather than OAuth2 / service-account credentials.
    #[cfg(any(feature = "opendal", test))]
    pub(crate) fn is_gcs_hmac(&self) -> bool {
        self.kind == OpendalCredentialKind::Gcs
            && self.env.contains_key("key_id")
            && self.env.contains_key("secret")
    }

    /// True when `self.kind` is compatible with the lowercase URI scheme `scheme`.
    pub(crate) fn scheme_matches(&self, scheme: &str) -> bool {
        match self.kind {
            OpendalCredentialKind::S3 => scheme == "s3",
            OpendalCredentialKind::R2 => matches!(scheme, "s3" | "r2"),
            OpendalCredentialKind::Gcs => matches!(scheme, "gcs" | "gs"),
            OpendalCredentialKind::Azure => matches!(scheme, "azblob" | "az" | "azure"),
            OpendalCredentialKind::Http => matches!(scheme, "http" | "https"),
            OpendalCredentialKind::Ftp => scheme == "ftp",
            OpendalCredentialKind::Sftp => scheme == "sftp",
            OpendalCredentialKind::Webhdfs => matches!(scheme, "webhdfs" | "swebhdfs"),
        }
    }

    pub(crate) fn group_kind(&self) -> &'static str {
        match self.kind {
            OpendalCredentialKind::S3 | OpendalCredentialKind::R2 => "s3_r2",
            OpendalCredentialKind::Gcs => "gcs",
            OpendalCredentialKind::Azure => "azure",
            OpendalCredentialKind::Http => {
                if self.env.contains_key("username") || self.env.contains_key("password") {
                    "http_basic"
                } else {
                    "single"
                }
            }
            OpendalCredentialKind::Ftp => "ftp",
            OpendalCredentialKind::Sftp => "sftp",
            OpendalCredentialKind::Webhdfs => "webhdfs",
        }
    }

    pub(crate) fn requirements(&self) -> Vec<SecretRequirement> {
        let group = Some(self.group_kind().to_string());
        self.env
            .iter()
            .map(|(slot, env_var)| {
                let sensitive = matches!(
                    slot.as_str(),
                    "key_id"
                        | "secret"
                        | "session_token"
                        | "credential"
                        | "token"
                        | "connection_string"
                        | "account_key"
                        | "sas_token"
                        | "password"
                        | "private_key"
                        | "passphrase"
                );
                let required = match self.kind {
                    OpendalCredentialKind::S3 => match slot.as_str() {
                        "key_id" | "secret" => true,
                        "region" => self.region.is_none(),
                        _ => false,
                    },
                    OpendalCredentialKind::R2 => match slot.as_str() {
                        "key_id" | "secret" => true,
                        "account_id" => self.account_id.is_none() && self.endpoint.is_none(),
                        "endpoint" => {
                            self.account_id.is_none()
                                && self.endpoint.is_none()
                                && !self.env.contains_key("account_id")
                        }
                        _ => false,
                    },
                    OpendalCredentialKind::Gcs => matches!(
                        slot.as_str(),
                        "key_id" | "secret" | "credential" | "credential_path" | "token"
                    ),
                    OpendalCredentialKind::Azure => match slot.as_str() {
                        "connection_string" | "account_key" | "sas_token" => true,
                        "account_name" => {
                            self.account_name.is_none()
                                && !self.env.contains_key("connection_string")
                        }
                        _ => false,
                    },
                    OpendalCredentialKind::Http => {
                        matches!(slot.as_str(), "token" | "username" | "password")
                    }
                    // Every slot these admit is one the step was written to use.
                    OpendalCredentialKind::Ftp
                    | OpendalCredentialKind::Sftp
                    | OpendalCredentialKind::Webhdfs => true,
                };
                SecretRequirement {
                    env_var: env_var.clone(),
                    slot: slot.clone(),
                    group_kind: group.clone(),
                    required,
                    sensitive,
                }
            })
            .collect()
    }
}

/// `authority` with `port` added when it names none. An authority here is a host with an
/// optional port, never an IPv6 address: [`parse_store_url`] admits no brackets.
#[cfg(feature = "opendal")]
pub(crate) fn with_port(authority: &str, port: u16) -> String {
    if authority.contains(':') {
        authority.to_string()
    } else {
        format!("{authority}:{port}")
    }
}

/// The server and sign-in an `sftp://` step names, for [`crate::sftp::Sftp::connect`].
#[cfg(feature = "opendal")]
pub(crate) fn sftp_address(
    authority: &str,
    credential: &OpendalCredential,
    secret: impl Fn(&str) -> Result<String>,
) -> Result<crate::sftp::Address> {
    use crate::sftp::Login;

    let slot = |name: &str| credential.env.get(name).map(|var| secret(var)).transpose();
    let with_port = with_port(authority, 22);
    let (host, port) = with_port.rsplit_once(':').expect("with_port adds one");
    let key = match slot("private_key_path")? {
        Some(path) => Some(std::fs::read_to_string(&path).map_err(|e| {
            Error::ManifestValidation(format!("read the private key at {path}: {e}"))
        })?),
        None => slot("private_key")?,
    };
    Ok(crate::sftp::Address {
        host: host.to_string(),
        port: port.parse().expect("parse_store_url checks the port"),
        username: secret(&credential.env["username"])?,
        login: match key {
            Some(key) => Login::Key {
                key,
                passphrase: slot("passphrase")?,
            },
            None => Login::Password(secret(&credential.env["password"])?),
        },
        host_key: credential.host_key.clone(),
    })
}

/// Optional HTTP client configuration for `http://` / `https://` operators.
#[cfg(feature = "opendal")]
pub(crate) struct HttpOperatorOptions {
    pub(crate) headers: Vec<(String, String)>,
    pub(crate) credentialed: bool,
}

/// The store [`build_operator`] reaches, and what signs in to it.
#[cfg(feature = "opendal")]
#[derive(Clone, Copy)]
pub(crate) struct StoreAddress<'a> {
    /// What is reaching the store, named first in each error.
    pub(crate) context: &'a str,
    pub(crate) scheme: &'a str,
    /// The host, bucket or container.
    pub(crate) authority: &'a str,
    pub(crate) credential: Option<&'a OpendalCredential>,
}

/// Build an OpenDAL [`opendal::Operator`] for the store at `address`.
///
/// Shared by `opendal_fetch@1` and `arc storage ls`. Dispatches GCS HMAC credentials
/// (`key_id` + `secret`) through `services::S3` targeting [`GCS_S3_INTEROP_ENDPOINT`]
/// (or an explicit `endpoint` override) in path-style mode with `region = "auto"`.
#[cfg(feature = "opendal")]
pub(crate) fn build_operator<FReq, FOpt, FErr>(
    address: StoreAddress<'_>,
    http_opts: Option<HttpOperatorOptions>,
    timeout: Option<Duration>,
    req_secret: FReq,
    opt_secret: FOpt,
    make_err: FErr,
) -> Result<opendal::Operator>
where
    FReq: Fn(&str) -> Result<String>,
    FOpt: Fn(&str) -> Option<String>,
    FErr: Fn(String) -> Error,
{
    use opendal::{Operator as DalOperator, services};

    let StoreAddress {
        context,
        scheme,
        authority,
        credential,
    } = address;
    let build_err = |msg: String| make_err(msg);

    match scheme {
        "http" | "https" => {
            let endpoint = credential
                .and_then(|c| c.endpoint.as_deref())
                .map(str::to_string)
                .unwrap_or_else(|| format!("{scheme}://{authority}"));
            let mut builder = services::Http::default().endpoint(&endpoint);
            if let Some(cred) = credential {
                if let Some(var) = cred.env.get("token") {
                    let val = req_secret(var)?;
                    builder = builder.token(&val);
                }
                if let Some(var) = cred.env.get("username") {
                    let val = req_secret(var)?;
                    builder = builder.username(&val);
                }
                if let Some(var) = cred.env.get("password") {
                    let val = req_secret(var)?;
                    builder = builder.password(&val);
                }
            }
            let dal = DalOperator::new(builder)
                .map_err(|e| build_err(format!("{context}: http backend: {e}")))?;

            let credentialed =
                credential.is_some() || http_opts.as_ref().is_some_and(|opts| opts.credentialed);
            attach_http_transport(
                dal,
                context,
                http_opts.map(|o| o.headers).unwrap_or_default(),
                if credentialed {
                    Redirects::Refuse
                } else {
                    Redirects::Follow
                },
                timeout,
                &build_err,
            )
        }
        "s3" | "r2" => {
            let mut builder = services::S3::default().bucket(authority);
            if let Some(cred) = credential {
                builder = builder.disable_config_load();
                let key_id = req_secret(&cred.env["key_id"])?;
                let secret = req_secret(&cred.env["secret"])?;
                builder = builder.access_key_id(&key_id).secret_access_key(&secret);
                if let Some(var) = cred.env.get("session_token")
                    && let Some(tok) = opt_secret(var)
                {
                    builder = builder.session_token(&tok);
                }
                let region = cred
                    .region
                    .clone()
                    .or_else(|| cred.env.get("region").and_then(|v| opt_secret(v)))
                    .or_else(|| {
                        if cred.kind == OpendalCredentialKind::R2 {
                            Some("auto".to_string())
                        } else {
                            None
                        }
                    });
                if let Some(ref region) = region {
                    builder = builder.region(region);
                }
                let endpoint = cred
                    .endpoint
                    .clone()
                    .or_else(|| cred.env.get("endpoint").and_then(|v| opt_secret(v)))
                    .or_else(|| {
                        if cred.kind == OpendalCredentialKind::R2 {
                            cred.account_id
                                .clone()
                                .or_else(|| cred.env.get("account_id").and_then(|v| opt_secret(v)))
                                .map(|acct| format!("https://{acct}.r2.cloudflarestorage.com"))
                        } else {
                            None
                        }
                    });
                if cred.kind == OpendalCredentialKind::R2 && endpoint.is_none() {
                    return Err(build_err(format!(
                        "{context}: r2 credential missing endpoint or account_id"
                    )));
                }
                if let Some(ref ep) = endpoint {
                    builder = builder.endpoint(ep);
                }
            }
            let dal = DalOperator::new(builder)
                .map_err(|e| build_err(format!("{context}: s3 backend: {e}")))?;
            // Object-store calls may carry explicit or ambient credentials (including
            // `x-amz-security-token`), so always refuse HTTP redirects.
            attach_http_transport(
                dal,
                context,
                Vec::new(),
                Redirects::Refuse,
                timeout,
                &build_err,
            )
        }
        "gcs" | "gs" => {
            if let Some(cred) = credential
                && cred.is_gcs_hmac()
            {
                let key_id = req_secret(&cred.env["key_id"])?;
                let secret = req_secret(&cred.env["secret"])?;
                let endpoint = cred
                    .endpoint
                    .clone()
                    .or_else(|| cred.env.get("endpoint").and_then(|v| opt_secret(v)))
                    .unwrap_or_else(|| GCS_S3_INTEROP_ENDPOINT.to_string());
                // GCS XML API S3-interop uses path-style requests (virtual-host style left off)
                // and `region = "auto"`.
                let builder = services::S3::default()
                    .bucket(authority)
                    .disable_config_load()
                    .access_key_id(&key_id)
                    .secret_access_key(&secret)
                    .region("auto")
                    .endpoint(&endpoint);
                let dal = DalOperator::new(builder)
                    .map_err(|e| build_err(format!("{context}: gcs s3-interop backend: {e}")))?;
                return attach_http_transport(
                    dal,
                    context,
                    Vec::new(),
                    Redirects::Refuse,
                    timeout,
                    &build_err,
                );
            }

            let mut builder = services::Gcs::default().bucket(authority);
            if let Some(cred) = credential {
                builder = builder.disable_config_load().disable_vm_metadata();
                if let Some(var) = cred.env.get("credential") {
                    let val = req_secret(var)?;
                    builder = builder.credential(&val);
                }
                if let Some(var) = cred.env.get("credential_path") {
                    let val = req_secret(var)?;
                    builder = builder.credential_path(&val);
                }
                if let Some(var) = cred.env.get("token") {
                    let val = req_secret(var)?;
                    builder = builder.token(val);
                }
                let endpoint = cred
                    .endpoint
                    .clone()
                    .or_else(|| cred.env.get("endpoint").and_then(|v| opt_secret(v)));
                if let Some(ref ep) = endpoint {
                    builder = builder.endpoint(ep);
                }
            }
            let dal = DalOperator::new(builder)
                .map_err(|e| build_err(format!("{context}: gcs backend: {e}")))?;
            attach_http_transport(
                dal,
                context,
                Vec::new(),
                Redirects::Refuse,
                timeout,
                &build_err,
            )
        }
        "azblob" | "az" | "azure" => {
            let mut builder = if let Some(cred) = credential
                && let Some(var) = cred.env.get("connection_string")
            {
                let conn = req_secret(var)?;
                services::Azblob::from_connection_string(&conn)
                    .map_err(|_| {
                        build_err(format!(
                            "{context}: invalid azure connection string in \
                             `credential.env.connection_string` (expected semicolon-separated `Key=Value` pairs)"
                        ))
                    })?
                    .container(authority)
            } else {
                services::Azblob::default().container(authority)
            };
            if let Some(cred) = credential
                && !cred.env.contains_key("connection_string")
            {
                let account_name = if let Some(ref acct) = cred.account_name {
                    Some(acct.clone())
                } else if let Some(var) = cred.env.get("account_name") {
                    Some(req_secret(var)?)
                } else {
                    None
                };
                if let Some(ref acct) = account_name {
                    builder = builder.account_name(acct);
                }
                let endpoint = cred
                    .endpoint
                    .clone()
                    .or_else(|| cred.env.get("endpoint").and_then(|v| opt_secret(v)))
                    .or_else(|| {
                        account_name
                            .as_deref()
                            .map(|acct| format!("https://{acct}.blob.core.windows.net"))
                    });
                if let Some(ref ep) = endpoint {
                    builder = builder.endpoint(ep);
                }
                if let Some(var) = cred.env.get("account_key") {
                    let val = req_secret(var)?;
                    builder = builder.account_key(&val);
                }
                if let Some(var) = cred.env.get("sas_token") {
                    let val = req_secret(var)?;
                    builder = builder.sas_token(&val);
                }
            }
            let dal = DalOperator::new(builder)
                .map_err(|e| build_err(format!("{context}: azure backend: {e}")))?;
            attach_http_transport(
                dal,
                context,
                Vec::new(),
                Redirects::Refuse,
                timeout,
                &build_err,
            )
        }
        "ftp" => {
            if has_control_chars(authority) {
                return Err(build_err(format!(
                    "{context}: FTP server address cannot contain control characters"
                )));
            }
            let mut builder = services::Ftp::default().endpoint(&format!("ftp://{authority}"));
            builder = match credential {
                Some(cred) => {
                    let user = req_secret(&cred.env["username"])?;
                    let password = req_secret(&cred.env["password"])?;
                    if has_control_chars(&user) {
                        return Err(build_err(format!(
                            "{context}: FTP username cannot contain control characters"
                        )));
                    }
                    if has_control_chars(&password) {
                        return Err(build_err(format!(
                            "{context}: FTP password cannot contain control characters"
                        )));
                    }
                    builder.user(&user).password(&password)
                }
                None => builder.user("anonymous").password("anonymous"),
            };
            DalOperator::new(builder).map_err(|e| build_err(format!("{context}: ftp backend: {e}")))
        }
        "webhdfs" | "swebhdfs" => {
            // OpenDAL writes both into the query of each request as they are.
            let encoded = |value: String| in_a_query(&value);
            let https = scheme == "swebhdfs";
            let mut builder = services::Webhdfs::default().endpoint(&format!(
                "{}://{}",
                if https { "https" } else { "http" },
                with_port(authority, if https { 9871 } else { 9870 })
            ));
            if let Some(cred) = credential {
                if let Some(var) = cred.env.get("username") {
                    builder = builder.user_name(&encoded(req_secret(var)?));
                }
                if let Some(var) = cred.env.get("token") {
                    builder = builder.delegation(&encoded(req_secret(var)?));
                }
            }
            let dal = DalOperator::new(builder)
                .map_err(|e| build_err(format!("{context}: webhdfs backend: {e}")))?;
            attach_http_transport(
                dal,
                context,
                Vec::new(),
                Redirects::HdfsDataNode { https },
                timeout,
                &build_err,
            )
        }
        other => Err(Error::ManifestValidation(format!(
            "{context}: unsupported scheme '{other}' (http, https, s3, r2, gcs, azblob, ftp, sftp, webhdfs, swebhdfs)"
        ))),
    }
}

/// What a store's HTTP client does with a redirect.
#[cfg(feature = "opendal")]
enum Redirects {
    Follow,
    Refuse,
    /// WebHDFS answers a read with one redirect, from the name node to the data node that
    /// holds the bytes. The name node writes whatever sign-in the data node needs into
    /// that address itself, so the hop is followed: once, and never from HTTPS to HTTP. No
    /// header carries the step's own sign-in on: it is in the first address's query, which
    /// reqwest would repeat in `Referer`, so that header is turned off.
    HdfsDataNode {
        https: bool,
    },
}

#[cfg(feature = "opendal")]
fn attach_http_transport<FErr>(
    dal: opendal::Operator,
    context: &str,
    headers: Vec<(String, String)>,
    redirects: Redirects,
    timeout: Option<Duration>,
    make_err: &FErr,
) -> Result<opendal::Operator>
where
    FErr: Fn(String) -> Error,
{
    use reqwest::header::{HeaderMap, HeaderName, HeaderValue};

    let mut client_builder = reqwest::Client::builder();
    if !headers.is_empty() {
        let mut hm = HeaderMap::new();
        for (k, v) in headers {
            let name = HeaderName::from_bytes(k.as_bytes()).map_err(|e| {
                Error::ManifestValidation(format!("{context}: bad header name '{k}': {e}"))
            })?;
            let val = HeaderValue::from_str(&v).map_err(|_| {
                Error::ManifestValidation(format!("{context}: invalid header value for '{k}'"))
            })?;
            hm.insert(name, val);
        }
        client_builder = client_builder.default_headers(hm);
    }
    match redirects {
        Redirects::Follow => {}
        // Never follow redirects while carrying credentials or secret headers.
        Redirects::Refuse => {
            client_builder = client_builder.redirect(reqwest::redirect::Policy::none());
        }
        Redirects::HdfsDataNode { https } => {
            client_builder = client_builder
                .redirect(reqwest::redirect::Policy::limited(1))
                .referer(false)
                .https_only(https);
        }
    }
    if let Some(t) = timeout {
        client_builder = client_builder.connect_timeout(t).timeout(t);
    }
    let client = client_builder
        .build()
        .map_err(|e| make_err(format!("{context}: build http client: {e}")))?;
    let transport = RangeCheckedTransport(opendal_http_transport_reqwest::ReqwestTransport::new(
        client,
    ));
    Ok(dal.with_context(
        opendal::OperationContext::new()
            .with_http_transport(opendal::HttpTransporter::new(transport)),
    ))
}

/// Wraps OpenDAL's reqwest transport so a ranged `GET` never accepts a `200 OK`
/// response or a `206 Partial Content` whose `Content-Range` starts elsewhere.
///
/// OpenDAL's `RetryLayer` resumes a broken stream by asking for a `Range` from the
/// byte already read, while OpenDAL's HTTP-backed readers accept `200` and `206`
/// alike. A server that ignores `Range` therefore sends the object from byte 0 on
/// every retry: once, that silently repeats the prefix in the output; repeatedly,
/// each chunk resets `RetryReadStream`'s retry count and loops without end.
/// Returning a permanent error stops the retry loop at once.
#[cfg(feature = "opendal")]
#[derive(Debug, Clone)]
struct RangeCheckedTransport(opendal_http_transport_reqwest::ReqwestTransport);

#[cfg(feature = "opendal")]
impl opendal::HttpTransport for RangeCheckedTransport {
    async fn fetch(
        &self,
        req: http::Request<opendal::Buffer>,
    ) -> opendal::Result<http::Response<opendal::HttpBody>> {
        let asked_range = (req.method() == http::Method::GET)
            .then(|| req.headers().get(http::header::RANGE).cloned())
            .flatten();
        let resp = self.0.fetch(req).await?;
        if let Some(asked) = asked_range {
            check_ranged_response(&asked, resp.status(), resp.headers())?;
        }
        Ok(resp)
    }
}

/// Validate the status and `Content-Range` of a response to a ranged `GET`.
///
/// Returns a permanent OpenDAL error (never retried by `RetryLayer`) when the
/// server ignored `Range` (`200 OK`) or answered `206 Partial Content` whose
/// `Content-Range` does not start at the requested byte offset. Other statuses
/// are left to OpenDAL's service error parser.
#[cfg(feature = "opendal")]
fn check_ranged_response(
    asked: &http::HeaderValue,
    status: http::StatusCode,
    headers: &http::HeaderMap,
) -> opendal::Result<()> {
    let asked_text = String::from_utf8_lossy(asked.as_bytes());
    if status == http::StatusCode::OK {
        return Err(opendal::Error::new(
            opendal::ErrorKind::Unexpected,
            "server ignored Range header and answered 200 OK",
        )
        .with_operation("http::fetch")
        .with_context("range", asked_text.into_owned()));
    }
    if status == http::StatusCode::PARTIAL_CONTENT
        && let Some((expected_start, expected_end)) =
            asked.to_str().ok().and_then(parse_range_bounds)
    {
        let got = headers
            .get(http::header::CONTENT_RANGE)
            .and_then(|v| v.to_str().ok());
        let matches = got
            .and_then(parse_content_range_bounds)
            .is_some_and(|(first, last)| {
                first == expected_start && expected_end.is_none_or(|max_end| last <= max_end)
            });
        if !matches {
            let mut err = opendal::Error::new(
                opendal::ErrorKind::Unexpected,
                "server answered 206 Partial Content without a matching Content-Range",
            )
            .with_operation("http::fetch")
            .with_context("range", asked_text.into_owned());
            if let Some(cr) = got {
                err = err.with_context("content_range", cr.to_string());
            }
            return Err(err);
        }
    }
    Ok(())
}

#[cfg(feature = "opendal")]
fn parse_ascii_u64(s: &str) -> Option<u64> {
    s.bytes()
        .all(|b| b.is_ascii_digit())
        .then(|| s.parse::<u64>().ok())
        .flatten()
}

/// `(start, optional_end)` of a single `Range: bytes=<start>-[<end>]` header.
/// Returns `None` for suffix ranges (`bytes=-<n>`), multi-range headers, or other units.
#[cfg(feature = "opendal")]
fn parse_range_bounds(header: &str) -> Option<(u64, Option<u64>)> {
    let (unit, spec) = header.trim().split_once('=')?;
    if !unit.eq_ignore_ascii_case("bytes") || spec.contains(',') {
        return None;
    }
    let (start, end) = spec.trim().split_once('-')?;
    let start = parse_ascii_u64(start)?;
    let end = if end.is_empty() {
        None
    } else {
        let end = parse_ascii_u64(end)?;
        if end < start {
            return None;
        }
        Some(end)
    };
    Some((start, end))
}

/// `(first, last)` of a valid `Content-Range: bytes <first>-<last>/<total|*>` header.
#[cfg(feature = "opendal")]
fn parse_content_range_bounds(header: &str) -> Option<(u64, u64)> {
    let (unit, rest) = header
        .trim()
        .split_once(|c: char| c.is_ascii_whitespace())?;
    if !unit.eq_ignore_ascii_case("bytes") {
        return None;
    }
    let (span, total) = rest.trim().split_once('/')?;
    let (first, last) = span.split_once('-')?;
    let first = parse_ascii_u64(first)?;
    let last = parse_ascii_u64(last)?;
    if last < first {
        return None;
    }
    if total != "*" {
        let total = parse_ascii_u64(total)?;
        if total <= last {
            return None;
        }
    }
    Some((first, last))
}

// ─────────────────────────────────────────────────────────────────────────────
// `arc storage ls` domain types, URI parser, pagination, and listing engine
// ─────────────────────────────────────────────────────────────────────────────

/// Kind of entry returned by `arc storage ls`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(not(feature = "opendal"), allow(dead_code))]
pub(crate) enum StorageEntryKind {
    Dir,
    File,
}

/// One directory or object entry returned by `arc storage ls`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[cfg_attr(not(feature = "opendal"), allow(dead_code))]
pub(crate) struct StorageEntry {
    pub(crate) name: String,
    pub(crate) uri: String,
    pub(crate) kind: StorageEntryKind,
    pub(crate) size: Option<u64>,
    pub(crate) last_modified: Option<String>,
}

/// JSON stdout payload for `arc storage ls --json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[cfg_attr(not(feature = "opendal"), allow(dead_code))]
pub(crate) struct StorageListResult {
    pub(crate) uri: String,
    pub(crate) scheme: String,
    pub(crate) entries: Vec<StorageEntry>,
    pub(crate) truncated: bool,
    pub(crate) next_cursor: Option<String>,
}

/// Machine-readable error codes for `arc storage ls --json` failures (exit 1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
#[allow(dead_code)]
pub(crate) enum StorageErrorCode {
    MissingFeature,
    InvalidUri,
    MissingSecret,
    AuthFailed,
    NotFound,
    PermissionDenied,
    NetworkError,
    StorageError,
}

impl StorageErrorCode {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            StorageErrorCode::MissingFeature => "missing_feature",
            StorageErrorCode::InvalidUri => "invalid_uri",
            StorageErrorCode::MissingSecret => "missing_secret",
            StorageErrorCode::AuthFailed => "auth_failed",
            StorageErrorCode::NotFound => "not_found",
            StorageErrorCode::PermissionDenied => "permission_denied",
            StorageErrorCode::NetworkError => "network_error",
            StorageErrorCode::StorageError => "storage_error",
        }
    }
}

/// JSON error payload for `arc storage ls --json` failures (exit 1).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct StorageError {
    pub(crate) error: StorageErrorCode,
    pub(crate) message: String,
}

impl StorageError {
    pub(crate) fn new(error: StorageErrorCode, message: impl Into<String>) -> Self {
        Self {
            error,
            message: message.into(),
        }
    }

    pub(crate) fn scrubbed(self, scrubber: &SecretScrubber) -> Self {
        Self {
            error: self.error,
            message: scrubber.scrub(&self.message),
        }
    }
}

/// Input arguments for [`list_storage`].
#[cfg_attr(not(feature = "opendal"), allow(dead_code))]
pub(crate) struct StorageLsRequest {
    pub(crate) uri: String,
    pub(crate) dir: Option<PathBuf>,
    pub(crate) credential_json: Option<String>,
    pub(crate) secrets_input: Option<SecretInput>,
    pub(crate) limit: usize,
    pub(crate) cursor: Option<String>,
}

/// Validated object-store URI for `arc storage ls` and the `opendal_*` operators.
#[cfg_attr(not(any(feature = "opendal", test)), allow(dead_code))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ParsedStorageUri {
    pub(crate) scheme: String,
    pub(crate) bucket: String,
    pub(crate) prefix: String,
    pub(crate) canonical_uri: String,
}

/// True when `value` contains an ASCII control character (including CR, LF and NUL).
pub(crate) fn has_control_chars(value: &str) -> bool {
    value.bytes().any(|b| b < 0x20 || b == 0x7f)
}

/// Parse and validate an object-store URI (`s3://`, `r2://`, `gcs://`, `gs://`,
/// `azblob://`, `az://`, `azure://`). Refuses unsupported schemes, inline
/// credentials (`@`), query/fragment components, leading `/`, empty segments,
/// `.` and `..` segments, and control characters.
#[cfg(any(feature = "opendal", test))]
pub(crate) fn parse_storage_uri(raw: &str) -> std::result::Result<ParsedStorageUri, StorageError> {
    if has_control_chars(raw) {
        return Err(StorageError::new(
            StorageErrorCode::InvalidUri,
            "storage URI cannot contain control characters",
        ));
    }
    let Some((scheme, rest)) = raw.split_once("://") else {
        return Err(StorageError::new(
            StorageErrorCode::InvalidUri,
            format!(
                "storage URI must start with a supported scheme \
                 (s3://, r2://, gcs://, gs://, azblob://, az://, azure://), got '{raw}'"
            ),
        ));
    };
    if !matches!(
        scheme,
        "s3" | "r2" | "gcs" | "gs" | "azblob" | "az" | "azure"
    ) {
        return Err(StorageError::new(
            StorageErrorCode::InvalidUri,
            format!(
                "unsupported storage URI scheme '{scheme}://' \
                 (supported: s3://, r2://, gcs://, gs://, azblob://, az://, azure://)"
            ),
        ));
    }
    let mut place = parse_place(scheme, rest, false)?;
    if !place.prefix.is_empty() && !place.prefix.ends_with('/') {
        place.prefix.push('/');
        place.canonical_uri.push('/');
    }
    Ok(place)
}

/// The schemes whose URL names a server, `host` or `host:port`, rather than a bucket.
pub(crate) const SERVER_SCHEMES: [&str; 4] = ["ftp", "sftp", "webhdfs", "swebhdfs"];

/// The schemes `opendal_list` and `opendal_put` reach: every store `opendal_fetch` does,
/// less plain HTTP, which has no listing and no agreed way to store a file.
pub(crate) const STORE_SCHEMES: [&str; 11] = [
    "s3", "r2", "gcs", "gs", "azblob", "az", "azure", "ftp", "sftp", "webhdfs", "swebhdfs",
];

/// Parse the store URL a step gives, refusing what [`parse_storage_uri`] refuses. The path
/// is kept as written: `raw/a.csv` is a file, `raw/` a folder and `raw/2026-` the start of
/// a key. That of a [`SERVER_SCHEMES`] URL is counted from the server's root folder.
pub(crate) fn parse_store_url(raw: &str) -> std::result::Result<ParsedStorageUri, StorageError> {
    let scheme = raw.split_once("://").map(|(scheme, _)| scheme);
    let Some(scheme) = scheme.filter(|s| STORE_SCHEMES.contains(s)) else {
        return Err(StorageError::new(
            StorageErrorCode::InvalidUri,
            format!(
                "the URL must start with one of {}://",
                STORE_SCHEMES.join("://, ")
            ),
        ));
    };
    if has_control_chars(raw) {
        return Err(StorageError::new(
            StorageErrorCode::InvalidUri,
            "storage URI cannot contain control characters",
        ));
    }
    let rest = &raw[scheme.len() + "://".len()..];
    parse_place(scheme, rest, SERVER_SCHEMES.contains(&scheme))
}

/// Whether `authority` is a host name or IPv4 address, with a port or without.
fn is_server(authority: &str) -> bool {
    let (host, port) = match authority.split_once(':') {
        Some((host, port)) => (host, Some(port)),
        None => (authority, None),
    };
    !host.is_empty()
        && host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
        && port.is_none_or(|p| {
            p.bytes().all(|b| b.is_ascii_digit()) && p.parse::<u16>().is_ok_and(|p| p > 0)
        })
}

/// The part of a storage URI after its scheme: the bucket, or the server when `server`,
/// and the path below it, as written.
fn parse_place(
    scheme: &str,
    rest: &str,
    server: bool,
) -> std::result::Result<ParsedStorageUri, StorageError> {
    if rest.contains('?') || rest.contains('#') {
        return Err(StorageError::new(
            StorageErrorCode::InvalidUri,
            "storage URI must not contain query ('?') or fragment ('#') components",
        ));
    }
    let (bucket, raw_prefix) = match rest.split_once('/') {
        Some((b, p)) => (b, p),
        None => (rest, ""),
    };
    if server {
        if !is_server(bucket) {
            // Not quoted: a password is what an address refused here most often holds.
            return Err(StorageError::new(
                StorageErrorCode::InvalidUri,
                "storage URI must name a server as `host` or `host:port`, with any username \
                 and password under `credential`",
            ));
        }
    } else if bucket.is_empty()
        || bucket == "."
        || bucket == ".."
        || !bucket
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
    {
        return Err(StorageError::new(
            StorageErrorCode::InvalidUri,
            "storage URI must name a valid bucket or container (ASCII letters, digits, '.', '-', or '_')",
        ));
    }
    if raw_prefix.starts_with('/') {
        return Err(StorageError::new(
            StorageErrorCode::InvalidUri,
            "storage URI key prefix must not contain empty path segments",
        ));
    }

    let trimmed = raw_prefix.strip_suffix('/').unwrap_or(raw_prefix);
    if !trimmed.is_empty() {
        for seg in trimmed.split('/') {
            if seg.is_empty() || seg == "." || seg == ".." || seg.contains('\\') {
                return Err(StorageError::new(
                    StorageErrorCode::InvalidUri,
                    "storage URI key prefix must not contain empty, '.', '..', or '\\' segments",
                ));
            }
        }
    }

    let canonical_uri = format!("{scheme}://{bucket}/{raw_prefix}");
    Ok(ParsedStorageUri {
        scheme: scheme.to_string(),
        bucket: bucket.to_string(),
        prefix: raw_prefix.to_string(),
        canonical_uri,
    })
}

#[cfg(any(feature = "opendal", test))]
pub(crate) fn format_cursor(offset: usize) -> String {
    format!("v1:{offset}")
}

#[cfg(any(feature = "opendal", test))]
pub(crate) fn parse_cursor(raw: &str) -> std::result::Result<usize, StorageError> {
    let Some(num) = raw.strip_prefix("v1:") else {
        return Err(StorageError::new(
            StorageErrorCode::StorageError,
            format!("invalid pagination cursor '{raw}'"),
        ));
    };
    if num.is_empty() || !num.bytes().all(|b| b.is_ascii_digit()) {
        return Err(StorageError::new(
            StorageErrorCode::StorageError,
            format!("invalid pagination cursor '{raw}'"),
        ));
    }
    num.parse::<usize>().map_err(|_| {
        StorageError::new(
            StorageErrorCode::StorageError,
            format!("invalid pagination cursor '{raw}'"),
        )
    })
}

/// `value` as a URL's query holds it. A request that fails can be quoted with its URL, so
/// a run scrubs a token in this form too.
pub(crate) fn in_a_query(value: &str) -> String {
    url::form_urlencoded::byte_serialize(value.as_bytes()).collect()
}

/// Extract sensitive values embedded inside an Azure Storage connection string
/// (`AccountKey=...` and `SharedAccessSignature=...`) so error scrubbing catches
/// partial echoes as well as the whole string.
pub(crate) fn extract_azure_connection_string_secrets(conn: &str) -> Vec<String> {
    let mut out = Vec::new();
    for part in conn.split(';') {
        if let Some((key, val)) = part.split_once('=') {
            let k = key.trim();
            let v = val.trim();
            if !v.is_empty()
                && (k.eq_ignore_ascii_case("AccountKey")
                    || k.eq_ignore_ascii_case("SharedAccessSignature"))
            {
                out.push(v.to_string());
            }
        }
    }
    out
}

/// Collect every sensitive value resolved for an `arc storage ls` call into a
/// [`SecretScrubber`].
#[cfg(any(feature = "opendal", test))]
fn build_storage_scrubber(
    credential: Option<&OpendalCredential>,
    resolver: &SecretResolver,
    secrets_input: Option<&SecretInput>,
    dotenv: &HashMap<String, String>,
) -> SecretScrubber {
    let mut sensitive_values = Vec::new();
    let mut non_sensitive_declared: HashSet<&str> = HashSet::new();

    if let Some(input) = secrets_input {
        sensitive_values.extend(input.secret_named_values());
    }

    if let Some(cred) = credential {
        for req in cred.requirements() {
            if req.sensitive {
                if let Some(val) = resolver.resolve_value(&req.env_var) {
                    if req.slot == "connection_string" {
                        sensitive_values.extend(extract_azure_connection_string_secrets(&val));
                    }
                    sensitive_values.push(val);
                }
            } else {
                non_sensitive_declared.insert(
                    cred.env
                        .get(&req.slot)
                        .map(String::as_str)
                        .unwrap_or_default(),
                );
            }
        }
    }

    for var in AMBIENT_CLOUD_SECRET_VARS {
        if let Some(val) = resolver.resolve_value(var) {
            if *var == "AZURE_STORAGE_CONNECTION_STRING" {
                sensitive_values.extend(extract_azure_connection_string_secrets(&val));
            }
            sensitive_values.push(val);
        }
    }

    for (name, val) in dotenv {
        if crate::contract::is_secret_key(name) && !non_sensitive_declared.contains(name.as_str()) {
            sensitive_values.push(val.clone());
        }
    }

    SecretScrubber::new(sensitive_values)
}

#[cfg(feature = "opendal")]
fn classify_opendal_error(err: &opendal::Error) -> StorageErrorCode {
    use opendal::ErrorKind;

    let lower = err.to_string().to_ascii_lowercase();
    let looks_like_auth = lower.contains("invalidaccesskeyid")
        || lower.contains("signaturedoesnotmatch")
        || lower.contains("expiredtoken")
        || lower.contains("invalidtoken")
        || lower.contains("authenticationfailed")
        || lower.contains("invalidsecurity")
        || lower.contains("invalid_grant")
        || lower.contains("status: 401")
        || lower.contains("401 unauthorized")
        || lower.contains("unauthorized");

    match err.kind() {
        ErrorKind::NotFound => StorageErrorCode::NotFound,
        ErrorKind::PermissionDenied => {
            if looks_like_auth {
                StorageErrorCode::AuthFailed
            } else {
                StorageErrorCode::PermissionDenied
            }
        }
        _ => {
            if looks_like_auth {
                StorageErrorCode::AuthFailed
            } else if lower.contains("error sending request")
                || lower.contains("connection refused")
                || lower.contains("timed out")
                || lower.contains("timeout")
                || lower.contains("dns error")
                || lower.contains("failed to lookup")
                || lower.contains("connection reset")
                || lower.contains("broken pipe")
                || lower.contains("connect error")
            {
                StorageErrorCode::NetworkError
            } else {
                StorageErrorCode::StorageError
            }
        }
    }
}

/// Execute one-level directory listing against an already-constructed OpenDAL
/// [`opendal::Operator`]. Separated from credential/URI setup so unit tests can
/// drive it directly with `opendal::services::Memory` and small scan caps.
#[cfg(feature = "opendal")]
fn list_with_operator(
    op: &opendal::Operator,
    uri: &ParsedStorageUri,
    limit: usize,
    offset: usize,
    scan_cap: usize,
) -> std::result::Result<StorageListResult, StorageError> {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .map_err(|e| {
            StorageError::new(
                StorageErrorCode::StorageError,
                format!("storage ls: tokio runtime: {e}"),
            )
        })?;
    let _guard = rt.enter();
    let bop = opendal::blocking::Operator::new(op.clone()).map_err(|e| {
        StorageError::new(
            StorageErrorCode::StorageError,
            format!("storage ls: blocking bridge: {e}"),
        )
    })?;

    let opts = opendal::options::ListOptions {
        recursive: false,
        limit: Some(MAX_LIST_LIMIT),
        ..Default::default()
    };
    let lister = bop
        .lister_options(&uri.prefix, opts)
        .map_err(|e| StorageError::new(classify_opendal_error(&e), e.to_string()))?;

    let mut all_entries: Vec<StorageEntry> = Vec::new();
    let mut hit_scan_cap = false;

    for item in lister {
        let entry =
            item.map_err(|e| StorageError::new(classify_opendal_error(&e), e.to_string()))?;
        let raw_path = entry.path().trim_start_matches('/');
        let rel = match raw_path.strip_prefix(&uri.prefix) {
            Some(r) => r,
            None => continue,
        };
        if rel.is_empty() || rel == "/" {
            continue;
        }
        if all_entries.len() >= scan_cap {
            hit_scan_cap = true;
            break;
        }

        let meta = entry.metadata();
        let is_dir = meta.is_dir() || rel.ends_with('/');
        let (kind, name, full_key, size, last_modified) = if is_dir {
            let trimmed = rel.trim_end_matches('/');
            if trimmed.is_empty() {
                continue;
            }
            let dir_name = format!("{trimmed}/");
            let key = format!("{}{dir_name}", uri.prefix);
            (StorageEntryKind::Dir, dir_name, key, None, None)
        } else {
            let key = format!("{}{rel}", uri.prefix);
            let lm = meta.last_modified().map(|ts| ts.to_string());
            (
                StorageEntryKind::File,
                rel.to_string(),
                key,
                Some(meta.content_length()),
                lm,
            )
        };

        all_entries.push(StorageEntry {
            uri: format!("{}://{}/{full_key}", uri.scheme, uri.bucket),
            name,
            kind,
            size,
            last_modified,
        });
    }

    // Directories first (sorted alphabetically), then files (sorted alphabetically).
    all_entries.sort_by(|a, b| a.kind.cmp(&b.kind).then_with(|| a.name.cmp(&b.name)));
    all_entries.dedup_by(|a, b| a.kind == b.kind && a.name == b.name);

    let total = all_entries.len();
    let start = offset.min(total);
    let end = start.saturating_add(limit).min(total);
    let has_more_in_slice = end < total;
    let truncated = has_more_in_slice || hit_scan_cap;
    let next_cursor = if has_more_in_slice {
        Some(format_cursor(end))
    } else {
        None
    };

    Ok(StorageListResult {
        uri: uri.canonical_uri.clone(),
        scheme: uri.scheme.clone(),
        entries: all_entries[start..end].to_vec(),
        truncated,
        next_cursor,
    })
}

/// Run `arc storage ls` from a parsed [`StorageLsRequest`].
///
/// On failure, returns the already-scrubbed [`StorageError`] together with the
/// [`SecretScrubber`] built for the call.
pub(crate) fn list_storage(
    req: StorageLsRequest,
) -> std::result::Result<StorageListResult, (StorageError, SecretScrubber)> {
    let early_scrubber = req
        .secrets_input
        .as_ref()
        .map(|input| SecretScrubber::new(input.secret_named_values()))
        .unwrap_or_default();

    #[cfg(not(feature = "opendal"))]
    {
        let _ = req;
        let err = StorageError::new(
            StorageErrorCode::MissingFeature,
            "arc was built without the `opendal` feature; rebuild with `--features opendal` to use `arc storage ls`",
        )
        .scrubbed(&early_scrubber);
        Err((err, early_scrubber))
    }

    #[cfg(feature = "opendal")]
    {
        let fail = |scrubber: SecretScrubber, code: StorageErrorCode, msg: String| {
            let err = StorageError::new(code, msg).scrubbed(&scrubber);
            Err((err, scrubber))
        };

        if req.limit == 0 || req.limit > MAX_LIST_LIMIT {
            return fail(
                early_scrubber,
                StorageErrorCode::StorageError,
                format!(
                    "storage ls: `--limit` must be between 1 and {MAX_LIST_LIMIT}, got {}",
                    req.limit
                ),
            );
        }

        let offset = match req.cursor.as_deref() {
            Some(c) => match parse_cursor(c) {
                Ok(off) => off,
                Err(e) => return Err((e.scrubbed(&early_scrubber), early_scrubber)),
            },
            None => 0,
        };

        let parsed_uri = match parse_storage_uri(&req.uri) {
            Ok(u) => u,
            Err(e) => return Err((e.scrubbed(&early_scrubber), early_scrubber)),
        };

        let dotenv = match req.dir.as_deref() {
            Some(dir) => match crate::manifest::Manifest::load(dir) {
                Ok(manifest) => crate::runner::load_dotenv_files(dir, &manifest.dotenv),
                Err(e) => {
                    return fail(
                        early_scrubber,
                        StorageErrorCode::StorageError,
                        format!(
                            "storage ls: failed to load manifest in {}: {e}",
                            dir.display()
                        ),
                    );
                }
            },
            None => HashMap::new(),
        };

        let credential: Option<OpendalCredential> = match req.credential_json.as_deref() {
            Some(raw_json) => {
                let cred: OpendalCredential = match serde_json::from_str(raw_json) {
                    Ok(c) => c,
                    Err(e) => {
                        return fail(
                            early_scrubber,
                            StorageErrorCode::StorageError,
                            format!("storage ls: invalid `--credential-json`: {e}"),
                        );
                    }
                };
                if cred.kind == OpendalCredentialKind::Http {
                    return fail(
                        early_scrubber,
                        StorageErrorCode::InvalidUri,
                        "storage ls: `credential.type: http` is not supported for object-store listing"
                            .to_string(),
                    );
                }
                if let Err(e) = cred.validate("storage ls") {
                    return fail(
                        early_scrubber,
                        StorageErrorCode::StorageError,
                        e.to_string(),
                    );
                }
                if !cred.scheme_matches(&parsed_uri.scheme) {
                    return fail(
                        early_scrubber,
                        StorageErrorCode::InvalidUri,
                        format!(
                            "storage ls: `credential.type: {}` does not match URI scheme '{}://'",
                            cred.kind.as_str(),
                            parsed_uri.scheme
                        ),
                    );
                }
                Some(cred)
            }
            None => {
                if parsed_uri.scheme == "r2" {
                    return fail(
                        early_scrubber,
                        StorageErrorCode::MissingSecret,
                        "storage ls: `r2://` URIs require `--credential-json` (type `r2`)"
                            .to_string(),
                    );
                }
                if matches!(parsed_uri.scheme.as_str(), "azblob" | "az" | "azure") {
                    return fail(
                        early_scrubber,
                        StorageErrorCode::MissingSecret,
                        format!(
                            "storage ls: `{}://` URIs require `--credential-json` (type `azure`)",
                            parsed_uri.scheme
                        ),
                    );
                }
                None
            }
        };

        let resolver = SecretResolver::new(req.secrets_input.clone(), dotenv.clone());
        let scrubber = build_storage_scrubber(
            credential.as_ref(),
            &resolver,
            req.secrets_input.as_ref(),
            &dotenv,
        );

        if let Some(ref cred) = credential {
            let missing: Vec<String> = cred
                .requirements()
                .into_iter()
                .filter(|r| r.required && resolver.resolve_value(&r.env_var).is_none())
                .map(|r| r.env_var)
                .collect();
            if !missing.is_empty() {
                return fail(
                    scrubber,
                    StorageErrorCode::MissingSecret,
                    format!(
                        "storage ls: missing required secret environment variable(s): {}",
                        missing.join(", ")
                    ),
                );
            }
        }

        let op = match build_operator(
            StoreAddress {
                context: "storage ls",
                scheme: &parsed_uri.scheme,
                authority: &parsed_uri.bucket,
                credential: credential.as_ref(),
            },
            None,
            Some(STORAGE_LS_TIMEOUT),
            |var| {
                resolver
                    .resolve_value(var)
                    .ok_or_else(|| Error::MissingSecrets {
                        missing: vec![var.to_string()],
                    })
            },
            |var| resolver.resolve_value(var),
            |msg| Error::StepExecution {
                step: "storage ls".to_string(),
                source: std::io::Error::other(msg),
            },
        ) {
            Ok(op) => op,
            Err(Error::MissingSecrets { missing }) => {
                return fail(
                    scrubber,
                    StorageErrorCode::MissingSecret,
                    format!(
                        "storage ls: missing required secret environment variable(s): {}",
                        missing.join(", ")
                    ),
                );
            }
            Err(e) => return fail(scrubber, StorageErrorCode::StorageError, e.to_string()),
        };

        list_with_operator(&op, &parsed_uri, req.limit, offset, MAX_SCAN_ENTRIES)
            .map_err(|e| (e.scrubbed(&scrubber), scrubber))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_storage_uri_accepts_supported_schemes_and_normalises_prefix() {
        let cases = [
            ("s3://my-bucket", "s3", "my-bucket", "", "s3://my-bucket/"),
            ("s3://my-bucket/", "s3", "my-bucket", "", "s3://my-bucket/"),
            (
                "s3://my-bucket/exports",
                "s3",
                "my-bucket",
                "exports/",
                "s3://my-bucket/exports/",
            ),
            (
                "s3://my-bucket/exports/2026/",
                "s3",
                "my-bucket",
                "exports/2026/",
                "s3://my-bucket/exports/2026/",
            ),
            ("r2://lake/a", "r2", "lake", "a/", "r2://lake/a/"),
            ("gcs://b/p/", "gcs", "b", "p/", "gcs://b/p/"),
            ("gs://b/p", "gs", "b", "p/", "gs://b/p/"),
            ("azblob://c/p", "azblob", "c", "p/", "azblob://c/p/"),
            ("az://c/", "az", "c", "", "az://c/"),
            ("azure://c/d/e/", "azure", "c", "d/e/", "azure://c/d/e/"),
        ];
        for (input, scheme, bucket, prefix, canonical) in cases {
            let parsed = parse_storage_uri(input).unwrap_or_else(|e| panic!("{input}: {e:?}"));
            assert_eq!(parsed.scheme, scheme, "{input}");
            assert_eq!(parsed.bucket, bucket, "{input}");
            assert_eq!(parsed.prefix, prefix, "{input}");
            assert_eq!(parsed.canonical_uri, canonical, "{input}");
        }
    }

    #[test]
    fn parse_storage_uri_refuses_bad_schemes_traversal_and_inline_creds() {
        let bad = [
            "plain-path",
            "ftp://host/path",
            "http://host/path",
            "https://host/path",
            "S3://bucket/path",
            "s3://",
            "s3:///path",
            "s3://.",
            "s3://..",
            "s3://user:pass@bucket/path",
            "s3://bucket:9000/path",
            "s3://bad bucket/path",
            r"s3://..\x/",
            "s3://%2e%2e/",
            "s3://bucket/path?query=1",
            "s3://bucket/path#frag",
            "s3://bucket//path",
            "s3://bucket/a//b",
            "s3://bucket/a/./b",
            "s3://bucket/a/../b",
            r"s3://bucket/a\b",
            "s3://bucket/..",
            "s3://bucket/a\nb",
            "s3://bucket/a\0b",
        ];
        for input in bad {
            let err = parse_storage_uri(input).expect_err(&format!("must refuse {input:?}"));
            assert_eq!(err.error, StorageErrorCode::InvalidUri, "{input:?}");
        }
    }

    #[test]
    fn cursor_round_trip_and_invalid_cursor_refusal() {
        assert_eq!(format_cursor(0), "v1:0");
        assert_eq!(format_cursor(200), "v1:200");
        assert_eq!(parse_cursor("v1:0").unwrap(), 0);
        assert_eq!(parse_cursor("v1:200").unwrap(), 200);

        for bad in ["", "200", "v1:", "v2:10", "v1:-1", "v1:abc"] {
            let err = parse_cursor(bad).expect_err(&format!("must refuse {bad:?}"));
            assert_eq!(err.error, StorageErrorCode::StorageError, "{bad:?}");
        }
    }

    #[test]
    fn gcs_credential_accepts_hmac_or_oauth_and_refuses_partial_or_mixed() {
        let hmac: OpendalCredential =
            serde_json::from_str(r#"{"type":"gcs","env":{"key_id":"GCS_KEY","secret":"GCS_SEC"}}"#)
                .unwrap();
        hmac.validate("storage ls").unwrap();
        assert!(hmac.is_gcs_hmac());
        let reqs = hmac.requirements();
        assert_eq!(reqs.len(), 2);
        assert!(reqs.iter().all(|r| r.required && r.sensitive));

        let oauth: OpendalCredential =
            serde_json::from_str(r#"{"type":"gcs","env":{"credential":"GCS_SA_JSON"}}"#).unwrap();
        oauth.validate("storage ls").unwrap();
        assert!(!oauth.is_gcs_hmac());

        let partial: OpendalCredential =
            serde_json::from_str(r#"{"type":"gcs","env":{"key_id":"GCS_KEY"}}"#).unwrap();
        assert!(partial.validate("storage ls").is_err());

        let mixed: OpendalCredential = serde_json::from_str(
            r#"{"type":"gcs","env":{"key_id":"GCS_KEY","secret":"GCS_SEC","token":"GCS_TOK"}}"#,
        )
        .unwrap();
        assert!(mixed.validate("storage ls").is_err());

        let empty: OpendalCredential = serde_json::from_str(r#"{"type":"gcs","env":{}}"#).unwrap();
        assert!(empty.validate("storage ls").is_err());
    }

    #[test]
    fn credential_validation_and_scheme_matching_cover_all_kinds() {
        let s3: OpendalCredential = serde_json::from_str(
            r#"{"type":"s3","region":"us-east-1","env":{"key_id":"K","secret":"S","session_token":"T"}}"#,
        )
        .unwrap();
        s3.validate("ctx").unwrap();
        assert!(s3.scheme_matches("s3"));
        assert!(!s3.scheme_matches("r2"));
        assert!(!s3.is_gcs_hmac());
        let s3_reqs = s3.requirements();
        assert_eq!(s3_reqs.len(), 3);
        assert!(
            !s3_reqs
                .iter()
                .find(|r| r.slot == "session_token")
                .unwrap()
                .required
        );
        assert!(
            s3_reqs
                .iter()
                .find(|r| r.slot == "session_token")
                .unwrap()
                .sensitive
        );

        let r2: OpendalCredential = serde_json::from_str(
            r#"{"type":"r2","account_id":"acct1","env":{"key_id":"K","secret":"S","endpoint":"E"}}"#,
        )
        .unwrap();
        r2.validate("ctx").unwrap();
        assert!(r2.scheme_matches("r2"));
        assert!(r2.scheme_matches("s3"));
        assert!(!r2.scheme_matches("gcs"));
        let r2_reqs = r2.requirements();
        assert!(
            !r2_reqs
                .iter()
                .find(|r| r.slot == "endpoint")
                .unwrap()
                .required
        );

        let r2_env_ep: OpendalCredential = serde_json::from_str(
            r#"{"type":"r2","env":{"key_id":"K","secret":"S","endpoint":"E"}}"#,
        )
        .unwrap();
        r2_env_ep.validate("ctx").unwrap();
        assert!(
            r2_env_ep
                .requirements()
                .iter()
                .find(|r| r.slot == "endpoint")
                .unwrap()
                .required
        );

        let r2_env_acct: OpendalCredential = serde_json::from_str(
            r#"{"type":"r2","env":{"key_id":"K","secret":"S","account_id":"A","endpoint":"E"}}"#,
        )
        .unwrap();
        r2_env_acct.validate("ctx").unwrap();
        assert!(
            r2_env_acct
                .requirements()
                .iter()
                .find(|r| r.slot == "account_id")
                .unwrap()
                .required
        );
        assert!(
            !r2_env_acct
                .requirements()
                .iter()
                .find(|r| r.slot == "endpoint")
                .unwrap()
                .required
        );

        let az: OpendalCredential = serde_json::from_str(
            r#"{"type":"azure","account_name":"myacct","env":{"account_key":"AZ_K","endpoint":"AZ_E"}}"#,
        )
        .unwrap();
        az.validate("ctx").unwrap();
        assert!(az.scheme_matches("azblob"));
        assert!(az.scheme_matches("az"));
        assert!(az.scheme_matches("azure"));
        assert!(!az.scheme_matches("s3"));
        assert!(
            !az.requirements()
                .iter()
                .find(|r| r.slot == "endpoint")
                .unwrap()
                .required
        );

        let az_env_acct: OpendalCredential = serde_json::from_str(
            r#"{"type":"azure","env":{"account_name":"AZ_A","sas_token":"AZ_SAS"}}"#,
        )
        .unwrap();
        az_env_acct.validate("ctx").unwrap();
        assert!(
            az_env_acct
                .requirements()
                .iter()
                .find(|r| r.slot == "account_name")
                .unwrap()
                .required
        );

        let gcs: OpendalCredential =
            serde_json::from_str(r#"{"type":"gcs","env":{"token":"T"}}"#).unwrap();
        assert!(gcs.scheme_matches("gcs"));
        assert!(gcs.scheme_matches("gs"));
        assert!(!gcs.scheme_matches("s3"));

        let http: OpendalCredential =
            serde_json::from_str(r#"{"type":"http","env":{"token":"T"}}"#).unwrap();
        http.validate("ctx").unwrap();
        assert!(http.scheme_matches("http"));
        assert!(http.scheme_matches("https"));
        assert!(!http.scheme_matches("s3"));

        let invalid_cases = [
            r#"{"type":"gcs","region":"us-east-1","env":{"token":"T"}}"#,
            r#"{"type":"s3","account_id":"a","env":{"key_id":"K","secret":"S"}}"#,
            r#"{"type":"s3","account_name":"a","env":{"key_id":"K","secret":"S"}}"#,
            r#"{"type":"s3","env":{"key_id":"bad-var","secret":"S"}}"#,
            r#"{"type":"s3","env":{"key_id":"K"}}"#,
            r#"{"type":"r2","env":{"key_id":"K","secret":"S"}}"#,
            r#"{"type":"r2","account_id":"a","env":{"key_id":"K"}}"#,
            r#"{"type":"azure","account_name":"a","env":{}}"#,
            r#"{"type":"http","env":{"username":"U"}}"#,
            r#"{"type":"http","env":{}}"#,
            r#"{"type":"s3","endpoint":"https://u:p@example.com","env":{"key_id":"K","secret":"S"}}"#,
            r#"{"type":"s3","region":"us\reast","env":{"key_id":"K","secret":"S"}}"#,
        ];
        for raw in invalid_cases {
            let cred: OpendalCredential = serde_json::from_str(raw).unwrap();
            assert!(cred.validate("ctx").is_err(), "must reject {raw}");
        }
    }

    #[test]
    fn azure_connection_string_scrubber_extracts_nested_secrets() {
        let conn = "DefaultEndpointsProtocol=https;AccountName=acct12345;AccountKey=secret-azure-key-987654321==;EndpointSuffix=core.windows.net";
        let extracted = extract_azure_connection_string_secrets(conn);
        assert_eq!(extracted, vec!["secret-azure-key-987654321=="]);

        let cred: OpendalCredential =
            serde_json::from_str(r#"{"type":"azure","env":{"connection_string":"AZ_CONN_STR"}}"#)
                .unwrap();
        let mut proc_env = BTreeMap::new();
        proc_env.insert("AZ_CONN_STR".to_string(), conn.to_string());
        let resolver = SecretResolver::with_process_env(proc_env, None, HashMap::new());
        let scrubber = build_storage_scrubber(Some(&cred), &resolver, None, &HashMap::new());

        let scrubbed = scrubber.scrub(&format!(
            "azure rejected key secret-azure-key-987654321== from {conn} for acct12345"
        ));
        assert!(!scrubbed.contains("secret-azure-key-987654321=="));
        assert!(!scrubbed.contains(conn));
        assert!(
            scrubbed.contains("acct12345"),
            "non-secret account name must not be scrubbed: {scrubbed}"
        );
    }

    #[cfg(feature = "opendal")]
    #[test]
    fn list_with_memory_operator_sorts_dirs_first_and_paginates_without_duplicates() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let op = opendal::Operator::new(opendal::services::Memory::default()).unwrap();
        rt.block_on(async {
            op.write("exports/zeta.csv", "12345").await.unwrap();
            op.write("exports/alpha.parquet", "1234567890")
                .await
                .unwrap();
            op.write("exports/2026/jan.csv", "a").await.unwrap();
            op.write("exports/2025/dec.csv", "b").await.unwrap();
            op.write("exports/2025/nested/deep.csv", "c").await.unwrap();
            op.write("other/ignored.csv", "d").await.unwrap();
        });
        drop(rt);

        let uri = parse_storage_uri("s3://mem-bucket/exports/").unwrap();
        let all = list_with_operator(&op, &uri, 200, 0, MAX_SCAN_ENTRIES).unwrap();
        assert_eq!(all.uri, "s3://mem-bucket/exports/");
        assert_eq!(all.scheme, "s3");
        assert!(!all.truncated);
        assert!(all.next_cursor.is_none());

        let names: Vec<&str> = all.entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, vec!["2025/", "2026/", "alpha.parquet", "zeta.csv"]);
        assert_eq!(all.entries[0].kind, StorageEntryKind::Dir);
        assert_eq!(all.entries[0].size, None);
        assert_eq!(all.entries[0].uri, "s3://mem-bucket/exports/2025/");
        assert_eq!(all.entries[2].kind, StorageEntryKind::File);
        assert_eq!(all.entries[2].size, Some(10));

        // Paginate with limit = 2: 2 pages, zero duplicates.
        let p1 = list_with_operator(&op, &uri, 2, 0, MAX_SCAN_ENTRIES).unwrap();
        assert!(p1.truncated);
        assert_eq!(p1.next_cursor.as_deref(), Some("v1:2"));
        assert_eq!(
            p1.entries
                .iter()
                .map(|e| e.name.as_str())
                .collect::<Vec<_>>(),
            vec!["2025/", "2026/"]
        );

        let p2 = list_with_operator(
            &op,
            &uri,
            2,
            parse_cursor("v1:2").unwrap(),
            MAX_SCAN_ENTRIES,
        )
        .unwrap();
        assert!(!p2.truncated);
        assert!(p2.next_cursor.is_none());
        assert_eq!(
            p2.entries
                .iter()
                .map(|e| e.name.as_str())
                .collect::<Vec<_>>(),
            vec!["alpha.parquet", "zeta.csv"]
        );

        // Offset beyond end returns empty cleanly.
        let past = list_with_operator(&op, &uri, 2, 99, MAX_SCAN_ENTRIES).unwrap();
        assert!(past.entries.is_empty());
        assert!(!past.truncated);
        assert!(past.next_cursor.is_none());

        // Scan cap smaller than total entries: earlier page carries next_cursor,
        // final capped page reports truncated = true with next_cursor = None.
        let cap_p1 = list_with_operator(&op, &uri, 2, 0, 3).unwrap();
        assert_eq!(cap_p1.entries.len(), 2);
        assert!(cap_p1.truncated);
        assert_eq!(cap_p1.next_cursor.as_deref(), Some("v1:2"));

        let cap_p2 = list_with_operator(&op, &uri, 2, parse_cursor("v1:2").unwrap(), 3).unwrap();
        assert_eq!(cap_p2.entries.len(), 1);
        assert!(cap_p2.truncated);
        assert!(cap_p2.next_cursor.is_none());
    }

    #[cfg(feature = "opendal")]
    #[test]
    fn classify_opendal_error_maps_not_found_auth_permission_network_and_storage() {
        use opendal::ErrorKind;

        assert_eq!(
            classify_opendal_error(&opendal::Error::new(ErrorKind::NotFound, "NoSuchBucket")),
            StorageErrorCode::NotFound
        );
        assert_eq!(
            classify_opendal_error(&opendal::Error::new(
                ErrorKind::PermissionDenied,
                "SignatureDoesNotMatch"
            )),
            StorageErrorCode::AuthFailed
        );
        assert_eq!(
            classify_opendal_error(&opendal::Error::new(
                ErrorKind::PermissionDenied,
                "AccessDenied"
            )),
            StorageErrorCode::PermissionDenied
        );
        assert_eq!(
            classify_opendal_error(&opendal::Error::new(
                ErrorKind::Unexpected,
                "status: 401 Unauthorized"
            )),
            StorageErrorCode::AuthFailed
        );
        assert_eq!(
            classify_opendal_error(&opendal::Error::new(
                ErrorKind::Unexpected,
                "error sending request: connection refused"
            )),
            StorageErrorCode::NetworkError
        );
        assert_eq!(
            classify_opendal_error(&opendal::Error::new(ErrorKind::Unexpected, "InternalError")),
            StorageErrorCode::StorageError
        );
    }

    #[cfg(feature = "opendal")]
    #[test]
    fn build_operator_gcs_hmac_dispatches_to_s3_interop() {
        let cred: OpendalCredential =
            serde_json::from_str(r#"{"type":"gcs","env":{"key_id":"GCS_K","secret":"GCS_S"}}"#)
                .unwrap();
        let op = build_operator(
            StoreAddress {
                context: "storage ls",
                scheme: "gs",
                authority: "demo-gcs-bucket",
                credential: Some(&cred),
            },
            None,
            None,
            |var| Ok(format!("val-{var}")),
            |_| None,
            |msg| Error::StepExecution {
                step: "storage ls".to_string(),
                source: std::io::Error::other(msg),
            },
        )
        .unwrap();
        assert_eq!(
            op.info().scheme(),
            "s3",
            "GCS HMAC credential must dispatch through OpenDAL S3-interop backend"
        );
    }

    /// The token is in the first request's query, which a `Referer` header would repeat to
    /// whatever host the name node redirects to.
    #[cfg(feature = "opendal")]
    #[test]
    fn a_webhdfs_redirect_does_not_send_the_token_on() {
        use std::io::{BufRead, BufReader, Write};
        use std::net::TcpListener;

        const TOKEN: &str = "delegation-token-0123456789";

        // Answers one request with `response` and returns that request's line and headers.
        fn answer_once(listener: TcpListener, response: String) -> std::thread::JoinHandle<String> {
            std::thread::spawn(move || {
                let (mut stream, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut request = String::new();
                while reader.read_line(&mut request).unwrap() > 2 {}
                stream.write_all(response.as_bytes()).unwrap();
                request
            })
        }

        let data_node = TcpListener::bind("127.0.0.1:0").unwrap();
        let name_node = TcpListener::bind("127.0.0.1:0").unwrap();
        let authority = name_node.local_addr().unwrap().to_string();
        let redirect = format!(
            "HTTP/1.1 307 Temporary Redirect\r\nLocation: http://{}/data\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            data_node.local_addr().unwrap()
        );
        let first = answer_once(name_node, redirect);
        let second = answer_once(
            data_node,
            "HTTP/1.1 200 OK\r\nContent-Length: 5\r\nConnection: close\r\n\r\nbytes".to_string(),
        );

        let cred: OpendalCredential =
            serde_json::from_str(r#"{"type":"webhdfs","env":{"token":"HDFS_TOKEN"}}"#).unwrap();
        let op = build_operator(
            StoreAddress {
                context: "opendal_fetch",
                scheme: "webhdfs",
                authority: &authority,
                credential: Some(&cred),
            },
            None,
            Some(Duration::from_secs(10)),
            |_| Ok(TOKEN.to_string()),
            |_| None,
            |msg| Error::StepExecution {
                step: "opendal_fetch".to_string(),
                source: std::io::Error::other(msg),
            },
        )
        .unwrap();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        // Unwrapped before the joins: a read that never reached a server would hang them.
        let read = rt.block_on(op.read("raw/a.csv")).unwrap();
        assert_eq!(read.to_vec(), b"bytes");

        let first = first.join().unwrap();
        assert!(
            first.contains(TOKEN),
            "the name node is sent the token: {first}"
        );
        let second = second.join().unwrap();
        assert!(second.starts_with("GET /data "), "{second}");
        assert!(
            !second.to_ascii_lowercase().contains("\r\nreferer:"),
            "{second}"
        );
        assert!(!second.contains(TOKEN), "{second}");
    }

    #[test]
    fn storage_error_code_as_str_matches_serde_names() {
        let codes = [
            (StorageErrorCode::MissingFeature, "missing_feature"),
            (StorageErrorCode::InvalidUri, "invalid_uri"),
            (StorageErrorCode::MissingSecret, "missing_secret"),
            (StorageErrorCode::AuthFailed, "auth_failed"),
            (StorageErrorCode::NotFound, "not_found"),
            (StorageErrorCode::PermissionDenied, "permission_denied"),
            (StorageErrorCode::NetworkError, "network_error"),
            (StorageErrorCode::StorageError, "storage_error"),
        ];
        for (code, want) in codes {
            assert_eq!(code.as_str(), want);
            assert_eq!(serde_json::to_value(code).unwrap(), want);
        }
    }

    #[test]
    fn a_store_url_names_a_server_and_never_a_password() {
        for (url, bucket, prefix) in [
            (
                "ftp://files.example/raw/a.csv",
                "files.example",
                "raw/a.csv",
            ),
            ("sftp://10.0.0.1:2222/raw/", "10.0.0.1:2222", "raw/"),
            ("webhdfs://node_1:9870", "node_1:9870", ""),
            ("s3://bucket/raw/2026-", "bucket", "raw/2026-"),
        ] {
            let place = parse_store_url(url).unwrap();
            assert_eq!(
                (place.bucket.as_str(), place.prefix.as_str()),
                (bucket, prefix)
            );
        }
        for url in [
            "ftp://sam:hunter2@files.example/a.csv",
            "ftp://sam:hunter2/a.csv",
            "ftp://files.example:0/a.csv",
            "ftp://files.example:99999/a.csv",
            "sftp://[::1]/a.csv",
            "sftp:///a.csv",
            "ftp://files.example//etc/passwd",
            "ftp://files.example/raw/../a.csv",
            "ftp://files.example/a.csv?x=1",
            "ftp://files.example/a.csv\r\nDELE b.csv",
            "ftp://files.example/a.csv\nDELE b.csv",
            "ftp://files.example/a.csv\0b",
            "FTP://files.example/a.csv",
            "https://files.example/a.csv",
            "files.example/a.csv",
        ] {
            let refused = parse_store_url(url).expect_err(url);
            assert!(!refused.message.contains("hunter2"), "{}", refused.message);
        }
    }

    #[cfg(feature = "opendal")]
    #[test]
    fn ftp_operator_refuses_control_characters_in_login_and_address() {
        let cred: OpendalCredential =
            serde_yaml::from_str("{ type: ftp, env: { username: U, password: P } }").unwrap();
        let open = |authority: &str, user: &str, pass: &str| {
            build_operator(
                StoreAddress {
                    context: "test",
                    scheme: "ftp",
                    authority,
                    credential: Some(&cred),
                },
                None,
                None,
                |var| match var {
                    "U" => Ok(user.to_string()),
                    "P" => Ok(pass.to_string()),
                    other => Err(Error::ManifestValidation(format!("missing {other}"))),
                },
                |_| None,
                Error::ManifestValidation,
            )
        };
        assert!(open("files.example", "alice", "hunter2").is_ok());

        for bad in [
            "alice\r\nDELE a.csv",
            "alice\nDELE a.csv",
            "alice\rDELE a.csv",
            "alice\0",
            "alice\x1b",
            "alice\x7f",
        ] {
            let err = open("files.example", bad, "hunter2")
                .unwrap_err()
                .to_string();
            assert!(err.contains("FTP username"), "{bad:?}: {err}");
            assert!(!err.contains("DELE"), "{bad:?}: {err}");
            assert!(!err.contains("alice"), "{bad:?}: {err}");

            let pass = bad.replace("alice", "hunter2");
            let err = open("files.example", "alice", &pass)
                .unwrap_err()
                .to_string();
            assert!(err.contains("FTP password"), "{pass:?}: {err}");
            assert!(!err.contains("hunter2"), "{pass:?}: {err}");
            assert!(!err.contains("DELE"), "{pass:?}: {err}");
        }

        let err = open("files.example\r\n", "alice", "hunter2")
            .unwrap_err()
            .to_string();
        assert!(err.contains("FTP server address"), "{err}");
    }

    #[test]
    fn server_credentials_take_one_way_to_sign_in() {
        let check = |yaml: &str| {
            serde_yaml::from_str::<OpendalCredential>(yaml)
                .unwrap()
                .validate("test")
        };
        let host_key = format!("SHA256:{}", "a".repeat(43));
        for good in [
            "{ type: ftp, env: { username: U, password: P } }".to_string(),
            "{ type: sftp, env: { username: U, password: P } }".to_string(),
            "{ type: sftp, env: { username: U, private_key: K, passphrase: P } }".to_string(),
            format!(
                "{{ type: sftp, host_key: \"{host_key}\", env: {{ username: U, private_key_path: K }} }}"
            ),
            "{ type: webhdfs, env: { username: U } }".to_string(),
            "{ type: webhdfs, env: { token: T } }".to_string(),
        ] {
            check(&good).unwrap_or_else(|e| panic!("{good}: {e}"));
        }
        for bad in [
            "{ type: ftp, env: { username: U } }",
            "{ type: ftp, endpoint: \"https://x.example\", env: { username: U, password: P } }",
            "{ type: ftp, host_key: \"SHA256:a\", env: { username: U, password: P } }",
            "{ type: sftp, env: { username: U } }",
            "{ type: sftp, env: { password: P } }",
            "{ type: sftp, env: { username: U, password: P, private_key: K } }",
            "{ type: sftp, env: { username: U, password: P, passphrase: Q } }",
            "{ type: sftp, host_key: \"MD5:a\", env: { username: U, password: P } }",
            "{ type: webhdfs, env: {} }",
            "{ type: webhdfs, env: { username: U, token: T } }",
        ] {
            assert!(check(bad).is_err(), "{bad}");
        }
    }

    #[cfg(feature = "opendal")]
    #[test]
    fn http_operator_follows_redirects_only_when_uncredentialed() {
        use std::io::{BufRead, BufReader, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            for mut stream in listener.incoming().flatten() {
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut head = String::new();
                while reader.read_line(&mut head).is_ok_and(|n| n > 2) {}
                let reply = if head.starts_with("GET /start ") {
                    "HTTP/1.1 302 Found\r\nLocation: /target\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                } else if head.starts_with("GET /target ") {
                    "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok"
                } else {
                    "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                };
                let _ = stream.write_all(reply.as_bytes());
            }
        });
        let _ = &server;

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let authority = addr.to_string();

        // Uncredentialed HTTP operator follows the redirect.
        let uncred = {
            let _guard = rt.enter();
            build_operator(
                StoreAddress {
                    context: "test",
                    scheme: "http",
                    authority: &authority,
                    credential: None,
                },
                None,
                Some(Duration::from_secs(5)),
                |_| Err(Error::ManifestValidation("unexpected".into())),
                |_| None,
                Error::ManifestValidation,
            )
            .unwrap()
        };
        let bytes = rt.block_on(uncred.read("start")).unwrap().to_bytes();
        assert_eq!(&bytes[..], b"ok");

        // Credentialed HTTP operator refuses the redirect.
        let cred = {
            let _guard = rt.enter();
            build_operator(
                StoreAddress {
                    context: "test",
                    scheme: "http",
                    authority: &authority,
                    credential: None,
                },
                Some(HttpOperatorOptions {
                    headers: vec![("Authorization".into(), "Bearer secret".into())],
                    credentialed: true,
                }),
                Some(Duration::from_secs(5)),
                |_| Err(Error::ManifestValidation("unexpected".into())),
                |_| None,
                Error::ManifestValidation,
            )
            .unwrap()
        };
        assert!(
            rt.block_on(cred.read("start")).is_err(),
            "credentialed HTTP operator must refuse redirects"
        );
    }

    #[cfg(feature = "opendal")]
    #[test]
    fn range_checked_transport_refuses_200_on_ranged_get_and_allows_matching_206() {
        use std::io::{BufRead, BufReader, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            for mut stream in listener.incoming().flatten() {
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut head = String::new();
                while reader.read_line(&mut head).is_ok_and(|n| n > 2) {}
                let reply = if head.starts_with("HEAD ") {
                    "HTTP/1.1 200 OK\r\nContent-Length: 10\r\nConnection: close\r\n\r\n"
                } else if head.starts_with("GET /ignores ") {
                    "HTTP/1.1 200 OK\r\nContent-Length: 10\r\nConnection: close\r\n\r\nabcdefghij"
                } else if head.starts_with("GET /partial ") {
                    "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 5-9/10\r\nContent-Length: 5\r\nConnection: close\r\n\r\nfghij"
                } else {
                    "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                };
                let _ = stream.write_all(reply.as_bytes());
            }
        });
        let _ = &server;

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let authority = addr.to_string();
        let op = {
            let _guard = rt.enter();
            build_operator(
                StoreAddress {
                    context: "test",
                    scheme: "http",
                    authority: &authority,
                    credential: None,
                },
                None,
                Some(Duration::from_secs(5)),
                |_| Err(Error::ManifestValidation("unexpected".into())),
                |_| None,
                Error::ManifestValidation,
            )
            .unwrap()
        };

        // Full read without Range succeeds with 200 OK.
        let full = rt.block_on(op.read("ignores")).unwrap().to_bytes();
        assert_eq!(&full[..], b"abcdefghij");

        // Ranged read answered with 200 OK is refused permanently.
        let err = rt
            .block_on(async { op.read_with("ignores").range(5..).await })
            .expect_err("ranged GET answered 200 must fail");
        assert!(!err.is_temporary(), "{err}");
        assert!(err.to_string().contains("200 OK"), "{err}");

        // Ranged read answered with matching 206 Content-Range succeeds.
        let part = rt
            .block_on(async { op.read_with("partial").range(5..).await })
            .unwrap()
            .to_bytes();
        assert_eq!(&part[..], b"fghij");

        // Non-GET (HEAD) with a Range header is not refused on 200 OK.
        let transport = RangeCheckedTransport(
            opendal_http_transport_reqwest::ReqwestTransport::new(reqwest::Client::new()),
        );
        let head_req = http::Request::head(format!("http://{authority}/ignores"))
            .header(http::header::RANGE, "bytes=5-")
            .body(opendal::Buffer::new())
            .unwrap();
        let resp = rt
            .block_on(opendal::HttpTransport::fetch(&transport, head_req))
            .unwrap();
        assert_eq!(resp.status(), http::StatusCode::OK);
    }

    #[cfg(feature = "opendal")]
    #[test]
    fn check_ranged_response_refuses_200_and_mismatched_206_and_allows_matching_206() {
        use http::{HeaderMap, HeaderValue, StatusCode, header};

        assert_eq!(parse_range_bounds("bytes=5-"), Some((5, None)));
        assert_eq!(parse_range_bounds("bytes=5-5"), Some((5, Some(5))));
        assert_eq!(parse_range_bounds("bytes=5-9"), Some((5, Some(9))));
        assert_eq!(parse_range_bounds("BYTES=0-99"), Some((0, Some(99))));
        assert_eq!(parse_range_bounds("bytes"), None);
        assert_eq!(parse_range_bounds("bytes=5"), None);
        assert_eq!(parse_range_bounds("bytes=9-5"), None);
        assert_eq!(parse_range_bounds("bytes=0-bad"), None);
        assert_eq!(parse_range_bounds("bytes=-10"), None);
        assert_eq!(parse_range_bounds("bytes=0-1, 4-5"), None);
        assert_eq!(parse_range_bounds("bytes=+5-"), None);
        assert_eq!(parse_range_bounds("items=0-5"), None);

        assert_eq!(parse_content_range_bounds("bytes 5-9/10"), Some((5, 9)));
        assert_eq!(parse_content_range_bounds("bytes 5-9/*"), Some((5, 9)));
        assert_eq!(parse_content_range_bounds("BYTES 0-0/1"), Some((0, 0)));
        assert_eq!(parse_content_range_bounds("bytes5-9/10"), None);
        assert_eq!(parse_content_range_bounds("bytes 5-9"), None);
        assert_eq!(parse_content_range_bounds("bytes */10"), None);
        assert_eq!(parse_content_range_bounds("bytes 5-4/10"), None);
        assert_eq!(parse_content_range_bounds("bytes 0-bad/10"), None);
        assert_eq!(parse_content_range_bounds("bytes 0-0/bad"), None);
        assert_eq!(parse_content_range_bounds("bytes 5-10/10"), None);
        assert_eq!(parse_content_range_bounds("bytes 5-11/10"), None);
        assert_eq!(parse_content_range_bounds("bytes +5-9/10"), None);
        assert_eq!(parse_content_range_bounds("items 5-9/10"), None);

        let asked = HeaderValue::from_static("bytes=5-");
        let empty = HeaderMap::new();

        // 200 OK to any ranged GET is refused permanently (not retried by RetryLayer).
        let err = check_ranged_response(&asked, StatusCode::OK, &empty).unwrap_err();
        assert!(!err.is_temporary(), "200 refusal must be permanent: {err}");
        assert!(err.to_string().contains("bytes=5-"), "{err}");
        let suffix = HeaderValue::from_static("bytes=-10");
        let err = check_ranged_response(&suffix, StatusCode::OK, &empty).unwrap_err();
        assert!(!err.is_temporary(), "suffix 200 refusal must be permanent");

        // 206 with matching Content-Range is accepted (exact or clamped end on a bounded range).
        for cr in ["bytes 5-9/10", "bytes 5-9/*", "BYTES 5-5/6"] {
            let mut h = HeaderMap::new();
            h.insert(header::CONTENT_RANGE, HeaderValue::from_static(cr));
            check_ranged_response(&asked, StatusCode::PARTIAL_CONTENT, &h)
                .unwrap_or_else(|e| panic!("{cr}: {e}"));
        }
        let bounded = HeaderValue::from_static("bytes=5-9");
        let mut h = HeaderMap::new();
        for cr in ["bytes 5-9/10", "bytes 5-7/8"] {
            h.insert(header::CONTENT_RANGE, HeaderValue::from_static(cr));
            check_ranged_response(&bounded, StatusCode::PARTIAL_CONTENT, &h).unwrap();
        }
        h.insert(
            header::CONTENT_RANGE,
            HeaderValue::from_static("bytes 5-12/20"),
        );
        let err = check_ranged_response(&bounded, StatusCode::PARTIAL_CONTENT, &h).unwrap_err();
        assert!(
            !err.is_temporary(),
            "oversized 206 must be permanent: {err}"
        );
        assert!(err.to_string().contains("bytes 5-12/20"), "{err}");

        // 206 with wrong start, malformed header, or missing Content-Range is refused permanently.
        for cr in [
            None,
            Some("bytes 0-9/10"),
            Some("bytes 6-9/10"),
            Some("bytes */10"),
            Some("not-a-range"),
        ] {
            let mut h = HeaderMap::new();
            if let Some(val) = cr {
                h.insert(header::CONTENT_RANGE, HeaderValue::from_static(val));
            }
            let err = check_ranged_response(&asked, StatusCode::PARTIAL_CONTENT, &h).unwrap_err();
            assert!(!err.is_temporary(), "{cr:?}: must be permanent: {err}");
            assert!(err.to_string().contains("bytes=5-"), "{err}");
            if let Some(val) = cr {
                assert!(err.to_string().contains(val), "{err}");
            }
        }

        // Non-200/206 statuses pass through to OpenDAL's own error parser.
        for status in [
            StatusCode::NOT_FOUND,
            StatusCode::RANGE_NOT_SATISFIABLE,
            StatusCode::SERVICE_UNAVAILABLE,
        ] {
            check_ranged_response(&asked, status, &empty).unwrap();
        }
    }
}
