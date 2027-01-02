//! Local secrets management: manifest service secret declarations, secret discovery,
//! and pure DuckDB `CREATE TEMP SECRET` prelude generation.
//!
//! This module is deliberately vault-agnostic: it holds zero OS keychain dependencies
//! and zero `clap` types. Manifests declare only logical environment-variable names and
//! non-secret service metadata; secret values stay outside `arcform.yaml`.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::io::Read;
use std::path::Path;

use base64::Engine as _;
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};

use crate::contract::is_secret_key;
use crate::error::{Error, Result};
use crate::manifest::{Manifest, Step};

/// Supported top-level `secrets:` service types for DuckDB `CREATE TEMP SECRET`
/// prelude generation.
///
/// Core-backed types (`s3`, `r2`, `gcs`, `http`, `huggingface`, `bearer` -> `httpfs`;
/// `azure` -> `azure`) use DuckDB core extensions. [`ServiceSecretType::Ai`] maps to
/// the community `ai` extension, which is checked against `src/vetted_extensions.json`
/// before a run and refused while unvetted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ServiceSecretType {
    /// DuckDB community `ai` extension (`TYPE duckdb_ai`). Subject to the vetted-extension
    /// guard before a run (refused while `ai` is not on the vetted list).
    Ai,
    S3,
    R2,
    Gcs,
    Azure,
    Http,
    Huggingface,
    Bearer,
}

/// One top-level `secrets:<name>` declaration in `arcform.yaml`.
///
/// Holds only non-secret service metadata (`type`, `scope`, `provider`, `region`,
/// `endpoint`, `account_id`, allowlisted non-secret `options`) and logical
/// environment-variable names under `env:`. Unknown fields are refused so inline
/// secret keys such as `api_key:` or `password:` fail at manifest load.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServiceSecret {
    /// Service credential type mapped to a DuckDB secret type and extension.
    #[serde(rename = "type")]
    pub r#type: ServiceSecretType,
    /// Optional URL or path prefix scope passed to DuckDB `SCOPE`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
    /// Non-secret provider qualifier (for example `openai` or `anthropic` for `ai`,
    /// or `config` / `service_principal` / `access_token` where supported).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    /// Non-secret region for `s3`, `r2`, or `gcs`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub region: Option<String>,
    /// Non-secret endpoint or base URL for `s3`, `r2`, `gcs`, `ai`, or `azure`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub endpoint: Option<String>,
    /// Non-secret Cloudflare R2 account identifier (may alternatively come from `env.account_id`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_id: Option<String>,
    /// Allowlisted non-secret per-type DuckDB secret options. Keys matching
    /// secret-looking names are always refused.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub options: BTreeMap<String, String>,
    /// Logical credential slot -> environment-variable name (`[A-Za-z_][A-Za-z0-9_]*`).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
}

/// One environment-variable requirement reported by an operator or service secret.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SecretRequirement {
    /// Logical environment-variable name declared in `with:` or `secrets:`.
    pub env_var: String,
    /// Logical slot label (for example `"token"`, `"key_id"`, `"encryption_key"`, `"endpoint"`).
    pub slot: String,
    /// Optional grouping key when one declaration requests several related slots
    /// (for example `"s3_r2"`, `"ai"`, `"oauth2_client_credentials"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group_kind: Option<String>,
    /// False for slots that have a clean fallback or optional feature (such as optional
    /// `session_token`, `notify:`, or publish-optional writers).
    pub required: bool,
    /// True for actual secrets (keys, tokens, passwords, connection strings, webhook URLs)
    /// that must be scrubbed; false for non-secret env-indirected config (`region`,
    /// `endpoint`, `account_id`, `account_name`, `username`, `tenant_id`, `client_id`).
    pub sensitive: bool,
}

/// One place in a manifest that consumes a declared environment variable.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SecretConsumer {
    /// Step name, hook label (`hooks.on_exit`), service secret (`secrets.<name>`), or `"notify"`.
    pub step_name: String,
    /// Consumer category (`"step"`, `"operator"`, `"hook"`, `"service_secret"`, `"notify"`).
    pub kind: String,
    /// Logical slot label within that consumer.
    pub slot: String,
    /// Optional grouping hint for multi-slot credential pickers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group_hint: Option<String>,
}

/// One deduplicated environment variable discovered across a manifest by [`required_secrets`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeclaredSecret {
    /// Environment-variable name.
    pub env_var: String,
    /// True if any consumer requires this variable.
    pub required: bool,
    /// True if any consumer marks this variable as sensitive.
    pub sensitive: bool,
    /// Every manifest consumer referencing this variable, in first-seen order.
    pub consumers: Vec<SecretConsumer>,
}

/// Where a secret's resolved value came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SecretSourceKind {
    /// Calling process's environment (`std::env::var`).
    ProcessEnv,
    /// Explicit JSON object piped on stdin (`arc run --secrets-stdin`).
    SecretsStdin,
    /// Explicit permissions-checked file (`arc run --secrets-file <path>`).
    SecretsFile,
    /// One of the manifest's `dotenv:` files.
    Dotenv,
}

/// One DuckDB extension required by one or more top-level `secrets:` declarations.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RequiredSecretExtension {
    /// DuckDB extension name (`"httpfs"`, `"azure"`, `"ai"`).
    pub name: String,
    /// Extension repository (`"core"` or `"community"`).
    pub repository: String,
    /// Top-level `secrets:` names that require this extension, in first-seen order.
    pub secrets: Vec<String>,
}

/// Options controlling SQL emitted by [`build_secret_prelude`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SecretPreludeOptions {
    /// Emit `INSTALL <ext> [FROM community];` statements in `install_statements` for
    /// required extensions not present in `statically_linked`.
    pub include_install: bool,
    /// Names of DuckDB extensions already statically linked into the engine
    /// (`install_mode = 'STATICALLY_LINKED'`), for which `INSTALL` is omitted.
    pub statically_linked: BTreeSet<String>,
}

/// Generated DuckDB secret prelude statements and metadata returned by [`build_secret_prelude`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SecretPrelude {
    /// `INSTALL <ext> [FROM community];` statements (empty when `include_install` is false
    /// or every required extension is statically linked).
    pub install_statements: Vec<String>,
    /// `LOAD <ext>;` statements placed immediately before the `CREATE TEMP SECRET`
    /// statements that depend on each extension.
    pub secret_statements: Vec<String>,
    /// Extensions required by the requested secrets, for extension-guard and edition checks.
    pub required_extensions: Vec<RequiredSecretExtension>,
    /// Resolved `sensitive: true` values embedded in the prelude (for central scrubbing).
    /// Non-secret env-indirected config (`region`, `endpoint`, `account_id`, etc.) is excluded.
    pub secret_values: Vec<String>,
    /// Required environment-variable names that `lookup` returned as absent or empty.
    pub missing: Vec<String>,
}

/// Central metadata descriptor for each [`ServiceSecretType`].
struct ServiceSecretDescriptor {
    extension_name: &'static str,
    extension_repo: &'static str,
    allowed_slots: &'static [SlotSpec],
    allowed_options: &'static [&'static str],
    allowed_providers: &'static [&'static str],
    allows_region: bool,
    allows_endpoint: bool,
    allows_account_id: bool,
}

struct SlotSpec {
    name: &'static str,
    sensitive: bool,
}

const AI_SLOTS: &[SlotSpec] = &[SlotSpec {
    name: "api_key",
    sensitive: true,
}];

const S3_SLOTS: &[SlotSpec] = &[
    SlotSpec {
        name: "key_id",
        sensitive: true,
    },
    SlotSpec {
        name: "secret",
        sensitive: true,
    },
    SlotSpec {
        name: "session_token",
        sensitive: true,
    },
    SlotSpec {
        name: "region",
        sensitive: false,
    },
    SlotSpec {
        name: "endpoint",
        sensitive: false,
    },
];

const R2_SLOTS: &[SlotSpec] = &[
    SlotSpec {
        name: "key_id",
        sensitive: true,
    },
    SlotSpec {
        name: "secret",
        sensitive: true,
    },
    SlotSpec {
        name: "account_id",
        sensitive: false,
    },
    SlotSpec {
        name: "session_token",
        sensitive: true,
    },
    SlotSpec {
        name: "region",
        sensitive: false,
    },
    SlotSpec {
        name: "endpoint",
        sensitive: false,
    },
];

const GCS_SLOTS: &[SlotSpec] = &[
    SlotSpec {
        name: "key_id",
        sensitive: true,
    },
    SlotSpec {
        name: "secret",
        sensitive: true,
    },
    SlotSpec {
        name: "region",
        sensitive: false,
    },
    SlotSpec {
        name: "endpoint",
        sensitive: false,
    },
];

const AZURE_SLOTS: &[SlotSpec] = &[
    SlotSpec {
        name: "connection_string",
        sensitive: true,
    },
    SlotSpec {
        name: "account_name",
        sensitive: false,
    },
    SlotSpec {
        name: "account_key",
        sensitive: true,
    },
    SlotSpec {
        name: "bearer_token",
        sensitive: true,
    },
    SlotSpec {
        name: "tenant_id",
        sensitive: false,
    },
    SlotSpec {
        name: "client_id",
        sensitive: false,
    },
    SlotSpec {
        name: "client_secret",
        sensitive: true,
    },
    SlotSpec {
        name: "endpoint",
        sensitive: false,
    },
];

const HTTP_SLOTS: &[SlotSpec] = &[
    SlotSpec {
        name: "bearer_token",
        sensitive: true,
    },
    SlotSpec {
        name: "username",
        sensitive: false,
    },
    SlotSpec {
        name: "password",
        sensitive: true,
    },
    SlotSpec {
        name: "header_value",
        sensitive: true,
    },
];

const TOKEN_SLOTS: &[SlotSpec] = &[SlotSpec {
    name: "token",
    sensitive: true,
}];

impl ServiceSecretType {
    fn descriptor(self) -> &'static ServiceSecretDescriptor {
        const AI: ServiceSecretDescriptor = ServiceSecretDescriptor {
            extension_name: "ai",
            extension_repo: "community",
            allowed_slots: AI_SLOTS,
            allowed_options: &["model"],
            allowed_providers: &[],
            allows_region: false,
            allows_endpoint: true,
            allows_account_id: false,
        };
        const S3: ServiceSecretDescriptor = ServiceSecretDescriptor {
            extension_name: "httpfs",
            extension_repo: "core",
            allowed_slots: S3_SLOTS,
            allowed_options: &["url_style", "use_ssl", "url_compatibility_mode"],
            allowed_providers: &["config"],
            allows_region: true,
            allows_endpoint: true,
            allows_account_id: false,
        };
        const R2: ServiceSecretDescriptor = ServiceSecretDescriptor {
            extension_name: "httpfs",
            extension_repo: "core",
            allowed_slots: R2_SLOTS,
            allowed_options: &["url_style", "use_ssl", "url_compatibility_mode"],
            allowed_providers: &["config"],
            allows_region: true,
            allows_endpoint: true,
            allows_account_id: true,
        };
        const GCS: ServiceSecretDescriptor = ServiceSecretDescriptor {
            extension_name: "httpfs",
            extension_repo: "core",
            allowed_slots: GCS_SLOTS,
            allowed_options: &["url_style", "use_ssl"],
            allowed_providers: &["config"],
            allows_region: true,
            allows_endpoint: true,
            allows_account_id: false,
        };
        const AZURE: ServiceSecretDescriptor = ServiceSecretDescriptor {
            extension_name: "azure",
            extension_repo: "core",
            allowed_slots: AZURE_SLOTS,
            allowed_options: &["account_name", "endpoint_suffix", "http_proxy"],
            allowed_providers: &["config", "service_principal", "access_token"],
            allows_region: false,
            allows_endpoint: true,
            allows_account_id: false,
        };
        const HTTP: ServiceSecretDescriptor = ServiceSecretDescriptor {
            extension_name: "httpfs",
            extension_repo: "core",
            allowed_slots: HTTP_SLOTS,
            allowed_options: &["header_name", "http_proxy"],
            allowed_providers: &["config"],
            allows_region: false,
            allows_endpoint: false,
            allows_account_id: false,
        };
        const HUGGINGFACE: ServiceSecretDescriptor = ServiceSecretDescriptor {
            extension_name: "httpfs",
            extension_repo: "core",
            allowed_slots: TOKEN_SLOTS,
            allowed_options: &[],
            allowed_providers: &["config"],
            allows_region: false,
            allows_endpoint: false,
            allows_account_id: false,
        };
        const BEARER: ServiceSecretDescriptor = ServiceSecretDescriptor {
            extension_name: "httpfs",
            extension_repo: "core",
            allowed_slots: TOKEN_SLOTS,
            allowed_options: &["http_proxy"],
            allowed_providers: &["config"],
            allows_region: false,
            allows_endpoint: false,
            allows_account_id: false,
        };
        match self {
            ServiceSecretType::Ai => &AI,
            ServiceSecretType::S3 => &S3,
            ServiceSecretType::R2 => &R2,
            ServiceSecretType::Gcs => &GCS,
            ServiceSecretType::Azure => &AZURE,
            ServiceSecretType::Http => &HTTP,
            ServiceSecretType::Huggingface => &HUGGINGFACE,
            ServiceSecretType::Bearer => &BEARER,
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            ServiceSecretType::Ai => "ai",
            ServiceSecretType::S3 => "s3",
            ServiceSecretType::R2 => "r2",
            ServiceSecretType::Gcs => "gcs",
            ServiceSecretType::Azure => "azure",
            ServiceSecretType::Http => "http",
            ServiceSecretType::Huggingface => "huggingface",
            ServiceSecretType::Bearer => "bearer",
        }
    }

    fn slot_spec(self, slot: &str) -> Option<&'static SlotSpec> {
        self.descriptor()
            .allowed_slots
            .iter()
            .find(|s| s.name == slot)
    }
}

impl ServiceSecret {
    fn group_hint(&self) -> &'static str {
        match self.r#type {
            ServiceSecretType::Ai => "ai",
            ServiceSecretType::S3 | ServiceSecretType::R2 => "s3_r2",
            ServiceSecretType::Gcs => "gcs",
            ServiceSecretType::Azure => "azure",
            ServiceSecretType::Http => {
                if self.env.contains_key("username") || self.env.contains_key("password") {
                    "http_basic"
                } else {
                    "single"
                }
            }
            ServiceSecretType::Huggingface | ServiceSecretType::Bearer => "single",
        }
    }

    /// Whether a declared `env:` slot is required for this secret to materialise cleanly.
    fn slot_is_required(&self, slot: &str) -> bool {
        match self.r#type {
            ServiceSecretType::Ai => slot == "api_key",
            ServiceSecretType::S3 | ServiceSecretType::Gcs => {
                matches!(slot, "key_id" | "secret")
            }
            ServiceSecretType::R2 => match slot {
                "key_id" | "secret" => true,
                "account_id" => self.account_id.is_none(),
                _ => false,
            },
            ServiceSecretType::Azure => match slot {
                "connection_string" | "account_key" | "bearer_token" | "tenant_id"
                | "client_id" | "client_secret" => true,
                "account_name" => {
                    self.env.contains_key("account_key")
                        && !self.options.contains_key("account_name")
                }
                _ => false,
            },
            ServiceSecretType::Http => {
                matches!(
                    slot,
                    "bearer_token" | "username" | "password" | "header_value"
                )
            }
            ServiceSecretType::Huggingface | ServiceSecretType::Bearer => slot == "token",
        }
    }

    /// The `env:` slots declared on this secret, annotated with sensitivity and requirement.
    fn slot_requirements(&self) -> Vec<SecretRequirement> {
        let group = Some(self.group_hint().to_string());
        self.env
            .iter()
            .map(|(slot, env_var)| {
                let sensitive = self
                    .r#type
                    .slot_spec(slot)
                    .map(|s| s.sensitive)
                    .unwrap_or_else(|| is_secret_key(slot));
                SecretRequirement {
                    env_var: env_var.clone(),
                    slot: slot.clone(),
                    group_kind: group.clone(),
                    required: self.slot_is_required(slot),
                    sensitive,
                }
            })
            .collect()
    }
}

/// Whether `name` is a valid logical environment-variable name (`[A-Za-z_][A-Za-z0-9_]*`).
pub(crate) fn is_env_var_name(name: &str) -> bool {
    let mut chars = name.chars();
    chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Whether `name` is a valid top-level `secrets:` key (`[a-z][a-z0-9_]*`, not starting
/// with `__arc_`).
pub(crate) fn is_secret_name(name: &str) -> bool {
    if name.starts_with("__arc_") {
        return false;
    }
    let mut chars = name.chars();
    chars.next().is_some_and(|c| c.is_ascii_lowercase())
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
}

/// Whether `provider` is a valid lower-case AI provider identifier (`[a-z][a-z0-9_-]*`).
fn is_ai_provider_name(name: &str) -> bool {
    let mut chars = name.chars();
    chars.next().is_some_and(|c| c.is_ascii_lowercase())
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-')
}

/// Whether `name` is a valid HTTP header name token (RFC 9110 tchar subset).
pub(crate) fn is_http_header_name(name: &str) -> bool {
    !name.is_empty()
        && name.bytes().all(|b| {
            b.is_ascii_alphanumeric()
                || matches!(
                    b,
                    b'!' | b'#'
                        | b'$'
                        | b'%'
                        | b'&'
                        | b'\''
                        | b'*'
                        | b'+'
                        | b'-'
                        | b'.'
                        | b'^'
                        | b'_'
                        | b'`'
                        | b'|'
                        | b'~'
                )
        })
}

fn check_non_secret_field(context: &str, field: &str, value: &str) -> Result<()> {
    if value.trim().is_empty() {
        return Err(Error::ManifestValidation(format!(
            "{context}.{field} cannot be empty"
        )));
    }
    if value.bytes().any(|b| b == 0 || b == b'\r' || b == b'\n') {
        return Err(Error::ManifestValidation(format!(
            "{context}.{field} cannot contain control characters"
        )));
    }
    if crate::connection::holds_inline_secret(value) {
        // Never echo `value`: it may carry inline credentials or tokens.
        return Err(Error::ManifestValidation(format!(
            "{context}.{field} appears to carry inline credentials; secret values stay out of \
             arcform.yaml — declare environment variables under env: instead"
        )));
    }
    Ok(())
}

/// Validate one top-level `secrets:<name>` declaration.
///
/// Refusal messages never echo rejected `env:` values or secret-keyed option values.
pub(crate) fn validate_service_secret(name: &str, secret: &ServiceSecret) -> Result<()> {
    if name.starts_with("__arc_") {
        return Err(Error::ManifestValidation(format!(
            "secrets.{name}: secret names starting with '__arc_' are reserved"
        )));
    }
    if !is_secret_name(name) {
        return Err(Error::ManifestValidation(
            "secrets: top-level secret name must match [a-z][a-z0-9_]* and must not start with '__arc_'"
                .to_string(),
        ));
    }

    let ctx = format!("secrets.{name}");
    let desc = secret.r#type.descriptor();

    if let Some(ref scope) = secret.scope {
        check_non_secret_field(&ctx, "scope", scope)?;
    }
    if let Some(ref region) = secret.region {
        if !desc.allows_region {
            return Err(Error::ManifestValidation(format!(
                "{ctx}.region is not supported for secret type '{}'",
                secret.r#type.as_str()
            )));
        }
        check_non_secret_field(&ctx, "region", region)?;
    }
    if let Some(ref endpoint) = secret.endpoint {
        if !desc.allows_endpoint {
            return Err(Error::ManifestValidation(format!(
                "{ctx}.endpoint is not supported for secret type '{}'",
                secret.r#type.as_str()
            )));
        }
        check_non_secret_field(&ctx, "endpoint", endpoint)?;
    }
    if let Some(ref account_id) = secret.account_id {
        if !desc.allows_account_id {
            return Err(Error::ManifestValidation(format!(
                "{ctx}.account_id is only supported for secret type 'r2'"
            )));
        }
        check_non_secret_field(&ctx, "account_id", account_id)?;
    }

    if let Some(ref provider) = secret.provider {
        check_non_secret_field(&ctx, "provider", provider)?;
        if secret.r#type == ServiceSecretType::Ai {
            if !is_ai_provider_name(provider) {
                return Err(Error::ManifestValidation(format!(
                    "{ctx}.provider must match [a-z][a-z0-9_-]* (for example 'openai' or 'anthropic')"
                )));
            }
        } else if !desc.allowed_providers.contains(&provider.as_str()) {
            return Err(Error::ManifestValidation(format!(
                "{ctx}.provider '{}' is not supported for secret type '{}' (expected one of: {})",
                provider,
                secret.r#type.as_str(),
                desc.allowed_providers.join(", ")
            )));
        }
    } else if secret.r#type == ServiceSecretType::Ai {
        return Err(Error::ManifestValidation(format!(
            "{ctx}.provider is required for secret type 'ai' (for example 'openai' or 'anthropic')"
        )));
    }

    for (key, value) in &secret.options {
        if is_secret_key(key) {
            return Err(Error::ManifestValidation(format!(
                "{ctx}.options.{key}: secret-looking keys cannot appear in options:; declare an environment variable under env: instead"
            )));
        }
        if !desc.allowed_options.contains(&key.as_str()) {
            let allowed = if desc.allowed_options.is_empty() {
                "none".to_string()
            } else {
                desc.allowed_options.join(", ")
            };
            return Err(Error::ManifestValidation(format!(
                "{ctx}.options.{key} is not an allowed option for secret type '{}' (allowed: {allowed})",
                secret.r#type.as_str()
            )));
        }
        check_non_secret_field(&ctx, &format!("options.{key}"), value)?;
        match key.as_str() {
            "use_ssl" | "url_compatibility_mode" => {
                if value != "true" && value != "false" {
                    return Err(Error::ManifestValidation(format!(
                        "{ctx}.options.{key} must be 'true' or 'false'"
                    )));
                }
            }
            "url_style" => {
                if value != "vhost" && value != "path" {
                    return Err(Error::ManifestValidation(format!(
                        "{ctx}.options.url_style must be 'vhost' or 'path'"
                    )));
                }
            }
            "header_name" if !is_http_header_name(value) => {
                return Err(Error::ManifestValidation(format!(
                    "{ctx}.options.header_name must be a valid HTTP header name"
                )));
            }
            _ => {}
        }
    }

    for (slot, env_var) in &secret.env {
        if secret.r#type.slot_spec(slot).is_none() {
            let allowed: Vec<&str> = desc.allowed_slots.iter().map(|s| s.name).collect();
            return Err(Error::ManifestValidation(format!(
                "{ctx}.env.{slot} is not a valid slot for secret type '{}' (allowed: {})",
                secret.r#type.as_str(),
                allowed.join(", ")
            )));
        }
        if !is_env_var_name(env_var) {
            // Never echo `env_var`: it may be a pasted secret value or URL.
            return Err(Error::ManifestValidation(format!(
                "{ctx}.env.{slot} must name an environment variable matching [A-Za-z_][A-Za-z0-9_]*, \
                 not a literal value: secret values stay out of arcform.yaml"
            )));
        }
    }

    match secret.r#type {
        ServiceSecretType::Ai => {
            if !secret.env.contains_key("api_key") {
                return Err(Error::ManifestValidation(format!(
                    "{ctx}.env.api_key is required for secret type 'ai'"
                )));
            }
        }
        ServiceSecretType::S3 | ServiceSecretType::Gcs => {
            for req in ["key_id", "secret"] {
                if !secret.env.contains_key(req) {
                    return Err(Error::ManifestValidation(format!(
                        "{ctx}.env.{req} is required for secret type '{}'",
                        secret.r#type.as_str()
                    )));
                }
            }
        }
        ServiceSecretType::R2 => {
            for req in ["key_id", "secret"] {
                if !secret.env.contains_key(req) {
                    return Err(Error::ManifestValidation(format!(
                        "{ctx}.env.{req} is required for secret type 'r2'"
                    )));
                }
            }
            if secret.account_id.is_none() && !secret.env.contains_key("account_id") {
                return Err(Error::ManifestValidation(format!(
                    "{ctx}: secret type 'r2' requires account_id (top-level or under env.account_id)"
                )));
            }
        }
        ServiceSecretType::Azure => {
            let has_conn = secret.env.contains_key("connection_string");
            let has_key = secret.env.contains_key("account_key");
            let has_account_name = secret.env.contains_key("account_name")
                || secret.options.contains_key("account_name");
            let has_bearer = secret.env.contains_key("bearer_token");
            let has_any_sp = secret.env.contains_key("tenant_id")
                || secret.env.contains_key("client_id")
                || secret.env.contains_key("client_secret");
            let has_full_sp = secret.env.contains_key("tenant_id")
                && secret.env.contains_key("client_id")
                && secret.env.contains_key("client_secret");

            if has_any_sp && !has_full_sp {
                return Err(Error::ManifestValidation(format!(
                    "{ctx}.env: Azure service principal auth requires tenant_id, client_id, and client_secret together"
                )));
            }
            if has_key && !has_account_name {
                return Err(Error::ManifestValidation(format!(
                    "{ctx}: Azure account_key auth also requires account_name (in env.account_name or options.account_name)"
                )));
            }
            let modes = [has_conn, has_key, has_bearer, has_full_sp]
                .into_iter()
                .filter(|b| *b)
                .count();
            if modes == 0 {
                return Err(Error::ManifestValidation(format!(
                    "{ctx}.env: secret type 'azure' requires one of connection_string, account_name + account_key, bearer_token, or tenant_id + client_id + client_secret"
                )));
            }
            if modes > 1 {
                return Err(Error::ManifestValidation(format!(
                    "{ctx}.env: secret type 'azure' cannot mix multiple authentication modes"
                )));
            }
            if let Some(ref provider) = secret.provider {
                let expected = if has_conn || has_key {
                    "config"
                } else if has_bearer {
                    "access_token"
                } else {
                    "service_principal"
                };
                if provider != expected {
                    return Err(Error::ManifestValidation(format!(
                        "{ctx}.provider '{provider}' does not match the declared azure env: auth mode (expected '{expected}')"
                    )));
                }
            }
            if !has_key
                && (secret.endpoint.is_some()
                    || secret.env.contains_key("endpoint")
                    || secret.options.contains_key("endpoint_suffix"))
            {
                return Err(Error::ManifestValidation(format!(
                    "{ctx}: endpoint and options.endpoint_suffix are only supported for azure account_key authentication"
                )));
            }
        }
        ServiceSecretType::Http => {
            let has_bearer = secret.env.contains_key("bearer_token");
            let has_user = secret.env.contains_key("username");
            let has_pass = secret.env.contains_key("password");
            let has_header_val = secret.env.contains_key("header_value");

            if has_user != has_pass {
                return Err(Error::ManifestValidation(format!(
                    "{ctx}.env: http basic auth requires both username and password"
                )));
            }
            if has_bearer && has_user {
                return Err(Error::ManifestValidation(format!(
                    "{ctx}.env: http secret cannot combine bearer_token with username/password"
                )));
            }
            if has_header_val && !secret.options.contains_key("header_name") {
                return Err(Error::ManifestValidation(format!(
                    "{ctx}: env.header_value requires options.header_name"
                )));
            }
            if !has_bearer && !has_user && !has_header_val {
                return Err(Error::ManifestValidation(format!(
                    "{ctx}.env: secret type 'http' requires at least one of bearer_token, username + password, or header_value"
                )));
            }
        }
        ServiceSecretType::Huggingface | ServiceSecretType::Bearer => {
            if !secret.env.contains_key("token") {
                return Err(Error::ManifestValidation(format!(
                    "{ctx}.env.token is required for secret type '{}'",
                    secret.r#type.as_str()
                )));
            }
        }
    }

    Ok(())
}

/// Validate the syntax and uniqueness of SQL step `secrets:` names when no
/// manifest is loaded (for example [`crate::spec::operation_model`]). Never
/// echoes rejected entries in case a caller passed a literal secret value.
pub(crate) fn validate_sql_step_secret_names(context: &str, secrets: &[String]) -> Result<()> {
    let mut seen = BTreeSet::new();
    for (idx, entry) in secrets.iter().enumerate() {
        if !is_secret_name(entry) {
            return Err(Error::ManifestValidation(format!(
                "{context}: secrets[{idx}] must name a declared top-level secret matching [a-z][a-z0-9_]*"
            )));
        }
        if !seen.insert(entry.as_str()) {
            return Err(Error::ManifestValidation(format!(
                "{context}: duplicate secret '{entry}' in secrets:"
            )));
        }
    }
    Ok(())
}

/// Validate SQL step `secrets:` entries against `manifest_secrets`: syntax,
/// presence under top-level `secrets:`, and uniqueness.
pub(crate) fn validate_sql_step_secrets(
    context: &str,
    secrets: &[String],
    manifest_secrets: &IndexMap<String, ServiceSecret>,
) -> Result<()> {
    let mut seen = BTreeSet::new();
    for (idx, entry) in secrets.iter().enumerate() {
        if !is_secret_name(entry) {
            return Err(Error::ManifestValidation(format!(
                "{context}: secrets[{idx}] must name a declared top-level secret matching [a-z][a-z0-9_]*"
            )));
        }
        if !manifest_secrets.contains_key(entry) {
            return Err(Error::ManifestValidation(format!(
                "{context}: secrets references unknown top-level secret '{entry}'; declare it under top-level secrets: first"
            )));
        }
        if !seen.insert(entry.as_str()) {
            return Err(Error::ManifestValidation(format!(
                "{context}: duplicate secret '{entry}' in secrets:"
            )));
        }
    }
    Ok(())
}

/// Validate `step.secrets` on a pipeline step or lifecycle hook.
///
/// - On `sql:`, `check:`, and `measure:` steps (and SQL hooks): every entry must match a
///   declared top-level `manifest.secrets` key.
/// - On `command:` steps (and command hooks) and `uv@1`, `bun@1` and `uvr@1` steps:
///   every entry must be a valid environment-variable name (`[A-Za-z_][A-Za-z0-9_]*`).
/// - On every other `op:` step: `step.secrets` is refused (typed operators declare secrets
///   through their `with:` block).
pub(crate) fn validate_step_secrets(
    context: &str,
    step: &Step,
    manifest_secrets: &IndexMap<String, ServiceSecret>,
) -> Result<()> {
    if step.secrets.is_empty() {
        return Ok(());
    }

    if step.sql_file().is_some() {
        return validate_sql_step_secrets(context, &step.secrets, manifest_secrets);
    }

    let runs_a_script = step.op.as_deref().is_some_and(|op_ref| {
        crate::operator::resolve(op_ref)
            .is_ok_and(|op| crate::operator::pinned_script::runs_a_carried_script(op.name()))
    });

    if step.command.is_some() || runs_a_script {
        let mut seen = BTreeSet::new();
        for (idx, entry) in step.secrets.iter().enumerate() {
            if !is_env_var_name(entry) {
                // Never echo `entry`: it may be a pasted secret value.
                return Err(Error::ManifestValidation(format!(
                    "{context}: secrets[{idx}] must name an environment variable matching [A-Za-z_][A-Za-z0-9_]*, \
                     not a literal value: secret values stay out of arcform.yaml"
                )));
            }
            if !seen.insert(entry.as_str()) {
                return Err(Error::ManifestValidation(format!(
                    "{context}: duplicate secret environment variable '{entry}' in secrets:"
                )));
            }
        }
        return Ok(());
    }

    if let Some(ref op_ref) = step.op {
        let op_name = crate::operator::resolve(op_ref)
            .map(|op| op.name())
            .unwrap_or(op_ref.as_str());
        return Err(Error::ManifestValidation(format!(
            "{context}: typed operator '{op_name}' cannot declare step-level secrets:; \
             declare credentials inside its with: block instead"
        )));
    }

    Ok(())
}

/// Discover every secret environment variable declared anywhere in `manifest`, deduplicated
/// in deterministic first-seen order.
///
/// Inspects:
/// - every step's `secrets:` (resolving SQL/check/measure references against top-level `secrets:`)
/// - every operator step's `Operator::required_secrets`
/// - every lifecycle hook's `secrets:`
/// - every top-level `connections.<name>.credentials` declaration
/// - any top-level `secrets:` declaration not referenced by a step or hook
/// - `notify:` (`webhook` and optional `secret`)
///
/// When multiple consumers reference the same variable, `required` and `sensitive` are
/// combined conservatively (`true` if any consumer sets `true`).
pub fn required_secrets(manifest: &Manifest) -> Result<Vec<DeclaredSecret>> {
    collect_secrets(
        manifest,
        None,
        None,
        false,
        crate::operator::required_secrets_for,
    )
}

/// Unified secret collector parameterised by an optional runnable-step filter, a `publish`
/// flag (which marks `ducklake_write@1` credential slots required), and an operator secret
/// lookup closure. Shared by [`required_secrets`], [`all_declared_secret_vars`],
/// [`collect_secrets_for_run`], [`check_missing_secrets`], and [`build_secrets_check_report`]
/// so every surface walks the manifest identically.
fn collect_secrets<F>(
    manifest: &Manifest,
    runnable_steps: Option<&HashSet<String>>,
    active_connections: Option<&crate::connection::Needs>,
    publish: bool,
    op_secrets: F,
) -> Result<Vec<DeclaredSecret>>
where
    F: Fn(&str, Option<&serde_yaml::Value>) -> Result<Vec<SecretRequirement>>,
{
    let mut found: IndexMap<String, DeclaredSecret> = IndexMap::new();
    let mut referenced_service_secrets: BTreeSet<String> = BTreeSet::new();

    let mut record =
        |env_var: String, required: bool, sensitive: bool, consumer: SecretConsumer| {
            let entry = found
                .entry(env_var.clone())
                .or_insert_with(|| DeclaredSecret {
                    env_var,
                    required: false,
                    sensitive: false,
                    consumers: Vec::new(),
                });
            entry.required |= required;
            entry.sensitive |= sensitive;
            if !entry.consumers.contains(&consumer) {
                entry.consumers.push(consumer);
            }
        };

    // 1. Pipeline steps in run order, the steps inside blocks among them (filtered by
    // `runnable_steps` when provided). A list's step is read with its stand-ins, so its
    // operator can say which secrets its settings need.
    for step in manifest.leaves_to_read() {
        if let Some(active) = runnable_steps
            && !active.contains(&step.name)
        {
            continue;
        }
        if let Some(wait) = &step.wait {
            // A wait takes no `secrets:`: the variables its headers name are its secrets.
            for req in crate::operator::wait_headers_env_requirements(&wait.r#for.headers_env) {
                record(
                    req.env_var,
                    req.required,
                    req.sensitive,
                    SecretConsumer {
                        step_name: step.name.clone(),
                        kind: "step".to_string(),
                        slot: req.slot,
                        group_hint: Some("single".to_string()),
                    },
                );
            }
        } else if step.sql_file().is_some() {
            for secret_name in &step.secrets {
                referenced_service_secrets.insert(secret_name.clone());
                let Some(service) = manifest.secrets.get(secret_name) else {
                    continue;
                };
                for req in service.slot_requirements() {
                    record(
                        req.env_var,
                        req.required,
                        req.sensitive,
                        SecretConsumer {
                            step_name: step.name.clone(),
                            kind: "step".to_string(),
                            slot: req.slot,
                            group_hint: req.group_kind,
                        },
                    );
                }
            }
        } else if step.command.is_some() {
            for env_var in &step.secrets {
                record(
                    env_var.clone(),
                    true,
                    true,
                    SecretConsumer {
                        step_name: step.name.clone(),
                        kind: "step".to_string(),
                        slot: "env".to_string(),
                        group_hint: Some("single".to_string()),
                    },
                );
            }
        } else if let Some(ref op_ref) = step.op {
            for env_var in &step.secrets {
                record(
                    env_var.clone(),
                    true,
                    true,
                    SecretConsumer {
                        step_name: step.name.clone(),
                        kind: "step".to_string(),
                        slot: "env".to_string(),
                        group_hint: Some("single".to_string()),
                    },
                );
            }
            let is_ducklake_write =
                crate::operator::resolve(op_ref).is_ok_and(|o| o.name() == "ducklake_write");
            for req in op_secrets(op_ref, step.with.as_ref())? {
                let required = req.required || (publish && is_ducklake_write);
                record(
                    req.env_var,
                    required,
                    req.sensitive,
                    SecretConsumer {
                        step_name: step.name.clone(),
                        kind: "operator".to_string(),
                        slot: req.slot,
                        group_hint: req.group_kind.or_else(|| Some("single".to_string())),
                    },
                );
            }
        }
    }

    // 2. Lifecycle hooks in execution order.
    let hooks: [(&str, Option<&Step>); 4] = [
        ("hooks.on_init", manifest.hooks.on_init.as_ref()),
        ("hooks.on_success", manifest.hooks.on_success.as_ref()),
        ("hooks.on_failure", manifest.hooks.on_failure.as_ref()),
        ("hooks.on_exit", manifest.hooks.on_exit.as_ref()),
    ];
    for (label, hook_opt) in hooks {
        let Some(hook) = hook_opt else { continue };
        if hook.sql_file().is_some() {
            for secret_name in &hook.secrets {
                referenced_service_secrets.insert(secret_name.clone());
                let Some(service) = manifest.secrets.get(secret_name) else {
                    continue;
                };
                for req in service.slot_requirements() {
                    record(
                        req.env_var,
                        req.required,
                        req.sensitive,
                        SecretConsumer {
                            step_name: label.to_string(),
                            kind: "hook".to_string(),
                            slot: req.slot,
                            group_hint: req.group_kind,
                        },
                    );
                }
            }
        } else if hook.command.is_some() {
            for env_var in &hook.secrets {
                record(
                    env_var.clone(),
                    true,
                    true,
                    SecretConsumer {
                        step_name: label.to_string(),
                        kind: "hook".to_string(),
                        slot: "env".to_string(),
                        group_hint: Some("single".to_string()),
                    },
                );
            }
        }
    }

    // 3. Top-level `connections.<name>.credentials` declarations in manifest order
    //    (filtered by `active_connections` when provided, otherwise attached whenever SQL
    //    steps exist or unconditionally for full-manifest discovery).
    let include_connections = runnable_steps.is_none()
        || manifest.has_sql_to_run()
        || manifest.has_connection_operators();
    if include_connections {
        for (conn_name, conn) in &manifest.connections {
            if let Some(needs) = active_connections
                && !needs.includes(conn_name)
            {
                continue;
            }
            let group_hint = match conn.r#type {
                crate::connection::ConnectionType::Postgres => "postgres",
                crate::connection::ConnectionType::Mysql => "mysql",
                crate::connection::ConnectionType::Mssql => "mssql",
                crate::connection::ConnectionType::Mongodb => "mongodb",
                crate::connection::ConnectionType::Snowflake => "snowflake",
                crate::connection::ConnectionType::Bigquery => "bigquery",
                crate::connection::ConnectionType::Databricks => "databricks",
                crate::connection::ConnectionType::Ducklake
                | crate::connection::ConnectionType::Athena
                | crate::connection::ConnectionType::Redshift => "s3_r2",
                crate::connection::ConnectionType::Motherduck
                | crate::connection::ConnectionType::Sqlite
                | crate::connection::ConnectionType::Duckdb => "single",
            };
            for (slot, env_var) in &conn.credentials {
                let sensitive =
                    !matches!(slot.as_str(), "user" | "service_account_path" | "client_id");
                record(
                    env_var.clone(),
                    true,
                    sensitive,
                    SecretConsumer {
                        step_name: format!("connections.{conn_name}"),
                        kind: "connection".to_string(),
                        slot: slot.clone(),
                        group_hint: Some(group_hint.to_string()),
                    },
                );
            }
        }
    }

    // 4. Any top-level `secrets:` declaration not yet referenced by a step or hook
    //    (included only when reporting the full manifest).
    if runnable_steps.is_none() {
        for (name, service) in &manifest.secrets {
            if referenced_service_secrets.contains(name) {
                continue;
            }
            for req in service.slot_requirements() {
                record(
                    req.env_var,
                    false,
                    req.sensitive,
                    SecretConsumer {
                        step_name: format!("secrets.{name}"),
                        kind: "service_secret".to_string(),
                        slot: req.slot,
                        group_hint: req.group_kind,
                    },
                );
            }
        }
    }

    // 5. Optional `notify:` webhook URL and signing secret.
    if let Some(ref notify) = manifest.notify {
        record(
            notify.webhook.clone(),
            false,
            true,
            SecretConsumer {
                step_name: "notify".to_string(),
                kind: "notify".to_string(),
                slot: "webhook".to_string(),
                group_hint: Some("single".to_string()),
            },
        );
        if let Some(ref secret) = notify.secret {
            record(
                secret.clone(),
                false,
                true,
                SecretConsumer {
                    step_name: "notify".to_string(),
                    kind: "notify".to_string(),
                    slot: "secret".to_string(),
                    group_hint: Some("single".to_string()),
                },
            );
        }
    }

    Ok(found.into_values().collect())
}

/// DuckDB extensions required by top-level `secrets:` entries referenced by at least one
/// SQL, check, or measure step or SQL hook in `manifest`, deduplicated in first-seen order.
///
/// Unreferenced top-level `secrets:` declarations are skipped so an unused declaration does
/// not trigger extension checks or refusals for a run that never loads it.
pub(crate) fn manifest_secret_extensions(manifest: &Manifest) -> Vec<RequiredSecretExtension> {
    let mut extensions: Vec<RequiredSecretExtension> = Vec::new();
    let hooks = [
        manifest.hooks.on_init.as_ref(),
        manifest.hooks.on_success.as_ref(),
        manifest.hooks.on_failure.as_ref(),
        manifest.hooks.on_exit.as_ref(),
    ];
    let sql_steps = manifest
        .leaves()
        .into_iter()
        .chain(hooks.into_iter().flatten())
        .filter(|step| step.sql_file().is_some());
    for step in sql_steps {
        for name in &step.secrets {
            let Some(secret) = manifest.secrets.get(name) else {
                continue;
            };
            let desc = secret.r#type.descriptor();
            record_required_extension(
                &mut extensions,
                desc.extension_name,
                desc.extension_repo,
                name,
            );
        }
    }
    extensions
}

/// Maximum accepted byte size for `--secrets-stdin` and `--secrets-file` payloads (1 MiB).
pub(crate) const MAX_SECRETS_INPUT_BYTES: usize = 1024 * 1024;

/// Secrets loaded from an explicit run channel (`--secrets-stdin` or `--secrets-file`).
#[derive(Clone)]
pub(crate) struct SecretInput {
    source: SecretSourceKind,
    values: BTreeMap<String, String>,
}

impl std::fmt::Debug for SecretInput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let keys: Vec<&str> = self.values.keys().map(String::as_str).collect();
        f.debug_struct("SecretInput")
            .field("source", &self.source)
            .field("keys", &keys)
            .finish()
    }
}

impl SecretInput {
    /// Read a strict JSON object (`{ "ENV_VAR": "value", ... }`, UTF-8, max 1 MiB) from stdin.
    /// Never echoes input bytes in error messages.
    pub(crate) fn from_stdin() -> Result<Self> {
        let stdin = std::io::stdin();
        let lock = stdin.lock();
        Self::from_stdin_reader(lock)
    }

    pub(crate) fn from_stdin_reader<R: Read>(reader: R) -> Result<Self> {
        let bytes = read_bounded(reader, "secrets stdin")?;
        let text = std::str::from_utf8(&bytes).map_err(|_| {
            Error::InvalidSecretsInput("secrets stdin input must be valid UTF-8".to_string())
        })?;
        let values = parse_secrets_json(text, "secrets stdin")?;
        Ok(Self {
            source: SecretSourceKind::SecretsStdin,
            values,
        })
    }

    /// Build a [`SecretInput`] from an already-parsed JSON object (`{ "ENV_VAR": "value", ... }`),
    /// such as the `secrets` map carried on the opening line of `arc database serve`.
    /// Validates every variable name and value type without echoing any secret value in errors.
    pub(crate) fn from_json_object(
        obj: &serde_json::Map<String, serde_json::Value>,
        label: &str,
    ) -> Result<Self> {
        let values = parse_secrets_object(obj, label)?;
        Ok(Self {
            source: SecretSourceKind::SecretsStdin,
            values,
        })
    }

    /// Every non-empty value held in this input, regardless of key name, for scrubbing
    /// messages produced before or while opening a connection.
    pub(crate) fn all_values(&self) -> Vec<String> {
        self.values
            .values()
            .filter(|v| !v.trim().is_empty())
            .cloned()
            .collect()
    }

    /// Read a JSON object or dotenv `KEY=VALUE` file from `path`.
    ///
    /// On Unix, verifies both via `symlink_metadata` and via `fstat` on the open descriptor
    /// (opened with `O_NOFOLLOW`) that `path` is a regular file with no group or other
    /// permission bits set (`mode & 0o077 == 0`). Never echoes file contents in errors.
    pub(crate) fn from_file(path: &Path) -> Result<Self> {
        let sym_meta = std::fs::symlink_metadata(path).map_err(|e| {
            Error::InvalidSecretsInput(format!(
                "cannot read secrets file '{}': {e}",
                path.display()
            ))
        })?;
        if sym_meta.file_type().is_symlink() {
            return Err(Error::InvalidSecretsInput(format!(
                "secrets file '{}' must be a regular file, not a symbolic link",
                path.display()
            )));
        }
        if !sym_meta.file_type().is_file() {
            return Err(Error::InvalidSecretsInput(format!(
                "secrets file '{}' must be a regular file",
                path.display()
            )));
        }

        let mut opts = std::fs::OpenOptions::new();
        opts.read(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.custom_flags(libc::O_NOFOLLOW);
        }
        let file = opts.open(path).map_err(|e| {
            Error::InvalidSecretsInput(format!(
                "cannot open secrets file '{}': {e}",
                path.display()
            ))
        })?;

        let fd_meta = file.metadata().map_err(|e| {
            Error::InvalidSecretsInput(format!(
                "cannot inspect secrets file '{}': {e}",
                path.display()
            ))
        })?;
        if !fd_meta.is_file() {
            return Err(Error::InvalidSecretsInput(format!(
                "secrets file '{}' must be a regular file",
                path.display()
            )));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fd_meta.permissions().mode();
            if mode & 0o077 != 0 {
                return Err(Error::InvalidSecretsInput(format!(
                    "secrets file '{}' has permissions {:04o}; group and other permissions must \
                     be 0 (run `chmod 600`)",
                    path.display(),
                    mode & 0o777
                )));
            }
        }
        if fd_meta.len() > MAX_SECRETS_INPUT_BYTES as u64 {
            return Err(Error::InvalidSecretsInput(format!(
                "secrets file '{}' exceeds the 1 MiB limit",
                path.display()
            )));
        }

        let bytes = read_bounded(file, "secrets file")?;
        let text = std::str::from_utf8(&bytes).map_err(|_| {
            Error::InvalidSecretsInput(format!(
                "secrets file '{}' must be valid UTF-8",
                path.display()
            ))
        })?;

        let values = if text.trim_start().starts_with('{') {
            parse_secrets_json(text, "secrets file")?
        } else {
            parse_secrets_dotenv(text, path)?
        };

        Ok(Self {
            source: SecretSourceKind::SecretsFile,
            values,
        })
    }
    /// Extract any secret-named values from an explicit channel input (`--secrets-stdin` /
    /// `--secrets-file`), used as an early-failure scrubbing fallback before a run's full
    /// [`SecretScrubber`] is built.
    pub(crate) fn secret_named_values(&self) -> Vec<String> {
        self.values
            .iter()
            .filter(|(k, v)| is_secret_key(k) && !v.trim().is_empty())
            .map(|(_, v)| v.clone())
            .collect()
    }

    /// Extract values for specific variable names from this explicit channel input, used so
    /// `--forwarded-secret <NAME>` values enter the early scrubber even when `<NAME>` does
    /// not match `is_secret_key`.
    #[cfg(feature = "cli")]
    pub(crate) fn values_for(&self, names: &[String]) -> Vec<String> {
        names
            .iter()
            .filter_map(|name| self.values.get(name))
            .filter(|v| !v.trim().is_empty())
            .cloned()
            .collect()
    }
}

fn read_bounded<R: Read>(reader: R, label: &str) -> Result<Vec<u8>> {
    let mut buf = Vec::new();
    reader
        .take((MAX_SECRETS_INPUT_BYTES as u64) + 1)
        .read_to_end(&mut buf)
        .map_err(|e| Error::InvalidSecretsInput(format!("failed to read {label}: {e}")))?;
    if buf.len() > MAX_SECRETS_INPUT_BYTES {
        return Err(Error::InvalidSecretsInput(format!(
            "{label} exceeds the 1 MiB limit"
        )));
    }
    Ok(buf)
}

fn parse_secrets_json(text: &str, label: &str) -> Result<BTreeMap<String, String>> {
    let parsed: serde_json::Value = serde_json::from_str(text).map_err(|_| {
        // Never echo serde_json error text or input bytes in case they contain secret values.
        Error::InvalidSecretsInput(format!(
            "{label} must be a JSON object mapping environment-variable names to string values"
        ))
    })?;
    let Some(obj) = parsed.as_object() else {
        return Err(Error::InvalidSecretsInput(format!(
            "{label} must be a JSON object mapping environment-variable names to string values"
        )));
    };
    parse_secrets_object(obj, label)
}

fn parse_secrets_object(
    obj: &serde_json::Map<String, serde_json::Value>,
    label: &str,
) -> Result<BTreeMap<String, String>> {
    let mut out = BTreeMap::new();
    for (key, value) in obj {
        if !is_env_var_name(key) {
            return Err(Error::InvalidSecretsInput(format!(
                "{label} contains an invalid environment-variable name (must match [A-Za-z_][A-Za-z0-9_]*)"
            )));
        }
        let Some(s) = value.as_str() else {
            return Err(Error::InvalidSecretsInput(format!(
                "{label} JSON value for '{key}' must be a string"
            )));
        };
        out.insert(key.clone(), s.to_string());
    }
    Ok(out)
}

fn parse_secrets_dotenv(text: &str, path: &Path) -> Result<BTreeMap<String, String>> {
    let mut out = BTreeMap::new();
    for item in dotenvy::from_read_iter(text.as_bytes()) {
        let (key, value) = item.map_err(|_| {
            // Never echo offending line contents.
            Error::InvalidSecretsInput(format!(
                "secrets file '{}' could not be parsed as JSON or dotenv KEY=VALUE lines",
                path.display()
            ))
        })?;
        if !is_env_var_name(&key) {
            return Err(Error::InvalidSecretsInput(format!(
                "secrets file '{}' contains an invalid environment-variable name (must match [A-Za-z_][A-Za-z0-9_]*)",
                path.display()
            )));
        }
        out.insert(key, value);
    }
    Ok(out)
}

/// Resolves secret environment variables with precedence:
///
/// 1. Process environment (`std::env::var`, if present and non-empty).
/// 2. Explicit secrets channel (`--secrets-stdin` or `--secrets-file`, if present and non-empty).
/// 3. Manifest `dotenv:` files (if present and non-empty).
///
/// Empty or whitespace-only strings count as unset at every tier.
#[derive(Clone)]
pub(crate) struct SecretResolver {
    process_env: Option<BTreeMap<String, String>>,
    explicit: Option<SecretInput>,
    dotenv: HashMap<String, String>,
}

impl std::fmt::Debug for SecretResolver {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut dotenv_keys: Vec<&str> = self.dotenv.keys().map(String::as_str).collect();
        dotenv_keys.sort_unstable();
        let proc_keys: Option<Vec<&str>> = self
            .process_env
            .as_ref()
            .map(|m| m.keys().map(String::as_str).collect());
        f.debug_struct("SecretResolver")
            .field("process_env_keys", &proc_keys)
            .field("explicit", &self.explicit)
            .field("dotenv_keys", &dotenv_keys)
            .finish()
    }
}

impl SecretResolver {
    pub(crate) fn new(explicit: Option<SecretInput>, dotenv: HashMap<String, String>) -> Self {
        Self {
            process_env: None,
            explicit,
            dotenv,
        }
    }

    #[cfg(test)]
    pub(crate) fn with_process_env(
        process_env: BTreeMap<String, String>,
        explicit: Option<SecretInput>,
        dotenv: HashMap<String, String>,
    ) -> Self {
        Self {
            process_env: Some(process_env),
            explicit,
            dotenv,
        }
    }

    /// Resolve `var` according to Process env > explicit channel > `dotenv:`.
    /// Empty or whitespace-only strings count as unset at every tier.
    pub(crate) fn resolve(&self, var: &str) -> Option<(String, SecretSourceKind)> {
        let present = |v: &str| !v.trim().is_empty();
        let proc_val = match &self.process_env {
            Some(map) => map.get(var).cloned(),
            None => std::env::var(var).ok(),
        };
        if let Some(v) = proc_val
            && present(&v)
        {
            return Some((v, SecretSourceKind::ProcessEnv));
        }

        if let Some(ref explicit) = self.explicit
            && let Some(v) = explicit.values.get(var)
            && present(v)
        {
            return Some((v.clone(), explicit.source));
        }

        if let Some(v) = self.dotenv.get(var)
            && present(v)
        {
            return Some((v.clone(), SecretSourceKind::Dotenv));
        }

        None
    }

    /// Convenience wrapper returning only the resolved value.
    pub(crate) fn resolve_value(&self, var: &str) -> Option<String> {
        self.resolve(var).map(|(v, _)| v)
    }

    /// Resolve only the variables declared for one step into a [`ResolvedStepSecrets`].
    pub(crate) fn resolve_step_secrets<'a>(
        &self,
        vars: impl IntoIterator<Item = &'a str>,
    ) -> crate::operator::ResolvedStepSecrets {
        let mut map = BTreeMap::new();
        for var in vars {
            if let Some(val) = self.resolve_value(var) {
                map.insert(var.to_string(), val);
            }
        }
        crate::operator::ResolvedStepSecrets::new(map)
    }

    /// All non-blank environment variables from process env, explicit secrets channel, and
    /// `dotenv:` resolved with Process env > explicit channel > `dotenv:` precedence, for
    /// `connection_prelude`.
    pub(crate) fn connection_env_map(&self) -> HashMap<String, String> {
        let mut names: BTreeSet<String> = self.dotenv.keys().cloned().collect();
        if let Some(ref explicit) = self.explicit {
            names.extend(explicit.values.keys().cloned());
        }
        match &self.process_env {
            Some(map) => names.extend(map.keys().cloned()),
            None => {
                names.extend(std::env::vars_os().filter_map(|(k, _)| k.into_string().ok()));
            }
        }
        names
            .into_iter()
            .filter_map(|name| {
                self.resolve_value(&name)
                    .filter(|v| !v.trim().is_empty())
                    .map(|v| (name, v))
            })
            .collect()
    }
}

/// Minimum byte length of a sensitive value for free-text substring scrubbing
/// (matches `public_record` and `engine::MIN_HEURISTIC_SECRET_LEN`).
pub(crate) const MIN_SECRET_LEN: usize = 8;

/// Placeholder replacing scrubbed sensitive values in free-text output and local run logs
/// (shared with `contract::REDACTED` so `contract::is_redaction_marker` always recognises it).
pub(crate) use crate::contract::REDACTED;

/// Maximum buffered bytes for a single line without a newline before flushing a scrubbed
/// prefix while retaining an overlap tail so a secret spanning a chunk boundary is never split.
const MAX_STREAM_LINE_BYTES: usize = 64 * 1024;

/// Central per-run scrubber holding every resolved `sensitive: true` secret value
/// (sorted longest-first and deduplicated), used across step stdout/stderr, local
/// `build/.arcform/runs/<run_id>.json`, CLI error diagnostics, and `public_record`.
#[derive(Clone, Default)]
pub(crate) struct SecretScrubber {
    inner: std::sync::Arc<SecretScrubberInner>,
}

#[derive(Default)]
struct SecretScrubberInner {
    /// Original sensitive values of length `>= MIN_SECRET_LEN`, sorted longest-first and
    /// deduplicated. Kept separate from derived encodings so [`SecretScrubber::merged_with`]
    /// never double-encodes `%` sequences.
    raw_values: Vec<String>,
    /// Non-blank sensitive values shorter than [`MIN_SECRET_LEN`], sorted longest-first and
    /// deduplicated. Excluded from free-text [`SecretScrubber::scrub`] and `public_record`,
    /// but kept separate so [`SecretScrubber::merged_with`] preserves them and
    /// [`SecretScrubber::scrub_all`] redacts them before hashing captured values into run state.
    short_raw_values: Vec<String>,
    /// Sensitive values plus their [`crate::block::path_safe`] percent-encoded forms
    /// (sorted longest-first and deduplicated), used for fail-closed verification such as
    /// `public_record`.
    values: Vec<String>,
    /// Free-text patterns: `values` plus trimmed non-empty lines (`>= MIN_SECRET_LEN`) of
    /// multiline secrets and their `path_safe` forms, sorted longest-first and
    /// deduplicated.
    forms: Vec<String>,
    /// Short patterns (`short_raw_values`, their `path_safe` forms, and trimmed non-empty
    /// forms or lines shorter than [`MIN_SECRET_LEN`]), sorted longest-first and
    /// deduplicated, used only by [`SecretScrubber::scrub_all`].
    short_forms: Vec<String>,
}

impl std::fmt::Debug for SecretScrubber {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SecretScrubber")
            .field(
                "count",
                &(self.inner.raw_values.len() + self.inner.short_raw_values.len()),
            )
            .finish()
    }
}

/// Append the [`crate::block::path_safe`] encodings of `s` (both at start-of-value, where
/// a leading `.` becomes `%2E`, and embedded after a prefix, where `.` stays literal while
/// `/`, `\`, `%`, etc. are still encoded).
fn push_path_safe_variants(out: &mut Vec<String>, s: &str) {
    out.push(crate::block::path_safe(s));
    let prefixed = crate::block::path_safe(&format!("x{s}"));
    out.push(prefixed[1..].to_string());
}

impl SecretScrubber {
    /// Build a scrubber from sensitive values. Values shorter than [`MIN_SECRET_LEN`] or
    /// blank are excluded from free-text substring scrubbing and `public_record`; non-blank
    /// short values are retained separately for [`Self::scrub_all`] so captured-value hashes
    /// never store a plain hash of a short secret. Remaining values and their
    /// [`crate::block::path_safe`] forms are sorted longest-first and deduplicated so
    /// overlapping secrets are replaced whole.
    pub(crate) fn new(sensitive_values: Vec<String>) -> Self {
        let mut raw_values: Vec<String> = Vec::new();
        let mut short_raw_values: Vec<String> = Vec::new();
        for value in sensitive_values {
            if value.trim().is_empty() {
                continue;
            }
            if value.len() >= MIN_SECRET_LEN {
                raw_values.push(value);
            } else {
                short_raw_values.push(value);
            }
        }
        raw_values.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
        raw_values.dedup();
        short_raw_values.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
        short_raw_values.dedup();

        let mut values = raw_values.clone();
        for value in &raw_values {
            push_path_safe_variants(&mut values, value);
        }
        values.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
        values.dedup();

        let mut forms = values.clone();
        let mut short_forms = short_raw_values.clone();
        for value in &short_raw_values {
            push_path_safe_variants(&mut short_forms, value);
            let trimmed = value.trim();
            if trimmed != value {
                short_forms.push(trimmed.to_string());
                push_path_safe_variants(&mut short_forms, trimmed);
            }
            if value.contains('\n') {
                for line in value.lines() {
                    let trimmed = line.trim();
                    if !trimmed.is_empty() {
                        short_forms.push(trimmed.to_string());
                        push_path_safe_variants(&mut short_forms, trimmed);
                    }
                }
            }
        }
        for value in &raw_values {
            let trimmed = value.trim();
            if !trimmed.is_empty() && trimmed.len() < MIN_SECRET_LEN {
                short_forms.push(trimmed.to_string());
                push_path_safe_variants(&mut short_forms, trimmed);
            }
            if value.contains('\n') {
                for line in value.lines() {
                    let trimmed = line.trim();
                    if trimmed.len() >= MIN_SECRET_LEN {
                        forms.push(trimmed.to_string());
                        push_path_safe_variants(&mut forms, trimmed);
                    } else if !trimmed.is_empty() {
                        short_forms.push(trimmed.to_string());
                        push_path_safe_variants(&mut short_forms, trimmed);
                    }
                }
            }
        }
        forms.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
        forms.dedup();
        short_forms.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
        short_forms.dedup();

        Self {
            inner: std::sync::Arc::new(SecretScrubberInner {
                raw_values,
                short_raw_values,
                values,
                forms,
                short_forms,
            }),
        }
    }

    /// Whether `path` contains any sensitive secret form, either verbatim or after
    /// [`crate::block::path_safe`] percent-encoding.
    pub(crate) fn path_contains_secret(&self, path: &str) -> bool {
        self.inner
            .forms
            .iter()
            .any(|form| path.contains(form.as_str()))
    }

    /// Build the central scrubber for one run by collecting:
    /// - every resolved `sensitive: true` secret declared anywhere in `manifest` (including
    ///   top-level `secrets:`, step/hook `secrets:`, operator `required_secrets` such as
    ///   `ducklake_write`/`ducklake_publish`, `connections:`, and `notify:`)
    /// - derived sensitive strings from top-level `manifest.secrets` (such as Base64-encoded
    ///   HTTP Basic credentials and synthesised Azure connection strings)
    /// - connection prelude secrets (at any non-blank length for declared credentials) and
    ///   undeclared ambient connection secrets (such as `PGPASSWORD`, enforcing the
    ///   [`MIN_SECRET_LEN`] heuristic floor)
    /// - any `dotenv:` entry whose key matches `contract::is_secret_key` and whose value is
    ///   at least [`MIN_SECRET_LEN`] bytes (excluding variables explicitly declared as
    ///   `sensitive: false`).
    ///
    /// Propagates errors from secret discovery so publishing and execution fail closed rather
    /// than continuing with a partial scrub list.
    #[cfg(test)]
    pub(crate) fn from_run(
        manifest: &Manifest,
        dotenv: &HashMap<String, String>,
        resolver: &SecretResolver,
    ) -> Result<Self> {
        Self::from_run_with_forwarded(manifest, dotenv, resolver, &[])
    }

    /// Like [`Self::from_run`], additionally collecting every resolved value for
    /// `forwarded_secret_names` (passed by a parent `run_protocol` step via
    /// `--forwarded-secret`) regardless of whether `manifest` declares those names or
    /// whether their names match `contract::is_secret_key`.
    pub(crate) fn from_run_with_forwarded(
        manifest: &Manifest,
        dotenv: &HashMap<String, String>,
        resolver: &SecretResolver,
        forwarded_secret_names: &[String],
    ) -> Result<Self> {
        let declared = collect_secrets_for_run(manifest, None, false)?;
        let mut non_sensitive_declared: HashSet<&str> = HashSet::new();
        let mut collected: Vec<String> = Vec::new();

        for item in &declared {
            if item.sensitive {
                if let Some(val) = resolver.resolve_value(&item.env_var) {
                    if item.consumers.iter().any(|c| c.slot == "connection_string") {
                        collected.extend(crate::storage::extract_azure_connection_string_secrets(
                            &val,
                        ));
                    }
                    if item.consumers.iter().any(|c| c.slot == "token") {
                        collected.push(crate::storage::in_a_query(&val));
                    }
                    collected.push(val);
                }
            } else {
                non_sensitive_declared.insert(item.env_var.as_str());
            }
        }

        if !manifest.secrets.is_empty() {
            let names: Vec<String> = manifest.secrets.keys().cloned().collect();
            let prelude =
                build_secret_prelude(manifest, &names, &SecretPreludeOptions::default(), &|var| {
                    resolver.resolve_value(var)
                })?;
            collected.extend(prelude.secret_values);
        }

        collected.extend(crate::runner::connection_secrets_with_lookup(
            manifest,
            &resolver.connection_env_map(),
        ));

        let superseded_ambient = superseded_ambient_connection_vars(manifest);
        for (name, val) in dotenv {
            if is_secret_key(name)
                && val.len() >= MIN_SECRET_LEN
                && !non_sensitive_declared.contains(name.as_str())
                && !superseded_ambient.contains(name.as_str())
            {
                collected.push(val.clone());
            }
        }

        for name in forwarded_secret_names {
            if let Some(val) = resolver.resolve_value(name) {
                collected.push(val);
            }
        }

        Ok(Self::new(collected))
    }

    /// Build a best-effort scrubber from secret-named keys in an explicit `--secrets-stdin`
    /// or `--secrets-file` payload for early failures before `from_run` executes.
    #[cfg(feature = "cli")]
    pub(crate) fn from_secret_input(input: &SecretInput) -> Self {
        Self::new(input.secret_named_values())
    }

    /// Build a new scrubber combining this scrubber's values with additional sensitive values.
    pub(crate) fn merged_with(&self, extra: &[String]) -> Self {
        let mut combined = self.inner.raw_values.clone();
        combined.extend(self.inner.short_raw_values.iter().cloned());
        combined.extend(extra.iter().cloned());
        Self::new(combined)
    }

    /// Whether this scrubber holds zero sensitive patterns.
    pub(crate) fn is_empty(&self) -> bool {
        self.inner.forms.is_empty()
    }

    /// Sensitive values (`>= MIN_SECRET_LEN`, sorted longest-first), suitable for
    /// `public_record` fail-closed verification.
    pub(crate) fn values(&self) -> &[String] {
        &self.inner.values
    }

    /// Byte length of the longest pattern held by this scrubber (0 when empty).
    pub(crate) fn max_pattern_len(&self) -> usize {
        self.inner.forms.first().map_or(0, String::len)
    }

    /// Replace every sensitive value in `text` (longest-first) with [`REDACTED`].
    pub(crate) fn scrub(&self, text: &str) -> String {
        if self.inner.forms.is_empty() || text.is_empty() {
            return text.to_string();
        }
        let mut out = text.to_string();
        for form in &self.inner.forms {
            if out.contains(form.as_str()) {
                out = out.replace(form.as_str(), REDACTED);
            }
        }
        out
    }

    /// Replace every sensitive value in `text` (including values shorter than
    /// [`MIN_SECRET_LEN`]) with [`REDACTED`], without re-scanning previously inserted
    /// redaction markers.
    ///
    /// Used before hashing captured command output into `_arcform_state`, where storing an
    /// unsalted SHA-256 of a short secret (such as a PIN) would allow offline guessing.
    /// Free-text log and error scrubbing continues to use [`Self::scrub`] with the
    /// [`MIN_SECRET_LEN`] floor.
    pub(crate) fn scrub_all(&self, text: &str) -> String {
        if (self.inner.forms.is_empty() && self.inner.short_forms.is_empty()) || text.is_empty() {
            return text.to_string();
        }
        let mut spans: Vec<(usize, usize)> = Vec::new();
        for pat in self.inner.forms.iter().chain(self.inner.short_forms.iter()) {
            let mut search_from = 0;
            let mut current: Option<(usize, usize)> = None;
            while let Some(rel) = text[search_from..].find(pat.as_str()) {
                let start = search_from + rel;
                let end = start + pat.len();
                match current {
                    Some((_, ref mut cur_end)) if start <= *cur_end => {
                        *cur_end = (*cur_end).max(end);
                    }
                    Some(span) => {
                        spans.push(span);
                        current = Some((start, end));
                    }
                    None => current = Some((start, end)),
                }
                let step = text[start..].chars().next().map_or(1, char::len_utf8);
                search_from = start + step;
            }
            if let Some(span) = current {
                spans.push(span);
            }
        }
        if spans.is_empty() {
            return text.to_string();
        }
        spans.sort_unstable_by_key(|&(start, end)| (start, end));
        let mut out = String::with_capacity(text.len());
        let mut cursor = 0;
        let mut idx = 0;
        while idx < spans.len() {
            let (start, mut end) = spans[idx];
            idx += 1;
            while idx < spans.len() && spans[idx].0 <= end {
                end = end.max(spans[idx].1);
                idx += 1;
            }
            out.push_str(&text[cursor..start]);
            out.push_str(REDACTED);
            cursor = end;
        }
        out.push_str(&text[cursor..]);
        out
    }

    /// Recursively scrub JSON string values in place while leaving object keys untouched.
    pub(crate) fn scrub_json_values(&self, value: &mut serde_json::Value) {
        match value {
            serde_json::Value::String(s) => {
                *s = self.scrub(s);
            }
            serde_json::Value::Array(items) => {
                for item in items {
                    self.scrub_json_values(item);
                }
            }
            serde_json::Value::Object(map) => {
                for item in map.values_mut() {
                    self.scrub_json_values(item);
                }
            }
            _ => {}
        }
    }

    /// Scrub sensitive values from free-text and user-value fields of a
    /// [`crate::contract::Contract`] in place, leaving enum-typed fields, identifiers,
    /// paths, hashes, and object keys untouched so the serialised run log always
    /// deserialises cleanly as `Contract`.
    pub(crate) fn scrub_contract(&self, contract: &mut crate::contract::Contract) {
        for copy in &mut contract.run.protocol.possible_copies {
            copy.warning = self.scrub(&copy.warning);
        }
        for param in &mut contract.run.params {
            param.value = self.scrub(&param.value);
        }
        if let Some(ref mut err) = contract.run.error {
            *err = self.scrub(err);
        }
        if let Some(ref mut notify) = contract.run.notify
            && let Some(ref mut err) = notify.error
        {
            *err = self.scrub(err);
        }
        for step in &mut contract.steps {
            if let Some(ref mut err) = step.status.error {
                *err = self.scrub(err);
            }
            if let Some(ref mut with) = step.resolved_with {
                self.scrub_json_values(with);
            }
            if let Some(ref mut meta) = step.ingress_meta {
                meta.url = self.scrub(&meta.url);
                for value in meta.request_headers.values_mut() {
                    *value = self.scrub(value);
                }
            }
            if let Some(ref mut label) = step.narrative.label {
                *label = self.scrub(label);
            }
            if let Some(ref mut stage) = step.narrative.stage {
                *stage = self.scrub(stage);
            }
            if let Some(ref mut doc) = step.narrative.doc {
                *doc = self.scrub(doc);
            }
            if let Some(ref mut group) = step.narrative.group {
                *group = self.scrub(group);
            }
            for tag in &mut step.narrative.tags {
                *tag = self.scrub(tag);
            }
            for note in &mut step.notes {
                *note = self.scrub(note);
            }
            if let Some(ref mut check) = step.check {
                self.scrub_check_section(check);
            }
            if let Some(ref mut child_run) = step.child_run {
                for check in &mut child_run.flagged_checks {
                    self.scrub_check_section(check);
                }
            }
            if let Some(ref mut block_info) = step.block_info {
                if let Some(ref mut condition) = block_info.condition {
                    condition.sql_text = self.scrub(&condition.sql_text);
                }
                if let Some(ref mut list) = block_info.list {
                    list.source = self.scrub(&list.source);
                    list.key = self.scrub(&list.key);
                }
                for item in &mut block_info.items {
                    item.key = self.scrub(&item.key);
                    for val in item.values.values_mut() {
                        self.scrub_json_values(val);
                    }
                    if let Some(ref mut msg) = item.message {
                        *msg = self.scrub(msg);
                    }
                    for item_step in &mut item.steps {
                        if let Some(ref mut check) = item_step.check {
                            self.scrub_check_section(check);
                        }
                        if let Some(ref mut cr) = item_step.child_run {
                            for check in &mut cr.flagged_checks {
                                self.scrub_check_section(check);
                            }
                        }
                    }
                }
                for try_entry in &mut block_info.tries {
                    if let Some(ref mut item) = try_entry.item {
                        *item = self.scrub(item);
                    }
                    self.scrub_check_section(&mut try_entry.check);
                }
            }
        }
    }

    /// Scrub free-text fields in a [`crate::contract::CheckSection`] (`risk`, `error`, and
    /// every sample cell).
    pub(crate) fn scrub_check_section(&self, check: &mut crate::contract::CheckSection) {
        if self.inner.forms.is_empty() {
            return;
        }
        check.risk = self.scrub(&check.risk);
        if let Some(ref mut err) = check.error {
            *err = self.scrub(err);
        }
        if let Some(ref mut item) = check.item {
            *item = self.scrub(item);
        }
        for row in &mut check.sample {
            for cell in row.iter_mut().flatten() {
                *cell = self.scrub(cell);
            }
        }
    }

    /// Scrub sensitive values from an [`Error`] before returning or printing it.
    pub(crate) fn scrub_error(&self, error: Error) -> Error {
        if self.inner.forms.is_empty() {
            return error;
        }
        let scrub_io = |source: std::io::Error| {
            let raw = source.to_string();
            let scrubbed = self.scrub(&raw);
            if scrubbed != raw {
                std::io::Error::new(source.kind(), scrubbed)
            } else {
                source
            }
        };
        match error {
            Error::StepFailed { step, code, stderr } => Error::StepFailed {
                step,
                code,
                stderr: self.scrub(&stderr),
            },
            Error::BlockFailed { step, reason } => Error::BlockFailed {
                step,
                reason: self.scrub(&reason),
            },
            Error::ItemsFailed {
                block,
                failed,
                total,
                first,
            } => Error::ItemsFailed {
                block,
                failed,
                total,
                first: self.scrub(&first),
            },
            Error::SourceAnswered {
                step,
                answer,
                message,
            } => Error::SourceAnswered {
                step,
                answer,
                message: self.scrub(&message),
            },
            Error::ChildRunFailed {
                step,
                code,
                message,
                mut child_run,
                retryable,
            } => {
                if let Some(ref mut cr) = child_run {
                    for check in &mut cr.flagged_checks {
                        self.scrub_check_section(check);
                    }
                }
                Error::ChildRunFailed {
                    step,
                    code,
                    message: self.scrub(&message),
                    child_run,
                    retryable,
                }
            }
            Error::StepExecution { step, source } => Error::StepExecution {
                step,
                source: scrub_io(source),
            },
            Error::CheckFailed { step, mut check } => {
                self.scrub_check_section(&mut check);
                Error::CheckFailed { step, check }
            }
            Error::Precondition {
                step,
                command,
                detail,
            } => Error::Precondition {
                step,
                command: self.scrub(&command),
                detail: self.scrub(&detail),
            },
            Error::ToolPrecondition { step, tool, detail } => Error::ToolPrecondition {
                step,
                tool: self.scrub(&tool),
                detail: self.scrub(&detail),
            },
            Error::RunLogUpload {
                key,
                snapshot_id,
                reason,
            } => Error::RunLogUpload {
                key: self.scrub(&key),
                snapshot_id,
                reason: self.scrub(&reason),
            },
            Error::ConnectionUnavailable { connection, reason } => Error::ConnectionUnavailable {
                connection,
                reason: self.scrub(&reason),
            },
            Error::EngineQuery { what, reason } => Error::EngineQuery {
                what: self.scrub(&what),
                reason: self.scrub(&reason),
            },
            Error::StateBackend(msg) => Error::StateBackend(self.scrub(&msg)),
            Error::SqlReader(msg) => Error::SqlReader(self.scrub(&msg)),
            Error::SqlNotRead {
                place,
                step,
                file,
                reason,
            } => Error::SqlNotRead {
                place,
                step,
                file,
                reason: self.scrub(&reason),
            },
            Error::NoTokenizer { which, error } => Error::NoTokenizer {
                which,
                error: self.scrub(&error),
            },
            Error::OutputMissing { path, why } => Error::OutputMissing {
                path,
                why: self.scrub(&why),
            },
            Error::Io(source) => Error::Io(scrub_io(source)),
            other => other,
        }
    }
}

/// Drain `reader` line-by-line, scrubbing every complete line (and any trailing partial
/// line at EOF) with `scrubber` before invoking `on_chunk`.
///
/// Lines longer than [`MAX_STREAM_LINE_BYTES`] without a newline are scrubbed as a whole,
/// flushing the safe prefix while keeping an overlap tail of `max_pattern_len() - 1` bytes
/// (and any trailing incomplete UTF-8 sequence) so a secret straddling a read boundary is
/// never split across flush chunks.
pub(crate) fn stream_scrubbed<R: Read>(
    reader: R,
    scrubber: &SecretScrubber,
    on_chunk: impl FnMut(&[u8]),
) {
    stream_scrubbed_with(
        reader,
        scrubber.max_pattern_len(),
        scrubber.is_empty(),
        |text| scrubber.scrub(text),
        on_chunk,
    );
}

fn stream_scrubbed_with<R: Read>(
    mut reader: R,
    max_pattern_len: usize,
    passthrough: bool,
    mut scrub_fn: impl FnMut(&str) -> String,
    mut on_chunk: impl FnMut(&[u8]),
) {
    let mut buf = [0u8; 8192];
    if passthrough {
        loop {
            match reader.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => on_chunk(&buf[..n]),
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
        return;
    }

    let mut pending: Vec<u8> = Vec::new();
    let overlap = max_pattern_len.saturating_sub(1);

    loop {
        match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                pending.extend_from_slice(&buf[..n]);
                // Flush on both `\n` and `\r` so progress bars drawn with carriage returns
                // (`uv`, `pip`, `curl`, `dlt`) continue to stream live while still scrubbing
                // every segment whole.
                while let Some(end) = pending.iter().position(|b| *b == b'\n' || *b == b'\r') {
                    let line: Vec<u8> = pending.drain(..=end).collect();
                    let text = String::from_utf8_lossy(&line);
                    let scrubbed = scrub_fn(&text);
                    on_chunk(scrubbed.as_bytes());
                }
                if pending.len() >= MAX_STREAM_LINE_BYTES {
                    let complete_end = match std::str::from_utf8(&pending) {
                        Ok(_) => pending.len(),
                        Err(e) if e.error_len().is_none() => e.valid_up_to(),
                        Err(_) => pending.len(),
                    };
                    if complete_end > 0 {
                        let text = String::from_utf8_lossy(&pending[..complete_end]);
                        let scrubbed = scrub_fn(&text);
                        let mut split = scrubbed.len().saturating_sub(overlap);
                        while split > 0 && !scrubbed.is_char_boundary(split) {
                            split -= 1;
                        }
                        if split > 0 {
                            on_chunk(&scrubbed.as_bytes()[..split]);
                            let mut next = Vec::with_capacity(
                                (scrubbed.len() - split) + (pending.len() - complete_end),
                            );
                            next.extend_from_slice(&scrubbed.as_bytes()[split..]);
                            next.extend_from_slice(&pending[complete_end..]);
                            pending = next;
                        }
                    }
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }

    if !pending.is_empty() {
        let text = String::from_utf8_lossy(&pending);
        let scrubbed = scrub_fn(&text);
        on_chunk(scrubbed.as_bytes());
    }
}

/// Optional pre-scrub transformation (for example SQL prelude escaped forms) applied ahead
/// of [`SecretScrubber`] on each flushed chunk of [`ScrubbedStdout`].
pub(crate) type PreScrubFn = Box<dyn Fn(&str) -> String + Send + 'static>;

/// A child process's piped stdout, streamed line-by-line to this process's stdout
/// through a [`SecretScrubber`] on a background reader thread.
///
/// Piping stdout when a run carries sensitive secrets means child processes see a non-TTY
/// stdout (changing child buffering and TTY-gated progress bars); callers set
/// `PYTHONUNBUFFERED=1` when unset so Python steps continue to flush promptly.
pub(crate) struct ScrubbedStdout {
    done: Option<std::sync::mpsc::Receiver<()>>,
}

impl ScrubbedStdout {
    /// Take `child`'s piped stdout and begin streaming scrubbed lines to `std::io::stdout()`.
    pub(crate) fn start(child: &mut std::process::Child, scrubber: SecretScrubber) -> Self {
        Self::start_with_transform(child, scrubber, 0, None)
    }

    /// Like [`Self::start`], applying an optional `pre_scrub` pass (such as SQL prelude
    /// forms, whose longest pattern length is `pre_max_len`) ahead of `scrubber` on each
    /// flushed chunk.
    pub(crate) fn start_with_transform(
        child: &mut std::process::Child,
        scrubber: SecretScrubber,
        pre_max_len: usize,
        pre_scrub: Option<PreScrubFn>,
    ) -> Self {
        let Some(pipe) = child.stdout.take() else {
            return Self { done: None };
        };
        let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
        let max_len = scrubber.max_pattern_len().max(pre_max_len);
        let passthrough = scrubber.is_empty() && pre_scrub.is_none();
        std::thread::spawn(move || {
            stream_scrubbed_with(
                pipe,
                max_len,
                passthrough,
                |text| {
                    if let Some(ref pre) = pre_scrub {
                        let first = pre(text);
                        scrubber.scrub(&first)
                    } else {
                        scrubber.scrub(text)
                    }
                },
                |bytes| {
                    let mut out = std::io::stdout().lock();
                    let _ = std::io::Write::write_all(&mut out, bytes);
                    let _ = std::io::Write::flush(&mut out);
                },
            );
            let _ = done_tx.send(());
        });
        Self {
            done: Some(done_rx),
        }
    }

    /// Wait up to `timeout` for the background stdout reader thread to flush and close.
    pub(crate) fn wait(self, timeout: std::time::Duration) {
        if let Some(done) = self.done {
            let _ = done.recv_timeout(timeout);
        }
    }
}

/// Ambient connection environment variables (such as `PGPASSWORD`) that are superseded by
/// explicit `connections.<name>.credentials` declarations on every connection of that type
/// in `manifest`. A connection that names its own password never reads `PGPASSWORD`, so a
/// common value left in `.env` (like `PGPASSWORD=postgres`) is not treated as a run secret.
fn superseded_ambient_connection_vars(manifest: &Manifest) -> HashSet<&'static str> {
    use crate::connection::{ConnectionType, ambient_secret_env_vars, ambient_secret_slot};
    let mut active_ambient: HashSet<&'static str> = HashSet::new();
    let mut superseded: HashSet<&'static str> = HashSet::new();

    if let Some(kind) = ConnectionType::from_engine_name(&manifest.engine) {
        active_ambient.extend(ambient_secret_env_vars(kind).iter().copied());
    }
    for conn in manifest.connections.values() {
        for &var in ambient_secret_env_vars(conn.r#type) {
            if conn.credentials.contains_key(ambient_secret_slot(var)) {
                superseded.insert(var);
            } else {
                active_ambient.insert(var);
            }
        }
    }
    superseded.retain(|var| !active_ambient.contains(var));
    superseded
}

/// Remove every declared secret environment variable from `cmd` before re-injecting only
/// the subset explicitly declared for that step.
pub(crate) fn strip_secret_vars(cmd: &mut std::process::Command, vars: &BTreeSet<String>) {
    for var in vars {
        cmd.env_remove(var);
    }
}

/// Union of every secret environment-variable name referenced anywhere in `manifest`,
/// stripped from every child process spawned during a run before per-step re-injection.
pub(crate) fn all_declared_secret_vars(manifest: &Manifest) -> Result<BTreeSet<String>> {
    Ok(required_secrets(manifest)?
        .into_iter()
        .map(|d| d.env_var)
        .collect())
}

/// One missing required secret and the consumers that need it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MissingSecret {
    pub env_var: String,
    pub consumers: Vec<String>,
}

impl MissingSecret {
    pub(crate) fn format_line(&self) -> String {
        if self.consumers.is_empty() {
            self.env_var.clone()
        } else {
            format!("{} (needed by {})", self.env_var, self.consumers.join(", "))
        }
    }
}

/// Consumer entry inside `arc secrets check --json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct SecretCheckConsumer {
    #[serde(rename = "where")]
    pub where_used: String,
    pub slot: String,
    pub group_hint: Option<String>,
}

/// One secret status row inside `arc secrets check --json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct SecretCheckEntry {
    pub env_var: String,
    pub required: bool,
    pub sensitive: bool,
    pub present: bool,
    pub source: Option<SecretSourceKind>,
    pub consumers: Vec<SecretCheckConsumer>,
}

/// Output of `arc secrets check` (serialised directly for `--json`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct SecretsCheckReport {
    pub protocol: String,
    pub target: Option<String>,
    pub runnable_only: bool,
    pub secrets: Vec<SecretCheckEntry>,
    pub missing_required: Vec<String>,
}

fn format_consumer_where(c: &SecretConsumer) -> String {
    match c.kind.as_str() {
        "step" | "operator" => format!("step:{}", c.step_name),
        "hook" => format!(
            "hook:{}",
            c.step_name.strip_prefix("hooks.").unwrap_or(&c.step_name)
        ),
        "connection" => format!(
            "connection:{}",
            c.step_name
                .strip_prefix("connections.")
                .unwrap_or(&c.step_name)
        ),
        "service_secret" => format!(
            "secret:{}",
            c.step_name.strip_prefix("secrets.").unwrap_or(&c.step_name)
        ),
        "notify" => "notify".to_string(),
        _ => c.step_name.clone(),
    }
}

fn format_consumer_human(c: &SecretConsumer) -> String {
    match c.kind.as_str() {
        "step" | "operator" => format!("step '{}'", c.step_name),
        "hook" => format!(
            "hook '{}'",
            c.step_name.strip_prefix("hooks.").unwrap_or(&c.step_name)
        ),
        "connection" => format!(
            "connection '{}'",
            c.step_name
                .strip_prefix("connections.")
                .unwrap_or(&c.step_name)
        ),
        "service_secret" => format!(
            "secret '{}'",
            c.step_name.strip_prefix("secrets.").unwrap_or(&c.step_name)
        ),
        "notify" => "notify".to_string(),
        _ => c.step_name.clone(),
    }
}

/// Collect declared secrets for either the whole manifest (`runnable_steps == None`) or only
/// runnable steps + hooks + active connections + notify (`runnable_steps == Some(...)`),
/// folding in `publish: required` on `ducklake_write@1` steps.
///
/// Shared by both `arc run`'s pre-run check and `arc secrets check [--runnable]` so they
/// agree on every step and variable.
pub(crate) fn collect_secrets_for_run(
    manifest: &Manifest,
    runnable_steps: Option<&HashSet<String>>,
    publish: bool,
) -> Result<Vec<DeclaredSecret>> {
    collect_secrets_for_run_connections(manifest, runnable_steps, None, publish)
}

/// Like [`collect_secrets_for_run`], additionally filtering `connections.<name>.credentials`
/// to the connections named by `active_connections` when provided.
pub(crate) fn collect_secrets_for_run_connections(
    manifest: &Manifest,
    runnable_steps: Option<&HashSet<String>>,
    active_connections: Option<&crate::connection::Needs>,
    publish: bool,
) -> Result<Vec<DeclaredSecret>> {
    collect_secrets(
        manifest,
        runnable_steps,
        active_connections,
        publish,
        crate::operator::required_secrets_for,
    )
}

/// Fail fast before step 1 with [`Error::MissingSecrets`] if any required secret for
/// `runnable_steps`, lifecycle hooks, or active connections is unset or empty.
pub(crate) fn check_missing_secrets(
    manifest: &Manifest,
    runnable_steps: &HashSet<String>,
    active_connections: Option<&crate::connection::Needs>,
    publish: bool,
    resolver: &SecretResolver,
) -> Result<()> {
    let declared = collect_secrets_for_run_connections(
        manifest,
        Some(runnable_steps),
        active_connections,
        publish,
    )?;
    let mut missing = Vec::new();
    for secret in declared {
        if !secret.required {
            continue;
        }
        if resolver.resolve(&secret.env_var).is_none() {
            let mut consumers = Vec::new();
            for c in &secret.consumers {
                let label = format_consumer_human(c);
                if !consumers.contains(&label) {
                    consumers.push(label);
                }
            }
            missing.push(
                MissingSecret {
                    env_var: secret.env_var,
                    consumers,
                }
                .format_line(),
            );
        }
    }
    if missing.is_empty() {
        Ok(())
    } else {
        Err(Error::MissingSecrets { missing })
    }
}

/// Build the report for `arc secrets check`. Never records or prints secret values.
pub(crate) fn build_secrets_check_report(
    manifest: &Manifest,
    runnable_steps: Option<&HashSet<String>>,
    active_connections: Option<&crate::connection::Needs>,
    runnable_only: bool,
    publish: bool,
    resolver: &SecretResolver,
) -> Result<SecretsCheckReport> {
    let declared =
        collect_secrets_for_run_connections(manifest, runnable_steps, active_connections, publish)?;
    let mut entries = Vec::with_capacity(declared.len());
    let mut missing_required = Vec::new();

    for secret in declared {
        let resolved = resolver.resolve(&secret.env_var);
        let present = resolved.is_some();
        let source = resolved.map(|(_, kind)| kind);
        if secret.required && !present {
            missing_required.push(secret.env_var.clone());
        }
        let consumers = secret
            .consumers
            .iter()
            .map(|c| SecretCheckConsumer {
                where_used: format_consumer_where(c),
                slot: c.slot.clone(),
                group_hint: c.group_hint.clone(),
            })
            .collect();
        entries.push(SecretCheckEntry {
            env_var: secret.env_var,
            required: secret.required,
            sensitive: secret.sensitive,
            present,
            source,
            consumers,
        });
    }

    Ok(SecretsCheckReport {
        protocol: manifest.name.clone(),
        target: manifest.selected_target.clone(),
        runnable_only,
        secrets: entries,
        missing_required,
    })
}

fn record_required_extension(
    extensions: &mut Vec<RequiredSecretExtension>,
    ext_name: &str,
    ext_repo: &str,
    secret_name: &str,
) {
    if let Some(existing) = extensions.iter_mut().find(|e| e.name == ext_name) {
        if !existing.secrets.iter().any(|s| s == secret_name) {
            existing.secrets.push(secret_name.to_string());
        }
    } else {
        extensions.push(RequiredSecretExtension {
            name: ext_name.to_string(),
            repository: ext_repo.to_string(),
            secrets: vec![secret_name.to_string()],
        });
    }
}

fn quote_sql_string(value: &str) -> Result<String> {
    if value.as_bytes().contains(&0) {
        return Err(Error::ManifestValidation(
            "secret value cannot contain a NUL byte".to_string(),
        ));
    }
    Ok(format!("'{}'", value.replace('\'', "''")))
}

fn quote_sql_ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

fn push_unique(list: &mut Vec<String>, value: String) {
    if !list.contains(&value) {
        list.push(value);
    }
}

/// Build DuckDB `INSTALL`, `LOAD`, and `CREATE TEMP SECRET` statements for the named
/// top-level `secrets:` entries in `manifest`.
///
/// Pure function: performs no filesystem or network I/O and resolves environment variables
/// strictly through `lookup`. Empty strings returned by `lookup` count as unset.
///
/// Emits `LOAD <ext>;` immediately before the first `CREATE TEMP SECRET` statement that
/// relies on `<ext>`, so the prelude works even when `autoload_known_extensions = false`.
/// Skips `INSTALL <ext>` whenever `opts.include_install` is false or `<ext>` is present in
/// `opts.statically_linked`.
pub fn build_secret_prelude(
    manifest: &Manifest,
    secret_names: &[String],
    opts: &SecretPreludeOptions,
    lookup: &dyn Fn(&str) -> Option<String>,
) -> Result<SecretPrelude> {
    let mut prelude = SecretPrelude::default();
    let mut seen_secrets: BTreeSet<&str> = BTreeSet::new();
    let mut installed_exts: BTreeSet<&str> = BTreeSet::new();
    let mut loaded_exts: BTreeSet<&str> = BTreeSet::new();

    for name in secret_names {
        if !seen_secrets.insert(name.as_str()) {
            continue;
        }
        let Some(secret) = manifest.secrets.get(name) else {
            return Err(Error::ManifestValidation(format!(
                "unknown top-level secret '{name}'"
            )));
        };
        validate_service_secret(name, secret)?;

        let desc = secret.r#type.descriptor();
        record_required_extension(
            &mut prelude.required_extensions,
            desc.extension_name,
            desc.extension_repo,
            name,
        );

        let is_static = opts
            .statically_linked
            .iter()
            .any(|ext| ext.eq_ignore_ascii_case(desc.extension_name));
        if opts.include_install && !is_static && installed_exts.insert(desc.extension_name) {
            let stmt = if desc.extension_repo == "core" {
                format!("INSTALL {};", desc.extension_name)
            } else {
                format!(
                    "INSTALL {} FROM {};",
                    desc.extension_name, desc.extension_repo
                )
            };
            prelude.install_statements.push(stmt);
        }

        // Resolve all declared env slots for this secret.
        let mut resolved: BTreeMap<&str, String> = BTreeMap::new();
        let mut secret_missing = false;
        for (slot, env_var) in &secret.env {
            let value = lookup(env_var).filter(|v| !v.trim().is_empty());
            match value {
                Some(val) => {
                    let sensitive = secret
                        .r#type
                        .slot_spec(slot)
                        .map(|s| s.sensitive)
                        .unwrap_or_else(|| is_secret_key(slot));
                    if sensitive {
                        push_unique(&mut prelude.secret_values, val.clone());
                    }
                    resolved.insert(slot.as_str(), val);
                }
                None => {
                    if secret.slot_is_required(slot) {
                        push_unique(&mut prelude.missing, env_var.clone());
                        secret_missing = true;
                    }
                }
            }
        }
        if secret_missing {
            continue;
        }

        let (stmt, extra_sensitive) = build_single_secret_sql(name, secret, &resolved)?;
        for extra in extra_sensitive {
            push_unique(&mut prelude.secret_values, extra);
        }

        if loaded_exts.insert(desc.extension_name) {
            prelude
                .secret_statements
                .push(format!("LOAD {};", desc.extension_name));
        }
        prelude.secret_statements.push(stmt);
    }

    Ok(prelude)
}

/// Build one `CREATE TEMP SECRET <name> (...);` statement and any derived sensitive strings
/// (such as a Base64-encoded Basic auth header or synthesised Azure connection string).
fn build_single_secret_sql(
    name: &str,
    secret: &ServiceSecret,
    resolved: &BTreeMap<&str, String>,
) -> Result<(String, Vec<String>)> {
    let mut clauses: Vec<String> = Vec::new();
    let mut extra_sensitive: Vec<String> = Vec::new();

    match secret.r#type {
        ServiceSecretType::Ai => {
            clauses.push("TYPE duckdb_ai".to_string());
            if let Some(ref provider) = secret.provider {
                clauses.push(format!("AI_PROVIDER {}", quote_sql_string(provider)?));
            }
            if let Some(api_key) = resolved.get("api_key") {
                clauses.push(format!("API_KEY {}", quote_sql_string(api_key)?));
            }
            if let Some(ref endpoint) = secret.endpoint {
                clauses.push(format!("BASE_URL {}", quote_sql_string(endpoint)?));
            }
            if let Some(model) = secret.options.get("model") {
                clauses.push(format!("MODEL {}", quote_sql_string(model)?));
            }
        }
        ServiceSecretType::S3 => {
            clauses.push("TYPE s3".to_string());
            if let Some(ref provider) = secret.provider {
                clauses.push(format!("PROVIDER {provider}"));
            }
            if let Some(key_id) = resolved.get("key_id") {
                clauses.push(format!("KEY_ID {}", quote_sql_string(key_id)?));
            }
            if let Some(sec) = resolved.get("secret") {
                clauses.push(format!("SECRET {}", quote_sql_string(sec)?));
            }
            if let Some(tok) = resolved.get("session_token") {
                clauses.push(format!("SESSION_TOKEN {}", quote_sql_string(tok)?));
            }
            if let Some(region) = resolved.get("region").or(secret.region.as_ref()) {
                clauses.push(format!("REGION {}", quote_sql_string(region)?));
            }
            if let Some(endpoint) = resolved.get("endpoint").or(secret.endpoint.as_ref()) {
                clauses.push(format!("ENDPOINT {}", quote_sql_string(endpoint)?));
            }
            append_s3_options(&mut clauses, &secret.options)?;
        }
        ServiceSecretType::R2 => {
            clauses.push("TYPE r2".to_string());
            if let Some(ref provider) = secret.provider {
                clauses.push(format!("PROVIDER {provider}"));
            }
            if let Some(key_id) = resolved.get("key_id") {
                clauses.push(format!("KEY_ID {}", quote_sql_string(key_id)?));
            }
            if let Some(sec) = resolved.get("secret") {
                clauses.push(format!("SECRET {}", quote_sql_string(sec)?));
            }
            if let Some(account_id) = resolved.get("account_id").or(secret.account_id.as_ref()) {
                clauses.push(format!("ACCOUNT_ID {}", quote_sql_string(account_id)?));
            }
            if let Some(tok) = resolved.get("session_token") {
                clauses.push(format!("SESSION_TOKEN {}", quote_sql_string(tok)?));
            }
            if let Some(region) = resolved.get("region").or(secret.region.as_ref()) {
                clauses.push(format!("REGION {}", quote_sql_string(region)?));
            }
            if let Some(endpoint) = resolved.get("endpoint").or(secret.endpoint.as_ref()) {
                clauses.push(format!("ENDPOINT {}", quote_sql_string(endpoint)?));
            }
            append_s3_options(&mut clauses, &secret.options)?;
        }
        ServiceSecretType::Gcs => {
            clauses.push("TYPE gcs".to_string());
            if let Some(ref provider) = secret.provider {
                clauses.push(format!("PROVIDER {provider}"));
            }
            if let Some(key_id) = resolved.get("key_id") {
                clauses.push(format!("KEY_ID {}", quote_sql_string(key_id)?));
            }
            if let Some(sec) = resolved.get("secret") {
                clauses.push(format!("SECRET {}", quote_sql_string(sec)?));
            }
            if let Some(region) = resolved.get("region").or(secret.region.as_ref()) {
                clauses.push(format!("REGION {}", quote_sql_string(region)?));
            }
            if let Some(endpoint) = resolved.get("endpoint").or(secret.endpoint.as_ref()) {
                clauses.push(format!("ENDPOINT {}", quote_sql_string(endpoint)?));
            }
            append_s3_options(&mut clauses, &secret.options)?;
        }
        ServiceSecretType::Azure => {
            clauses.push("TYPE azure".to_string());
            let account_name = resolved
                .get("account_name")
                .or_else(|| secret.options.get("account_name"));
            if let Some(conn) = resolved.get("connection_string") {
                if let Some(ref provider) = secret.provider {
                    clauses.push(format!("PROVIDER {provider}"));
                }
                clauses.push(format!("CONNECTION_STRING {}", quote_sql_string(conn)?));
            } else if let Some(account_key) = resolved.get("account_key") {
                let acct = account_name.ok_or_else(|| {
                    Error::ManifestValidation(format!(
                        "secrets.{name}: missing account_name for Azure account_key"
                    ))
                })?;
                let suffix = secret
                    .options
                    .get("endpoint_suffix")
                    .map(String::as_str)
                    .unwrap_or("core.windows.net");
                let mut conn = format!(
                    "DefaultEndpointsProtocol=https;AccountName={acct};AccountKey={account_key};EndpointSuffix={suffix}"
                );
                if let Some(endpoint) = resolved.get("endpoint").or(secret.endpoint.as_ref()) {
                    conn.push_str(&format!(";BlobEndpoint={endpoint}"));
                }
                extra_sensitive.push(conn.clone());
                clauses.push(format!("CONNECTION_STRING {}", quote_sql_string(&conn)?));
            } else if let Some(bearer) = resolved.get("bearer_token") {
                clauses.push("PROVIDER access_token".to_string());
                clauses.push(format!("ACCESS_TOKEN {}", quote_sql_string(bearer)?));
                if let Some(acct) = account_name {
                    clauses.push(format!("ACCOUNT_NAME {}", quote_sql_string(acct)?));
                }
            } else if let (Some(tenant), Some(client_id), Some(client_secret)) = (
                resolved.get("tenant_id"),
                resolved.get("client_id"),
                resolved.get("client_secret"),
            ) {
                clauses.push("PROVIDER service_principal".to_string());
                clauses.push(format!("TENANT_ID {}", quote_sql_string(tenant)?));
                clauses.push(format!("CLIENT_ID {}", quote_sql_string(client_id)?));
                clauses.push(format!(
                    "CLIENT_SECRET {}",
                    quote_sql_string(client_secret)?
                ));
                if let Some(acct) = account_name {
                    clauses.push(format!("ACCOUNT_NAME {}", quote_sql_string(acct)?));
                }
            }
            if let Some(proxy) = secret.options.get("http_proxy") {
                clauses.push(format!("HTTP_PROXY {}", quote_sql_string(proxy)?));
            }
        }
        ServiceSecretType::Http => {
            clauses.push("TYPE http".to_string());
            if let Some(bearer) = resolved.get("bearer_token") {
                clauses.push(format!("BEARER_TOKEN {}", quote_sql_string(bearer)?));
            }
            let mut extra_headers: BTreeMap<String, String> = BTreeMap::new();
            if let (Some(user), Some(pass)) = (resolved.get("username"), resolved.get("password")) {
                let encoded =
                    base64::engine::general_purpose::STANDARD.encode(format!("{user}:{pass}"));
                let header_val = format!("Basic {encoded}");
                extra_sensitive.push(encoded);
                extra_sensitive.push(header_val.clone());
                extra_headers.insert("Authorization".to_string(), header_val);
            }
            if let Some(header_value) = resolved.get("header_value")
                && let Some(header_name) = secret.options.get("header_name")
            {
                extra_headers.insert(header_name.clone(), header_value.clone());
            }
            if !extra_headers.is_empty() {
                let mut pairs = Vec::with_capacity(extra_headers.len());
                for (k, v) in &extra_headers {
                    pairs.push(format!(
                        "{}: {}",
                        quote_sql_string(k)?,
                        quote_sql_string(v)?
                    ));
                }
                clauses.push(format!("EXTRA_HTTP_HEADERS MAP {{{}}}", pairs.join(", ")));
            }
            if let Some(proxy) = secret.options.get("http_proxy") {
                clauses.push(format!("HTTP_PROXY {}", quote_sql_string(proxy)?));
            }
        }
        ServiceSecretType::Huggingface => {
            clauses.push("TYPE huggingface".to_string());
            if let Some(token) = resolved.get("token") {
                clauses.push(format!("TOKEN {}", quote_sql_string(token)?));
            }
        }
        ServiceSecretType::Bearer => {
            clauses.push("TYPE http".to_string());
            if let Some(token) = resolved.get("token") {
                clauses.push(format!("BEARER_TOKEN {}", quote_sql_string(token)?));
            }
            if let Some(proxy) = secret.options.get("http_proxy") {
                clauses.push(format!("HTTP_PROXY {}", quote_sql_string(proxy)?));
            }
        }
    }

    if let Some(ref scope) = secret.scope {
        clauses.push(format!("SCOPE {}", quote_sql_string(scope)?));
    }

    Ok((
        format!(
            "CREATE TEMP SECRET {} ({});",
            quote_sql_ident(name),
            clauses.join(", ")
        ),
        extra_sensitive,
    ))
}

fn append_s3_options(clauses: &mut Vec<String>, options: &BTreeMap<String, String>) -> Result<()> {
    if let Some(url_style) = options.get("url_style") {
        clauses.push(format!("URL_STYLE {}", quote_sql_string(url_style)?));
    }
    if let Some(use_ssl) = options.get("use_ssl") {
        clauses.push(format!("USE_SSL {use_ssl}"));
    }
    if let Some(compat) = options.get("url_compatibility_mode") {
        clauses.push(format!("URL_COMPATIBILITY_MODE {compat}"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manifest_parses_top_level_service_secrets_and_step_opt_in() {
        let yaml = r#"
name: secrets_demo
secrets:
  openai:
    type: ai
    provider: openai
    endpoint: https://api.openai.com/v1
    options:
      model: gpt-4o
    env:
      api_key: OPENAI_API_KEY
  private_lake:
    type: s3
    scope: s3://my-bucket/
    region: us-west-2
    options:
      url_style: path
      use_ssl: "true"
    env:
      key_id: LAKE_KEY_ID
      secret: LAKE_SECRET
      session_token: LAKE_SESSION_TOKEN
  r2_store:
    type: r2
    scope: r2://my-r2/
    account_id: acct123
    env:
      key_id: R2_KEY
      secret: R2_SECRET
  gcs_store:
    type: gcs
    env:
      key_id: GCS_KEY
      secret: GCS_SECRET
  az_store:
    type: azure
    env:
      connection_string: AZ_CONN
  http_hdr:
    type: http
    scope: https://api.example.com/
    options:
      header_name: X-API-Key
    env:
      header_value: EXAMPLE_API_KEY
  hf_hub:
    type: huggingface
    env:
      token: HF_TOKEN
  sheets_api:
    type: bearer
    scope: https://sheets.googleapis.com/
    env:
      token: GOOGLE_SHEETS_TOKEN
hooks:
  on_init:
    name: init_sql
    sql: sql/init.sql
    secrets: [private_lake]
  on_exit:
    name: exit_cmd
    command: echo done
    secrets: [EXIT_HOOK_TOKEN]
steps:
  - name: query_lake
    sql: models/query.sql
    secrets: [private_lake, sheets_api]
  - name: quality_check
    check: checks/valid.sql
    risk: bad rows leak downstream
    secrets: [private_lake]
  - name: row_metric
    measure: measures/rows.sql
    secrets: [private_lake]
  - name: shell_step
    command: echo ok
    secrets: [CMD_TOKEN]
  - name: python_step
    op: uv@1
    secrets: [UV_API_KEY]
    with:
      script: scripts/run.py
      sha256: "0000000000000000000000000000000000000000000000000000000000000000"
      reads: [build/in.parquet]
      produces: [build/out.parquet]
"#;
        let manifest = Manifest::from_yaml_str(yaml).expect("valid manifest with all secret types");
        assert_eq!(manifest.secrets.len(), 8);
        assert_eq!(manifest.secrets["openai"].r#type, ServiceSecretType::Ai);
        assert_eq!(
            manifest.secrets["private_lake"].r#type,
            ServiceSecretType::S3
        );
        assert_eq!(manifest.secrets["r2_store"].r#type, ServiceSecretType::R2);
        assert_eq!(manifest.secrets["gcs_store"].r#type, ServiceSecretType::Gcs);
        assert_eq!(
            manifest.secrets["az_store"].r#type,
            ServiceSecretType::Azure
        );
        assert_eq!(manifest.secrets["http_hdr"].r#type, ServiceSecretType::Http);
        assert_eq!(
            manifest.secrets["hf_hub"].r#type,
            ServiceSecretType::Huggingface
        );
        assert_eq!(
            manifest.secrets["sheets_api"].r#type,
            ServiceSecretType::Bearer
        );
        assert_eq!(
            manifest.top_level_steps()[0].secrets,
            vec!["private_lake", "sheets_api"]
        );
        assert_eq!(manifest.top_level_steps()[3].secrets, vec!["CMD_TOKEN"]);
        assert_eq!(manifest.top_level_steps()[4].secrets, vec!["UV_API_KEY"]);
        assert_eq!(
            manifest.hooks.on_init.as_ref().unwrap().secrets,
            vec!["private_lake"]
        );
        assert_eq!(
            manifest.hooks.on_exit.as_ref().unwrap().secrets,
            vec!["EXIT_HOOK_TOKEN"]
        );
    }

    #[test]
    fn manifest_refuses_inline_secret_values_without_echoing_them() {
        let cases = [
            (
                "sk-live-secret-12345",
                r#"
name: bad_env
secrets:
  openai:
    type: ai
    provider: openai
    env:
      api_key: sk-live-secret-12345
"#,
            ),
            (
                "https://user:pass@host",
                r#"
name: bad_url_in_env
secrets:
  sheets:
    type: bearer
    env:
      token: https://user:pass@host
"#,
            ),
            (
                "sk-live-secret-12345",
                r#"
name: bad_cmd_secret
steps:
  - name: fetch
    command: echo hi
    secrets: [sk-live-secret-12345]
"#,
            ),
            (
                "sk-live-secret-12345",
                r#"
name: bad_inline_field
secrets:
  openai:
    type: ai
    provider: openai
    api_key: sk-live-secret-12345
"#,
            ),
            (
                "sk-live-secret-12345",
                r#"
name: bad_option_secret_key
secrets:
  openai:
    type: ai
    provider: openai
    options:
      api_key: sk-live-secret-12345
    env:
      api_key: OPENAI_API_KEY
"#,
            ),
            (
                "user:pass",
                r#"
name: bad_endpoint_userinfo
secrets:
  lake:
    type: s3
    endpoint: https://user:pass@minio.local
    env:
      key_id: LAKE_KEY
      secret: LAKE_SECRET
"#,
            ),
            (
                "u:pw",
                r#"
name: bad_proxy_userinfo
secrets:
  api:
    type: bearer
    options:
      http_proxy: http://u:pw@proxy.internal:8080
    env:
      token: API_TOKEN
"#,
            ),
            (
                "sk-live-secret-12345",
                r#"
name: bad_scope_query_secret
secrets:
  api:
    type: bearer
    scope: https://api.example.com/?api_key=sk-live-secret-12345
    env:
      token: API_TOKEN
"#,
            ),
        ];

        for (pasted_secret, yaml) in cases {
            let err = Manifest::from_yaml_str(yaml).expect_err("inline secret must be refused");
            let msg = err.to_string();
            assert!(
                !msg.contains(pasted_secret),
                "error message must never echo pasted secret '{pasted_secret}': {msg}"
            );
        }

        // Plain non-secret URLs, bucket prefixes, and proxy hosts without userinfo still pass.
        let clean = r#"
name: clean_non_secret_urls
secrets:
  lake:
    type: s3
    scope: s3://my-bucket/prefix/
    endpoint: https://minio.local:9000
    env:
      key_id: LAKE_KEY
      secret: LAKE_SECRET
  api:
    type: bearer
    scope: https://api.example.com/v1/
    options:
      http_proxy: http://proxy.internal:8080
    env:
      token: API_TOKEN
"#;
        Manifest::from_yaml_str(clean).expect("plain URLs and proxies without userinfo must pass");
    }

    #[test]
    fn an_http_secret_takes_a_header_name_only_when_it_is_a_valid_http_header_name() {
        let manifest = |header_name: &str| {
            format!(
                r#"
name: http_header_name
secrets:
  api:
    type: http
    scope: https://api.example.com/
    options:
      header_name: "{header_name}"
    env:
      header_value: EXAMPLE_API_KEY
"#
            )
        };
        Manifest::from_yaml_str(&manifest("X-API-Key")).expect("a valid header name must pass");
        let err = Manifest::from_yaml_str(&manifest("X API Key"))
            .expect_err("a header name with spaces must be refused")
            .to_string();
        assert!(
            err.contains("options.header_name must be a valid HTTP header name"),
            "{err}"
        );
    }

    #[test]
    fn manifest_refuses_step_secrets_on_typed_operators_and_unknown_sql_secrets() {
        // Typed operator other than uv@1, bun@1 and uvr@1 refuses step.secrets.
        let typed_op = r#"
name: typed_op_secret
steps:
  - name: fetch
    op: http_fetch@1
    secrets: [MY_TOKEN]
    with:
      url: https://example.com/data.csv
      out: build/data.csv
"#;
        let err =
            Manifest::from_yaml_str(typed_op).expect_err("http_fetch must refuse step.secrets");
        assert!(
            err.to_string().contains("typed operator 'http_fetch'"),
            "unexpected error: {err}"
        );

        // Unknown top-level secret on sql step is refused.
        let unknown_sql = r#"
name: unknown_sql_secret
steps:
  - name: q
    sql: models/q.sql
    secrets: [missing]
"#;
        let err = Manifest::from_yaml_str(unknown_sql).expect_err("unknown SQL secret refused");
        assert!(
            err.to_string()
                .contains("unknown top-level secret 'missing'"),
            "unexpected error: {err}"
        );

        // Reserved `__arc_` prefix on top-level secret name is refused.
        let reserved = r#"
name: reserved_secret
secrets:
  __arc_internal:
    type: bearer
    env:
      token: TOK
"#;
        let err = Manifest::from_yaml_str(reserved).expect_err("__arc_ secret name refused");
        assert!(
            err.to_string().contains("__arc_"),
            "unexpected error: {err}"
        );

        // Duplicates in step.secrets are refused on both SQL and command steps.
        let dup_sql = r#"
name: dup_sql
secrets:
  lake:
    type: bearer
    env:
      token: TOK
steps:
  - name: q
    sql: models/q.sql
    secrets: [lake, lake]
"#;
        let err = Manifest::from_yaml_str(dup_sql).expect_err("duplicate SQL secret refused");
        assert!(
            err.to_string().contains("duplicate secret 'lake'"),
            "unexpected error: {err}"
        );

        let dup_cmd = r#"
name: dup_cmd
steps:
  - name: run
    command: echo hi
    secrets: [MY_TOK, MY_TOK]
"#;
        let err = Manifest::from_yaml_str(dup_cmd).expect_err("duplicate command secret refused");
        assert!(
            err.to_string()
                .contains("duplicate secret environment variable 'MY_TOK'"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn build_secret_prelude_emits_load_before_create_temp_secret_and_respects_statically_linked() {
        let yaml = r#"
name: prelude_demo
secrets:
  private_lake:
    type: s3
    scope: s3://my-bucket/
    env:
      key_id: LAKE_KEY_ID
      secret: LAKE_SECRET
      region: AWS_REGION
      endpoint: LAKE_ENDPOINT
  r2_lake:
    type: r2
    env:
      key_id: R2_KEY
      secret: R2_SECRET
      account_id: R2_ACCOUNT_ID
steps:
  - name: q
    sql: models/q.sql
    secrets: [private_lake, r2_lake]
"#;
        let manifest = Manifest::from_yaml_str(yaml).expect("valid manifest");
        let env: BTreeMap<&str, &str> = BTreeMap::from([
            ("LAKE_KEY_ID", "AKIA_TEST_KEY_ID"),
            ("LAKE_SECRET", "super-secret-value-1234"),
            ("AWS_REGION", "us-west-2"),
            ("LAKE_ENDPOINT", "https://lake.example/"),
            ("R2_KEY", "R2_KEY_VAL_1234"),
            ("R2_SECRET", "r2-secret-value-5678"),
            ("R2_ACCOUNT_ID", "acct_987654321"),
        ]);

        let opts = SecretPreludeOptions {
            include_install: true,
            statically_linked: BTreeSet::from(["httpfs".to_string()]),
        };
        let prelude = build_secret_prelude(
            &manifest,
            &["private_lake".to_string(), "r2_lake".to_string()],
            &opts,
            &|k| env.get(k).map(|v| (*v).to_string()),
        )
        .expect("prelude builds");

        // httpfs is statically linked, so install_statements must be empty.
        assert!(
            prelude.install_statements.is_empty(),
            "statically linked extension must not emit INSTALL: {:?}",
            prelude.install_statements
        );
        // LOAD httpfs; must appear immediately before CREATE TEMP SECRET "private_lake" (...).
        assert_eq!(prelude.secret_statements.len(), 3);
        assert_eq!(prelude.secret_statements[0], "LOAD httpfs;");
        assert!(
            prelude.secret_statements[1]
                .starts_with("CREATE TEMP SECRET \"private_lake\" (TYPE s3,"),
            "unexpected statement: {}",
            prelude.secret_statements[1]
        );
        assert!(prelude.secret_statements[1].contains("REGION 'us-west-2'"));
        assert!(prelude.secret_statements[1].contains("ENDPOINT 'https://lake.example/'"));
        assert!(
            prelude.secret_statements[2].starts_with("CREATE TEMP SECRET \"r2_lake\" (TYPE r2,"),
            "unexpected statement: {}",
            prelude.secret_statements[2]
        );
        assert!(prelude.secret_statements[2].contains("ACCOUNT_ID 'acct_987654321'"));

        assert_eq!(
            prelude.required_extensions,
            vec![RequiredSecretExtension {
                name: "httpfs".to_string(),
                repository: "core".to_string(),
                secrets: vec!["private_lake".to_string(), "r2_lake".to_string()],
            }]
        );

        // Sensitive values enter secret_values; non-secret region/endpoint/account_id do not.
        assert!(
            prelude
                .secret_values
                .contains(&"AKIA_TEST_KEY_ID".to_string())
        );
        assert!(
            prelude
                .secret_values
                .contains(&"super-secret-value-1234".to_string())
        );
        assert!(
            prelude
                .secret_values
                .contains(&"R2_KEY_VAL_1234".to_string())
        );
        assert!(
            prelude
                .secret_values
                .contains(&"r2-secret-value-5678".to_string())
        );
        assert!(!prelude.secret_values.contains(&"us-west-2".to_string()));
        assert!(
            !prelude
                .secret_values
                .contains(&"https://lake.example/".to_string())
        );
        assert!(
            !prelude
                .secret_values
                .contains(&"acct_987654321".to_string())
        );
        assert!(prelude.missing.is_empty());

        // When NOT statically linked and include_install = true, INSTALL httpfs; is emitted.
        let non_static = build_secret_prelude(
            &manifest,
            &["private_lake".to_string()],
            &SecretPreludeOptions {
                include_install: true,
                statically_linked: BTreeSet::new(),
            },
            &|k| env.get(k).map(|v| (*v).to_string()),
        )
        .expect("non-static prelude");
        assert_eq!(non_static.install_statements, vec!["INSTALL httpfs;"]);
    }

    #[test]
    fn build_secret_prelude_handles_community_ai_and_missing_values() {
        let yaml = r#"
name: ai_demo
secrets:
  openai:
    type: ai
    provider: openai
    endpoint: https://api.example.com/v1
    options:
      model: gpt-4o
    env:
      api_key: OPENAI_API_KEY
"#;
        let manifest = Manifest::from_yaml_str(yaml).expect("valid manifest");
        let opts = SecretPreludeOptions {
            include_install: true,
            statically_linked: BTreeSet::new(),
        };

        // Missing value is recorded without emitting a broken CREATE TEMP SECRET.
        let missing_prelude =
            build_secret_prelude(&manifest, &["openai".to_string()], &opts, &|_| None)
                .expect("prelude with missing");
        assert_eq!(missing_prelude.missing, vec!["OPENAI_API_KEY"]);
        assert!(missing_prelude.secret_statements.is_empty());
        assert_eq!(
            missing_prelude.install_statements,
            vec!["INSTALL ai FROM community;"]
        );
        assert_eq!(
            missing_prelude.required_extensions,
            vec![RequiredSecretExtension {
                name: "ai".to_string(),
                repository: "community".to_string(),
                secrets: vec!["openai".to_string()],
            }]
        );

        // Present value emits DuckDB v2.0.1 TYPE duckdb_ai with AI_PROVIDER, API_KEY, BASE_URL, MODEL.
        let present = build_secret_prelude(&manifest, &["openai".to_string()], &opts, &|k| {
            (k == "OPENAI_API_KEY").then(|| "sk-test'quoted".to_string())
        })
        .expect("prelude with value");
        assert!(present.missing.is_empty());
        assert_eq!(present.secret_statements[0], "LOAD ai;");
        assert_eq!(
            present.secret_statements[1],
            "CREATE TEMP SECRET \"openai\" (TYPE duckdb_ai, AI_PROVIDER 'openai', API_KEY 'sk-test''quoted', BASE_URL 'https://api.example.com/v1', MODEL 'gpt-4o');"
        );
        assert_eq!(present.secret_values, vec!["sk-test'quoted"]);
    }

    #[test]
    fn build_secret_prelude_executes_against_duckdb_with_autoload_disabled() {
        let yaml = r#"
name: live_duckdb_prelude
secrets:
  basic_api:
    type: http
    scope: https://api.example.com/
    env:
      username: API_USER
      password: API_PASSWORD
  header_api:
    type: http
    scope: https://headers.example.com/
    options:
      header_name: X-API-Key
    env:
      header_value: HEADER_KEY
  bearer_api:
    type: bearer
    scope: https://sheets.googleapis.com/
    env:
      token: SHEETS_TOKEN
"#;
        let manifest = Manifest::from_yaml_str(yaml).expect("valid manifest");
        let env: BTreeMap<&str, &str> = BTreeMap::from([
            ("API_USER", "alice"),
            ("API_PASSWORD", "s3cr3t'pass"),
            ("HEADER_KEY", "hdr-secret-9999"),
            ("SHEETS_TOKEN", "tok-12345678"),
        ]);
        let prelude = build_secret_prelude(
            &manifest,
            &[
                "basic_api".to_string(),
                "header_api".to_string(),
                "bearer_api".to_string(),
            ],
            &SecretPreludeOptions {
                include_install: false,
                statically_linked: BTreeSet::new(),
            },
            &|k| env.get(k).map(|v| (*v).to_string()),
        )
        .expect("prelude builds");

        assert!(prelude.missing.is_empty());
        assert_eq!(prelude.secret_statements[0], "LOAD httpfs;");
        assert_eq!(prelude.secret_statements.len(), 4);
        assert!(!prelude.secret_values.contains(&"alice".to_string()));
        assert!(prelude.secret_values.contains(&"s3cr3t'pass".to_string()));
        assert!(
            prelude
                .secret_values
                .contains(&"hdr-secret-9999".to_string())
        );
        assert!(prelude.secret_values.contains(&"tok-12345678".to_string()));

        // Execute the generated `CREATE TEMP SECRET` statements directly against in-process
        // DuckDB with `autoload_known_extensions = false` (DuckDB registers `TYPE http` built-in,
        // so this always runs and asserts in offline CI without skipping).
        let conn = crate::scratch_duckdb::open_in_memory().expect("open in-memory duckdb");
        conn.execute_batch("SET autoload_known_extensions = false;")
            .expect("disable autoload");
        let create_batch = prelude.secret_statements[1..].join("\n");
        conn.execute_batch(&create_batch)
            .unwrap_or_else(|e| panic!("prelude failed against DuckDB:\n{create_batch}\nerr: {e}"));
        let count: i64 = conn
            .query_row(
                "SELECT count(*) FROM duckdb_secrets() WHERE name IN ('basic_api', 'header_api', 'bearer_api')",
                [],
                |row| row.get(0),
            )
            .expect("query duckdb_secrets");
        assert_eq!(count, 3);
    }

    #[test]
    fn required_secrets_collects_and_deduplicates_across_manifest() {
        let yaml = r#"
name: discovery_demo
secrets:
  lake:
    type: s3
    env:
      key_id: SHARED_KEY
      secret: LAKE_SECRET
      session_token: LAKE_SESSION_TOKEN
      region: AWS_REGION
  unused_bearer:
    type: bearer
    env:
      token: UNUSED_TOKEN
notify:
  webhook: NOTIFY_WEBHOOK
  secret: SHARED_KEY
hooks:
  on_exit:
    name: notify_extra
    command: echo done
    secrets: [HOOK_SECRET]
steps:
  - name: load_lake
    sql: models/load.sql
    secrets: [lake]
  - name: fetch_api
    command: echo fetch
    secrets: [CMD_SECRET]
  - name: run_op
    op: parquet_export@1
    with:
      input: t
      dest: build/t.parquet
"#;
        let manifest = Manifest::from_yaml_str(yaml).expect("valid manifest");
        let discovered = collect_secrets(&manifest, None, None, false, |op_ref, _| {
            assert_eq!(op_ref, "parquet_export@1");
            Ok(vec![
                // Non-sensitive endpoint + shared key (marked non-required here, must stay required
                // because `load_lake` required it).
                SecretRequirement {
                    env_var: "SHARED_KEY".to_string(),
                    slot: "key_id".to_string(),
                    group_kind: Some("s3_r2".to_string()),
                    required: false,
                    sensitive: false,
                },
                SecretRequirement {
                    env_var: "OP_ENDPOINT".to_string(),
                    slot: "endpoint".to_string(),
                    group_kind: Some("s3_r2".to_string()),
                    required: false,
                    sensitive: false,
                },
                SecretRequirement {
                    env_var: "OP_ENC_KEY".to_string(),
                    slot: "encryption_key".to_string(),
                    group_kind: None,
                    required: true,
                    sensitive: true,
                },
            ])
        })
        .expect("discovery succeeds");

        let vars: Vec<&str> = discovered.iter().map(|d| d.env_var.as_str()).collect();
        assert_eq!(
            vars,
            vec![
                "SHARED_KEY",
                "AWS_REGION",
                "LAKE_SECRET",
                "LAKE_SESSION_TOKEN",
                "CMD_SECRET",
                "OP_ENDPOINT",
                "OP_ENC_KEY",
                "HOOK_SECRET",
                "UNUSED_TOKEN",
                "NOTIFY_WEBHOOK",
            ]
        );

        let by_var: BTreeMap<&str, &DeclaredSecret> =
            discovered.iter().map(|d| (d.env_var.as_str(), d)).collect();

        // Conservative merge: SHARED_KEY is required & sensitive across load_lake, run_op, and notify.
        let shared = by_var["SHARED_KEY"];
        assert!(shared.required);
        assert!(shared.sensitive);
        assert_eq!(shared.consumers.len(), 3);
        assert_eq!(shared.consumers[0].step_name, "load_lake");
        assert_eq!(shared.consumers[1].step_name, "run_op");
        assert_eq!(shared.consumers[2].step_name, "notify");

        // Optional non-sensitive config slot.
        assert!(!by_var["AWS_REGION"].required);
        assert!(!by_var["AWS_REGION"].sensitive);
        assert!(!by_var["OP_ENDPOINT"].required);
        assert!(!by_var["OP_ENDPOINT"].sensitive);

        // Optional sensitive slots.
        assert!(!by_var["LAKE_SESSION_TOKEN"].required);
        assert!(by_var["LAKE_SESSION_TOKEN"].sensitive);
        assert!(!by_var["NOTIFY_WEBHOOK"].required);
        assert!(by_var["NOTIFY_WEBHOOK"].sensitive);
        assert!(!by_var["UNUSED_TOKEN"].required);
        assert!(by_var["UNUSED_TOKEN"].sensitive);

        // Required sensitive slots.
        assert!(by_var["CMD_SECRET"].required);
        assert!(by_var["CMD_SECRET"].sensitive);
        assert!(by_var["OP_ENC_KEY"].required);
        assert!(by_var["OP_ENC_KEY"].sensitive);
        assert!(by_var["HOOK_SECRET"].required);
        assert!(by_var["HOOK_SECRET"].sensitive);
    }

    #[test]
    fn manifest_secret_extensions_checks_only_referenced_sql_secrets_and_refuses_credential_chain()
    {
        let yaml = r#"
name: ext_scope_demo
secrets:
  unused_ai:
    type: ai
    provider: openai
    env:
      api_key: OPENAI_API_KEY
  active_lake:
    type: s3
    env:
      key_id: LAKE_KEY
      secret: LAKE_SECRET
steps:
  - name: query
    sql: models/q.sql
    secrets: [active_lake]
"#;
        let manifest = Manifest::from_yaml_str(yaml).expect("valid manifest");
        // Only referenced `active_lake` (httpfs) is returned; unreferenced `unused_ai` is ignored.
        assert_eq!(
            manifest_secret_extensions(&manifest),
            vec![RequiredSecretExtension {
                name: "httpfs".to_string(),
                repository: "core".to_string(),
                secrets: vec!["active_lake".to_string()],
            }]
        );

        // `provider: credential_chain` on s3 is refused (requires DuckDB `aws` extension and
        // contradicts mandatory explicit `env.key_id`/`env.secret`).
        let bad_chain = r#"
name: bad_s3_provider
secrets:
  lake:
    type: s3
    provider: credential_chain
    env:
      key_id: LAKE_KEY
      secret: LAKE_SECRET
"#;
        let err = Manifest::from_yaml_str(bad_chain).expect_err("credential_chain on s3 refused");
        assert!(
            err.to_string()
                .contains("provider 'credential_chain' is not supported"),
            "unexpected error: {err}"
        );

        // Mismatched provider on azure is refused.
        let bad_azure = r#"
name: bad_azure_provider
secrets:
  az:
    type: azure
    provider: service_principal
    env:
      connection_string: AZ_CONN
"#;
        let err =
            Manifest::from_yaml_str(bad_azure).expect_err("mismatched azure provider refused");
        assert!(
            err.to_string()
                .contains("does not match the declared azure env: auth mode"),
            "unexpected error: {err}"
        );

        // Azure `endpoint` / `options.endpoint_suffix` are refused outside `account_key` mode.
        let bad_azure_endpoint = r#"
name: bad_azure_endpoint
secrets:
  az:
    type: azure
    endpoint: https://custom.blob.core.usgovcloudapi.net
    env:
      bearer_token: AZ_TOKEN
"#;
        let err = Manifest::from_yaml_str(bad_azure_endpoint)
            .expect_err("azure endpoint outside account_key mode refused");
        assert!(
            err.to_string()
                .contains("only supported for azure account_key authentication"),
            "unexpected error: {err}"
        );

        // Azure `options.chain` is rejected (credential_chain is not supported).
        let bad_azure_chain = r#"
name: bad_azure_chain
secrets:
  az:
    type: azure
    options:
      chain: cli
    env:
      connection_string: AZ_CONN
"#;
        let err = Manifest::from_yaml_str(bad_azure_chain)
            .expect_err("azure options.chain must be refused");
        assert!(
            err.to_string()
                .contains("options.chain is not an allowed option"),
            "unexpected error: {err}"
        );

        // HTTP `options.keep_alive` is rejected (DuckDB 2.0.1 does not accept it as a secret parameter).
        let bad_http_keep_alive = r#"
name: bad_http_keep_alive
secrets:
  api:
    type: http
    options:
      keep_alive: "true"
    env:
      bearer_token: API_TOKEN
"#;
        let err = Manifest::from_yaml_str(bad_http_keep_alive)
            .expect_err("http options.keep_alive must be refused");
        assert!(
            err.to_string()
                .contains("options.keep_alive is not an allowed option"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn manifest_refuses_secret_connection_name_collision_and_discovers_connection_credentials() {
        let colliding = r#"
name: collide_demo
connections:
  warehouse:
    type: postgres
    host: db.example.com
    database: analytics
    credentials:
      user: PG_USER
      password: PG_PASSWORD
secrets:
  warehouse:
    type: bearer
    env:
      token: TOK
"#;
        let err = Manifest::from_yaml_str(colliding)
            .expect_err("secret colliding with connection name must be refused");
        assert!(
            err.to_string()
                .contains("collides with connections.warehouse"),
            "unexpected error: {err}"
        );

        let valid = r#"
name: conn_creds_demo
connections:
  warehouse:
    type: postgres
    host: db.example.com
    database: analytics
    credentials:
      user: PG_USER
      password: PG_PASSWORD
steps:
  - name: query
    sql: models/q.sql
"#;
        let manifest = Manifest::from_yaml_str(valid).expect("valid manifest with connection");
        let discovered = required_secrets(&manifest).expect("discovery succeeds");
        let by_var: BTreeMap<&str, &DeclaredSecret> =
            discovered.iter().map(|d| (d.env_var.as_str(), d)).collect();

        assert_eq!(by_var.len(), 2);
        assert!(by_var["PG_USER"].required);
        assert!(!by_var["PG_USER"].sensitive);
        assert_eq!(by_var["PG_USER"].consumers[0].kind, "connection");
        assert_eq!(
            by_var["PG_USER"].consumers[0].step_name,
            "connections.warehouse"
        );
        assert_eq!(
            by_var["PG_USER"].consumers[0].group_hint.as_deref(),
            Some("postgres")
        );

        assert!(by_var["PG_PASSWORD"].required);
        assert!(by_var["PG_PASSWORD"].sensitive);
        assert_eq!(by_var["PG_PASSWORD"].consumers[0].slot, "password");
    }

    #[test]
    fn secret_input_stdin_validates_strict_json_size_and_never_echoes() {
        // Valid JSON object.
        let input = SecretInput::from_stdin_reader(
            br#"{"MY_TOKEN": "tok-1234", "EMPTY_VAL": ""}"#.as_slice(),
        )
        .expect("valid stdin json");
        assert_eq!(input.source, SecretSourceKind::SecretsStdin);
        assert_eq!(
            input.values.get("MY_TOKEN").map(String::as_str),
            Some("tok-1234")
        );

        // Invalid JSON never echoes input.
        let err = SecretInput::from_stdin_reader(b"sk-secret-never-echo-9999".as_slice())
            .expect_err("invalid json refused");
        assert!(matches!(err, Error::InvalidSecretsInput(_)));
        assert!(!err.to_string().contains("sk-secret-never-echo-9999"));

        // Non-object JSON refused.
        let err = SecretInput::from_stdin_reader(br#"["sk-array-leak"]"#.as_slice())
            .expect_err("array refused");
        assert!(!err.to_string().contains("sk-array-leak"));

        // Non-string value refused without echoing.
        let err = SecretInput::from_stdin_reader(br#"{"MY_TOKEN": 123456}"#.as_slice())
            .expect_err("numeric value refused");
        assert!(err.to_string().contains("must be a string"));
        assert!(!err.to_string().contains("123456"));

        // Invalid env-var name refused.
        let err = SecretInput::from_stdin_reader(br#"{"bad-key": "val"}"#.as_slice())
            .expect_err("invalid key refused");
        assert!(!err.to_string().contains("bad-key"));

        // Oversized (> 1 MiB) payload refused.
        let huge = vec![b'a'; MAX_SECRETS_INPUT_BYTES + 1];
        let err =
            SecretInput::from_stdin_reader(huge.as_slice()).expect_err("oversized payload refused");
        assert!(err.to_string().contains("1 MiB"));
    }

    #[test]
    fn secret_input_file_checks_permissions_symlinks_and_formats() {
        let dir = tempfile::tempdir().unwrap();
        let json_path = dir.path().join("s.json");
        std::fs::write(&json_path, r#"{"API_KEY": "json-val-1234"}"#).unwrap();

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&json_path, std::fs::Permissions::from_mode(0o644)).unwrap();
            let err = SecretInput::from_file(&json_path).expect_err("0644 refused");
            assert!(matches!(err, Error::InvalidSecretsInput(_)));
            assert!(err.to_string().contains("0644"));
            assert!(!err.to_string().contains("json-val-1234"));

            std::fs::set_permissions(&json_path, std::fs::Permissions::from_mode(0o600)).unwrap();

            // Symlink refused even when pointing to a 0600 file.
            let link_path = dir.path().join("link.json");
            std::os::unix::fs::symlink(&json_path, &link_path).unwrap();
            let err = SecretInput::from_file(&link_path).expect_err("symlink refused");
            assert!(err.to_string().contains("symbolic link"));
        }

        let loaded = SecretInput::from_file(&json_path).expect("0600 json loads");
        assert_eq!(loaded.source, SecretSourceKind::SecretsFile);
        assert_eq!(
            loaded.values.get("API_KEY").map(String::as_str),
            Some("json-val-1234")
        );

        let env_path = dir.path().join("s.env");
        std::fs::write(&env_path, "API_KEY=dotenv-val-5678\n# comment\nOTHER=ok\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&env_path, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
        let loaded = SecretInput::from_file(&env_path).expect("0600 dotenv loads");
        assert_eq!(
            loaded.values.get("API_KEY").map(String::as_str),
            Some("dotenv-val-5678")
        );
        assert_eq!(loaded.values.get("OTHER").map(String::as_str), Some("ok"));
    }

    #[test]
    fn secret_resolver_enforces_precedence_and_treats_empty_as_unset() {
        let explicit = SecretInput::from_stdin_reader(
            br#"{"K1": "from-stdin", "K2": "from-stdin", "K3": "", "K4": "   ", "K5": "from-stdin-k5"}"#.as_slice(),
        )
        .unwrap();
        let process_env = BTreeMap::from([
            ("K1".to_string(), "from-proc".to_string()),
            ("K2".to_string(), String::new()),
            ("K4".to_string(), "\t\n".to_string()),
            ("K5".to_string(), "   ".to_string()),
        ]);
        let dotenv = HashMap::from([
            ("K1".to_string(), "from-dotenv".to_string()),
            ("K2".to_string(), "from-dotenv".to_string()),
            ("K3".to_string(), "from-dotenv".to_string()),
            ("K4".to_string(), "  \n ".to_string()),
            ("K5".to_string(), "from-dotenv-k5".to_string()),
        ]);

        let resolver = SecretResolver::with_process_env(process_env, Some(explicit), dotenv);
        assert_eq!(
            resolver.resolve("K1"),
            Some(("from-proc".to_string(), SecretSourceKind::ProcessEnv))
        );
        assert_eq!(
            resolver.resolve("K2"),
            Some(("from-stdin".to_string(), SecretSourceKind::SecretsStdin))
        );
        assert_eq!(
            resolver.resolve("K3"),
            Some(("from-dotenv".to_string(), SecretSourceKind::Dotenv))
        );
        assert_eq!(resolver.resolve("K4"), None);
        // Whitespace-only process env falls through to explicit stdin channel (and connection_env_map agrees).
        assert_eq!(
            resolver.resolve("K5"),
            Some(("from-stdin-k5".to_string(), SecretSourceKind::SecretsStdin))
        );
        assert_eq!(
            resolver.connection_env_map().get("K5").map(String::as_str),
            Some("from-stdin-k5")
        );
        assert_eq!(resolver.resolve("MISSING"), None);

        // Debug output must list variable names/sources only and never secret values.
        let dbg_resolver = format!("{resolver:?}");
        assert!(dbg_resolver.contains("K1"), "{dbg_resolver}");
        for secret in ["from-proc", "from-stdin", "from-dotenv", "from-stdin-k5"] {
            assert!(
                !dbg_resolver.contains(secret),
                "Debug leaked secret value {secret}: {dbg_resolver}"
            );
        }
    }

    #[test]
    fn build_secret_prelude_double_quotes_reserved_duckdb_keywords() {
        let yaml = r#"
name: reserved_names_demo
secrets:
  default:
    type: bearer
    env:
      token: TOK_DEFAULT
  order:
    type: http
    env:
      bearer_token: TOK_ORDER
"#;
        let manifest = Manifest::from_yaml_str(yaml).expect("valid manifest");
        let prelude = build_secret_prelude(
            &manifest,
            &["default".to_string(), "order".to_string()],
            &SecretPreludeOptions::default(),
            &|k| match k {
                "TOK_DEFAULT" => Some("tok-def-1234".to_string()),
                "TOK_ORDER" => Some("tok-ord-5678".to_string()),
                _ => None,
            },
        )
        .expect("prelude builds");
        assert!(prelude.missing.is_empty());
        assert_eq!(
            prelude.secret_statements[1],
            "CREATE TEMP SECRET \"default\" (TYPE http, BEARER_TOKEN 'tok-def-1234');"
        );
        assert_eq!(
            prelude.secret_statements[2],
            "CREATE TEMP SECRET \"order\" (TYPE http, BEARER_TOKEN 'tok-ord-5678');"
        );

        let conn = crate::scratch_duckdb::open_in_memory().unwrap();
        conn.execute_batch("SET autoload_known_extensions = false;")
            .unwrap();
        let batch = prelude.secret_statements[1..].join("\n");
        conn.execute_batch(&batch)
            .unwrap_or_else(|e| panic!("reserved keyword prelude failed:\n{batch}\nerr: {e}"));
        let count: i64 = conn
            .query_row(
                "SELECT count(*) FROM duckdb_secrets() WHERE name IN ('default', 'order')",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(count, 2);
    }

    #[test]
    fn secret_scrubber_sorts_longest_first_dedups_and_enforces_min_len() {
        let scrubber = SecretScrubber::new(vec![
            "abc12345".to_string(),
            "abc123456789".to_string(),
            "abc12345".to_string(),
            "short".to_string(),
            "   ".to_string(),
            "".to_string(),
        ]);
        assert_eq!(
            scrubber.values(),
            &["abc123456789".to_string(), "abc12345".to_string()]
        );
        assert_eq!(
            scrubber.scrub("long=abc123456789 short=abc12345 tiny=short"),
            "long=***REDACTED*** short=***REDACTED*** tiny=short"
        );
        let debug = format!("{scrubber:?}");
        assert!(!debug.contains("abc12345"), "Debug leaked secret: {debug}");
        assert!(
            !debug.contains("short"),
            "Debug leaked short secret: {debug}"
        );
    }

    #[test]
    fn secret_scrubber_scrub_all_redacts_short_secrets_without_weakening_free_text_floor() {
        let scrubber = SecretScrubber::new(vec![
            "pin4299".to_string(),
            "abc12345".to_string(),
            "xab".to_string(),
            "RED".to_string(),
            "*".to_string(),
            "aba".to_string(),
            "1234".to_string(),
            "5678".to_string(),
            "s3cr3t!\n".to_string(),
            "café".to_string(),
            "a/b".to_string(),
        ]);

        // Free-text scrubbing and public_record values keep the MIN_SECRET_LEN floor.
        assert_eq!(scrubber.scrub("pin=pin4299"), "pin=pin4299");
        assert!(scrubber.values().iter().all(|v| v.len() >= MIN_SECRET_LEN));

        // Short secrets (including 7-byte, trailing-newline, UTF-8, and path_safe forms)
        // are replaced by scrub_all.
        assert_eq!(scrubber.scrub_all("pin4299"), REDACTED);
        assert_eq!(
            scrubber.scrub_all("prefix-pin4299-suffix"),
            format!("prefix-{REDACTED}-suffix")
        );
        assert_eq!(scrubber.scrub_all("s3cr3t!"), REDACTED);
        assert_eq!(scrubber.scrub_all("café"), REDACTED);
        assert_eq!(scrubber.scrub_all("a%2Fb"), REDACTED);

        // Secrets that are substrings of REDACTED ("RED", "*") never mangle a replacement.
        assert_eq!(scrubber.scrub_all("abc12345"), REDACTED);
        assert_eq!(scrubber.scrub_all("RED"), REDACTED);
        assert_eq!(scrubber.scrub_all("*"), REDACTED);

        // Overlapping short + long, self-overlapping, and adjacent secrets collapse cleanly.
        assert_eq!(scrubber.scrub_all("xabc12345"), REDACTED);
        assert_eq!(scrubber.scrub_all("ababa"), REDACTED);
        assert_eq!(scrubber.scrub_all("12345678"), REDACTED);

        // A scrubber holding only a short secret still reports empty for free-text streaming,
        // preserves the short secret across merged_with, and never leaks it in Debug.
        let only_short = SecretScrubber::new(vec!["pin4299".to_string(), "a/b".to_string()]);
        assert!(only_short.is_empty());
        assert_eq!(only_short.scrub("pin4299"), "pin4299");
        assert_eq!(only_short.scrub_all("pin4299"), REDACTED);
        let merged =
            only_short.merged_with(&["extra-long-secret-99".to_string(), "9999".to_string()]);
        assert_eq!(merged.scrub_all("pin4299"), REDACTED);
        assert_eq!(merged.scrub_all("9999"), REDACTED);
        assert_eq!(merged.scrub_all("a%2Fb"), REDACTED);
        assert!(!merged.scrub_all("a%252Fb").contains(REDACTED));
        let debug = format!("{only_short:?}");
        assert!(
            !debug.contains("pin4299"),
            "Debug leaked short secret: {debug}"
        );
    }

    #[test]
    fn secret_scrubber_scrubs_what_a_source_answered() {
        let secret = "top-secret-token-999";
        let scrubber = SecretScrubber::new(vec![secret.to_string()]);
        let e = scrubber.scrub_error(Error::SourceAnswered {
            step: "get".to_string(),
            answer: crate::error::Answer::Missing,
            message: format!("no {secret} here"),
        });
        let Error::SourceAnswered { step, message, .. } = e else {
            panic!("another error");
        };
        assert_eq!(step, "get");
        assert_eq!(message, scrubber.scrub(&format!("no {secret} here")));
        assert!(!message.contains(secret), "{message}");
    }

    #[test]
    fn secret_scrubber_scrubs_and_rejects_path_safe_encoded_forms() {
        let slash = "super-secret/token+998877";
        let slash_encoded = crate::block::path_safe(slash);
        assert_eq!(slash_encoded, "super-secret%2Ftoken+998877");

        let dotted = ".hidden/secret+112233";
        let dotted_leading = crate::block::path_safe(dotted);
        let dotted_embedded =
            &crate::block::path_safe(&format!("prefix-{dotted}"))["prefix-".len()..];
        assert_eq!(dotted_leading, "%2Ehidden%2Fsecret+112233");
        assert_eq!(dotted_embedded, ".hidden%2Fsecret+112233");

        let scrubber = SecretScrubber::new(vec![slash.to_string(), dotted.to_string()]);
        assert!(scrubber.path_contains_secret(&format!("build/{slash_encoded}.csv")));
        assert!(scrubber.path_contains_secret(&format!("build/{dotted_leading}.csv")));
        assert!(scrubber.path_contains_secret(&format!("build/prefix-{dotted_embedded}.csv")));

        let err = scrubber.scrub_error(Error::BlockFailed {
            step: "fetch".to_string(),
            reason: format!(
                "block 'fetch': could not remove 'build/{slash_encoded}.csv' or 'build/prefix-{dotted_embedded}.csv'"
            ),
        });
        let Error::BlockFailed { reason, .. } = err else {
            panic!("expected BlockFailed");
        };
        assert!(!reason.contains(&slash_encoded), "{reason}");
        assert!(!reason.contains(dotted_embedded), "{reason}");
        assert!(reason.contains("***REDACTED***"), "{reason}");

        // `values()` includes the `path_safe` forms so `public_record` rejects them too.
        assert!(scrubber.values().iter().any(|v| v == &slash_encoded));
        assert!(scrubber.values().iter().any(|v| v == &dotted_leading));
        assert!(scrubber.values().iter().any(|v| v == dotted_embedded));

        // `merged_with` must not double-encode `%` in previously derived forms.
        let merged = scrubber.merged_with(&["extra-secret-value-55".to_string()]);
        assert!(
            !merged.values().iter().any(|v| v.contains("%252F")),
            "merged_with must not double-encode path_safe forms: {:?}",
            merged.values()
        );
    }

    #[test]
    fn secret_scrubber_scrub_json_values_leaves_object_keys_intact() {
        let scrubber = SecretScrubber::new(vec!["top-secret-token-999".to_string()]);
        let mut value = serde_json::json!({
            "top-secret-token-999": "nested top-secret-token-999 value",
            "list": ["clean", "has top-secret-token-999 inside"],
            "nested": { "inner_key": "carries top-secret-token-999" },
            "count": 42
        });
        scrubber.scrub_json_values(&mut value);
        assert_eq!(
            value["top-secret-token-999"], "nested ***REDACTED*** value",
            "object keys must remain untouched while string values are scrubbed"
        );
        assert_eq!(value["list"][1], "has ***REDACTED*** inside");
        assert_eq!(value["nested"]["inner_key"], "carries ***REDACTED***");
        assert_eq!(value["count"], 42);
    }

    #[test]
    fn secret_scrubber_from_run_collects_notify_and_excludes_non_sensitive_slots() {
        let yaml = r#"
name: scrub_from_run
notify:
  webhook: NOTIFY_WEBHOOK_URL
  secret: NOTIFY_SIGNING_SECRET
  on: [fail]
secrets:
  bucket:
    type: s3
    env:
      key_id: AWS_KEY_ID
      secret: AWS_SECRET_KEY
      region: AWS_REGION
      endpoint: LAKE_ENDPOINT
steps:
  - name: s
    command: echo hi
    secrets: [CMD_SECRET]
"#;
        let manifest = Manifest::from_yaml_str(yaml).unwrap();
        let dotenv = HashMap::from([
            ("AWS_KEY_ID".to_string(), "AKIAEXAMPLE12345".to_string()),
            (
                "AWS_SECRET_KEY".to_string(),
                "wJalrXUtnFEMI-secret-val".to_string(),
            ),
            ("AWS_REGION".to_string(), "us-west-2".to_string()),
            (
                "LAKE_ENDPOINT".to_string(),
                "https://lake.example/".to_string(),
            ),
            (
                "NOTIFY_WEBHOOK_URL".to_string(),
                "https://hooks.example.test/t/secret123".to_string(),
            ),
            (
                "NOTIFY_SIGNING_SECRET".to_string(),
                "whsec_signing_key_8888".to_string(),
            ),
            (
                "CMD_SECRET".to_string(),
                "cmd-secret-value-7777".to_string(),
            ),
            (
                "EXTRA_API_TOKEN".to_string(),
                "extra-dotenv-token-6666".to_string(),
            ),
            (
                "PLAIN_DOTENV".to_string(),
                "ordinary-dotenv-val".to_string(),
            ),
        ]);
        let resolver = SecretResolver::with_process_env(BTreeMap::new(), None, dotenv.clone());
        let scrubber = SecretScrubber::from_run(&manifest, &dotenv, &resolver).unwrap();
        for expected in [
            "AKIAEXAMPLE12345",
            "wJalrXUtnFEMI-secret-val",
            "https://hooks.example.test/t/secret123",
            "whsec_signing_key_8888",
            "cmd-secret-value-7777",
            "extra-dotenv-token-6666",
        ] {
            assert!(
                scrubber.values().iter().any(|v| v == expected),
                "missing sensitive value {expected}: {:?}",
                scrubber.values()
            );
        }
        for excluded in ["us-west-2", "https://lake.example/", "ordinary-dotenv-val"] {
            assert!(
                !scrubber.values().iter().any(|v| v == excluded),
                "non-secret value {excluded} must not enter SecretScrubber"
            );
        }
    }

    #[test]
    fn secret_scrubber_from_run_extracts_azure_connection_string_account_key() {
        let yaml = r#"
name: azure_conn_scrub
steps:
  - name: fetch_az
    op: opendal_fetch@1
    with:
      from: azblob://mycontainer/data.csv
      to: build/data.csv
      credential:
        type: azure
        env:
          connection_string: AZ_CONN
"#;
        let manifest: Manifest = serde_yaml::from_str(yaml).unwrap();
        let conn = "DefaultEndpointsProtocol=https;AccountName=demoacct;AccountKey=azure-embedded-secret-key-98765;EndpointSuffix=core.windows.net";
        let dotenv = HashMap::from([("AZ_CONN".to_string(), conn.to_string())]);
        let resolver = SecretResolver::with_process_env(BTreeMap::new(), None, dotenv.clone());
        let scrubber = SecretScrubber::from_run(&manifest, &dotenv, &resolver).unwrap();
        let scrubbed = scrubber.scrub("error echoing azure-embedded-secret-key-98765 for demoacct");
        assert!(!scrubbed.contains("azure-embedded-secret-key-98765"));
        assert!(scrubbed.contains("***REDACTED***"));
        assert!(scrubbed.contains("demoacct"));
    }

    #[test]
    fn secret_scrubber_from_run_propagates_collect_secrets_error() {
        // An unknown operator ref in a manifest step causes `collect_secrets_for_run` to
        // return an Err; `SecretScrubber::from_run` must propagate it (fail closed) rather
        // than ignoring it and returning a partial scrub list.
        let yaml = r#"
name: broken_op_scrub
steps:
  - name: bad
    op: nonexistent_operator@1
"#;
        let manifest: Manifest = serde_yaml::from_str(yaml).unwrap();
        let dotenv = HashMap::new();
        let resolver = SecretResolver::with_process_env(BTreeMap::new(), None, dotenv.clone());
        let err = SecretScrubber::from_run(&manifest, &dotenv, &resolver)
            .expect_err("from_run must fail closed when collect_secrets_for_run fails");
        assert!(
            err.to_string().contains("nonexistent_operator"),
            "unexpected error: {err}"
        );
    }

    /// A WebHDFS token travels in the URL, which a failed request's error quotes.
    #[cfg(feature = "opendal")]
    #[test]
    fn a_token_opendal_puts_in_a_url_is_scrubbed_as_the_url_holds_it() {
        let manifest: Manifest = serde_yaml::from_str(
            r#"
name: hdfs
steps:
  - name: fetch
    op: opendal_fetch@1
    with:
      from: webhdfs://files.example/a.csv
      to: a.csv
      credential: { type: webhdfs, env: { token: HDFS_TOKEN } }
"#,
        )
        .unwrap();
        let token = "ab+cd/ef~gh==";
        let resolver = SecretResolver::with_process_env(
            BTreeMap::from([("HDFS_TOKEN".to_string(), token.to_string())]),
            None,
            HashMap::new(),
        );
        let scrubber = SecretScrubber::from_run(&manifest, &HashMap::new(), &resolver).unwrap();
        assert_eq!(
            scrubber.scrub("GET http://files.example/a?delegation=ab%2Bcd%2Fef%7Egh%3D%3D&op=OPEN"),
            "GET http://files.example/a?delegation=***REDACTED***&op=OPEN"
        );
        assert_eq!(scrubber.scrub(token), "***REDACTED***");
    }

    #[test]
    fn secret_scrubber_from_run_with_forwarded_scrubs_undeclared_and_non_secret_named_vars() {
        let yaml = r#"
name: undeclared_fwd_scrub
steps:
  - name: s
    command: echo ok
"#;
        let manifest: Manifest = serde_yaml::from_str(yaml).unwrap();
        let dotenv = HashMap::new();
        let stdin_input = SecretInput::from_stdin_reader(
            br#"{"CUSTOM_FWD_VAL": "forwarded-non-secret-name-9988"}"#.as_slice(),
        )
        .unwrap();
        let resolver =
            SecretResolver::with_process_env(BTreeMap::new(), Some(stdin_input), dotenv.clone());
        let scrubber = SecretScrubber::from_run_with_forwarded(
            &manifest,
            &dotenv,
            &resolver,
            &["CUSTOM_FWD_VAL".to_string()],
        )
        .unwrap();
        assert_eq!(
            scrubber.scrub("leaked=forwarded-non-secret-name-9988"),
            "leaked=***REDACTED***"
        );
    }

    #[test]
    fn stream_scrubbed_handles_small_chunks_and_long_lines_across_boundaries() {
        struct TinyReader<'a> {
            data: &'a [u8],
            pos: usize,
            step: usize,
        }
        impl Read for TinyReader<'_> {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                if self.pos >= self.data.len() {
                    return Ok(0);
                }
                let n = (self.data.len() - self.pos).min(self.step).min(buf.len());
                buf[..n].copy_from_slice(&self.data[self.pos..self.pos + n]);
                self.pos += n;
                Ok(n)
            }
        }

        let secret = "boundary-secret-1234567890";
        let scrubber = SecretScrubber::new(vec![secret.to_string()]);

        // 1. Secret split across 3-byte reads on a normal line.
        let input = format!("before-{secret}-after\nno-newline-{secret}");
        let mut out = Vec::new();
        stream_scrubbed(
            TinyReader {
                data: input.as_bytes(),
                pos: 0,
                step: 3,
            },
            &scrubber,
            |chunk| out.extend_from_slice(chunk),
        );
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "before-***REDACTED***-after\nno-newline-***REDACTED***"
        );

        // 2. Single very long line (> MAX_STREAM_LINE_BYTES) with secret straddling the 64 KiB boundary.
        let mut long_input = "a".repeat(MAX_STREAM_LINE_BYTES - 10);
        long_input.push_str(secret);
        long_input.push_str("tail");
        let mut long_out = Vec::new();
        stream_scrubbed(
            TinyReader {
                data: long_input.as_bytes(),
                pos: 0,
                step: 4096,
            },
            &scrubber,
            |chunk| long_out.extend_from_slice(chunk),
        );
        let long_out = String::from_utf8(long_out).unwrap();
        assert!(
            !long_out.contains(secret),
            "long-line boundary flush leaked secret"
        );
        assert!(
            long_out.ends_with("***REDACTED***tail"),
            "long-line flush corrupted output tail"
        );

        // 3. Carriage-return progress output flushes each `\r`-terminated segment live
        // while scrubbing any secret inside it.
        let progress = format!("10%\r50% tok={secret}\r100%\n");
        let mut chunks: Vec<String> = Vec::new();
        stream_scrubbed(
            TinyReader {
                data: progress.as_bytes(),
                pos: 0,
                step: 5,
            },
            &scrubber,
            |chunk| chunks.push(String::from_utf8_lossy(chunk).into_owned()),
        );
        assert_eq!(chunks, vec!["10%\r", "50% tok=***REDACTED***\r", "100%\n"]);
    }

    #[test]
    fn required_secrets_and_all_declared_secret_vars_handle_publish_and_errors() {
        let manifest: Manifest = serde_yaml::from_str(
            r#"
name: demo
engine: duckdb
db: demo.duckdb
steps:
  - name: fetch
    op: http_fetch@1
    with:
      url: https://example.com/data.csv
      out: data.csv
      headers_env:
        Authorization: API_TOK
  - name: pub_lake
    op: ducklake_write@1
    with:
      public_base: https://lake.example/
      catalog: catalog/test.ducklake
      data_path: lake/
      local_catalog: build/lake/test.ducklake
      tables:
        - table: demo.codes
          from: data/codes.parquet
          descriptor: codes.datapackage.json
          readable_copy: demo/codes.parquet
      credential:
        type: r2
        bucket: test-bucket
        env:
          key_id: R2_KEY
          secret: R2_SEC
          account_id: R2_ACCT
"#,
        )
        .unwrap();

        // Default `required_secrets` (`publish = false`) keeps `ducklake_write` slots optional
        // while keeping `http_fetch` slots required.
        let default_reqs = required_secrets(&manifest).unwrap();
        let by_var: BTreeMap<&str, bool> = default_reqs
            .iter()
            .map(|d| (d.env_var.as_str(), d.required))
            .collect();
        assert_eq!(by_var.get("API_TOK"), Some(&true));
        assert_eq!(by_var.get("R2_KEY"), Some(&false));
        assert_eq!(by_var.get("R2_SEC"), Some(&false));
        assert_eq!(by_var.get("R2_ACCT"), Some(&false));

        // With `publish = true`, `ducklake_write` credential slots become required.
        let publish_reqs = collect_secrets_for_run(&manifest, None, true).unwrap();
        let pub_by_var: BTreeMap<&str, bool> = publish_reqs
            .iter()
            .map(|s| (s.env_var.as_str(), s.required))
            .collect();
        assert_eq!(pub_by_var.get("R2_KEY"), Some(&true));
        assert_eq!(pub_by_var.get("R2_SEC"), Some(&true));
        assert_eq!(pub_by_var.get("R2_ACCT"), Some(&true));

        // `all_declared_secret_vars` propagates operator validation errors.
        let bad_manifest: Manifest = serde_yaml::from_str(
            r#"
name: bad
engine: duckdb
db: bad.duckdb
steps:
  - name: bad_fetch
    op: http_fetch@1
    with:
      url: https://example.com/a
      out: a
      headers:
        Authorization: "Bearer literal"
"#,
        )
        .unwrap();
        assert!(all_declared_secret_vars(&bad_manifest).is_err());
    }

    #[test]
    fn scrub_contract_redacts_secrets_in_step_notes() {
        use crate::contract::{
            CONTRACT_VERSION, ChecksSummary, Contract, EngineInfo, IoInfo, Narrative, ProtocolInfo,
            RunInfo, StatusInfo, StepEntry, StepKind,
        };

        let mut contract = Contract {
            contract_version: CONTRACT_VERSION.to_string(),
            run: RunInfo {
                run_id: "20261230-000000-00000001".to_string(),
                attempt_id: "20261230-000000-00000001".to_string(),
                protocol: ProtocolInfo {
                    name: "demo".to_string(),
                    manifest_sha256: Some("a".repeat(64)),
                    dir: ".".to_string(),
                    possible_copies: Vec::new(),
                    git: None,
                    reference: None,
                },
                engine: EngineInfo {
                    arc: "0.3.0".to_string(),
                    arc_git: None,
                    duckdb: Some("v2.0.1".to_string()),
                    duckdb_cli: None,
                    platform: None,
                    extensions: None,
                    skipped_installs: Vec::new(),
                    extensions_unreported: Vec::new(),
                    connections: Vec::new(),
                },
                params: Vec::new(),
                target: None,
                started_at: Some("2026-12-30T00:00:00Z".to_string()),
                finished_at: Some("2026-12-30T00:00:01Z".to_string()),
                outcome: "success".to_string(),
                error: None,
                checks: ChecksSummary::default(),
                notify: None,
            },
            assets: Vec::new(),
            steps: vec![StepEntry {
                name: "s".to_string(),
                kind: StepKind::Sql,
                op_ref: None,
                resolved_with: None,
                sql: None,
                status: StatusInfo {
                    state: "success".to_string(),
                    skip_reason: None,
                    error: None,
                },
                attempts: 1,
                start_sec: None,
                duration_sec: None,
                retry: None,
                timeout_sec: None,
                io: IoInfo::default(),
                ingress_meta: None,
                report: None,
                narrative: Narrative::default(),
                check: None,
                measure: None,
                packs: Vec::new(),
                child_run: None,
                connection: None,
                block: None,
                block_info: None,
                notes: vec![
                    "could not check whether BigQuery tables on 'bq' are views: token supersecret123"
                        .to_string(),
                ],
            }],
            outputs: Vec::new(),
        };
        let scrubber = SecretScrubber::new(vec!["supersecret123".to_string()]);
        scrubber.scrub_contract(&mut contract);
        assert!(
            !contract.steps[0].notes[0].contains("supersecret123"),
            "{}",
            contract.steps[0].notes[0]
        );
        assert!(
            contract.steps[0].notes[0].contains(REDACTED),
            "{}",
            contract.steps[0].notes[0]
        );
    }
}
