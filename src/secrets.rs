//! Local secrets management: manifest service secret declarations, secret discovery,
//! and pure DuckDB `CREATE TEMP SECRET` prelude generation.
//!
//! This module is deliberately vault-agnostic: it holds zero OS keychain dependencies
//! and zero `clap` types. Manifests declare only logical environment-variable names and
//! non-secret service metadata; secret values stay outside `arcform.yaml`.

use std::collections::{BTreeMap, BTreeSet};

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
            allowed_options: &["header_name", "http_proxy", "keep_alive"],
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
fn is_http_header_name(name: &str) -> bool {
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
            "use_ssl" | "url_compatibility_mode" | "keep_alive" => {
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
            "header_name" => {
                if !is_http_header_name(value) {
                    return Err(Error::ManifestValidation(format!(
                        "{ctx}.options.header_name must be a valid HTTP header name"
                    )));
                }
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

/// Validate `step.secrets` on a pipeline step or lifecycle hook.
///
/// - On `sql:`, `check:`, and `measure:` steps (and SQL hooks): every entry must match a
///   declared top-level `manifest.secrets` key.
/// - On `command:` steps (and command hooks) and `op: uv@1` steps: every entry must be a
///   valid environment-variable name (`[A-Za-z_][A-Za-z0-9_]*`).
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
        let mut seen = BTreeSet::new();
        for (idx, entry) in step.secrets.iter().enumerate() {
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
        return Ok(());
    }

    let is_uv_op = step
        .op
        .as_deref()
        .is_some_and(|op_ref| crate::operator::resolve(op_ref).is_ok_and(|op| op.name() == "uv"));

    if step.command.is_some() || is_uv_op {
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
    collect_required_secrets(manifest, crate::operator::required_secrets_for)
}

fn collect_required_secrets<F>(manifest: &Manifest, op_secrets: F) -> Result<Vec<DeclaredSecret>>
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

    // 1. Pipeline steps in manifest order.
    for step in &manifest.steps {
        if step.sql_file().is_some() {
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
            for req in op_secrets(op_ref, step.with.as_ref())? {
                record(
                    req.env_var,
                    req.required,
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

    // 3. Top-level `connections.<name>.credentials` declarations in manifest order.
    for (conn_name, conn) in &manifest.connections {
        let group_hint = match conn.r#type {
            crate::connection::ConnectionType::Postgres => "postgres",
            crate::connection::ConnectionType::Mysql => "mysql",
            crate::connection::ConnectionType::Snowflake => "snowflake",
            crate::connection::ConnectionType::Bigquery => "bigquery",
            crate::connection::ConnectionType::Ducklake
            | crate::connection::ConnectionType::Athena
            | crate::connection::ConnectionType::Redshift => "s3_r2",
            crate::connection::ConnectionType::Motherduck
            | crate::connection::ConnectionType::Sqlite
            | crate::connection::ConnectionType::Duckdb => "single",
        };
        for (slot, env_var) in &conn.credentials {
            let sensitive = !matches!(slot.as_str(), "user" | "service_account_path");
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

    // 4. Any top-level `secrets:` declaration not yet referenced by a step or hook.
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
        .steps
        .iter()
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

/// Fail closed before step 1 when a manifest declares step-level or hook-level `secrets:`
/// that runtime execution does not yet inject, so a secret-bearing step never runs
/// silently unauthenticated.
pub(crate) fn refuse_unwired_step_secrets(manifest: &Manifest) -> Result<()> {
    for step in &manifest.steps {
        if !step.secrets.is_empty() {
            return Err(Error::ManifestValidation(format!(
                "step '{}': runtime secret injection and DuckDB secret prelude execution are \
                 not yet wired in this build",
                step.name
            )));
        }
    }
    for (label, hook_opt) in [
        ("hooks.on_init", &manifest.hooks.on_init),
        ("hooks.on_success", &manifest.hooks.on_success),
        ("hooks.on_failure", &manifest.hooks.on_failure),
        ("hooks.on_exit", &manifest.hooks.on_exit),
    ] {
        if let Some(hook) = hook_opt
            && !hook.secrets.is_empty()
        {
            return Err(Error::ManifestValidation(format!(
                "{label}: runtime secret injection and DuckDB secret prelude execution are \
                 not yet wired in this build"
            )));
        }
    }
    Ok(())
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
            let value = lookup(env_var).filter(|v| !v.is_empty());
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
            if let Some(keep_alive) = secret.options.get("keep_alive") {
                clauses.push(format!("KEEP_ALIVE {keep_alive}"));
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
        format!("CREATE TEMP SECRET {name} ({});", clauses.join(", ")),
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
            manifest.steps[0].secrets,
            vec!["private_lake", "sheets_api"]
        );
        assert_eq!(manifest.steps[3].secrets, vec!["CMD_TOKEN"]);
        assert_eq!(manifest.steps[4].secrets, vec!["UV_API_KEY"]);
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
    fn manifest_refuses_step_secrets_on_typed_operators_and_unknown_sql_secrets() {
        // Typed operator other than uv@1 refuses step.secrets.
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
        // LOAD httpfs; must appear immediately before CREATE TEMP SECRET private_lake (...).
        assert_eq!(prelude.secret_statements.len(), 3);
        assert_eq!(prelude.secret_statements[0], "LOAD httpfs;");
        assert!(
            prelude.secret_statements[1].starts_with("CREATE TEMP SECRET private_lake (TYPE s3,"),
            "unexpected statement: {}",
            prelude.secret_statements[1]
        );
        assert!(prelude.secret_statements[1].contains("REGION 'us-west-2'"));
        assert!(prelude.secret_statements[1].contains("ENDPOINT 'https://lake.example/'"));
        assert!(
            prelude.secret_statements[2].starts_with("CREATE TEMP SECRET r2_lake (TYPE r2,"),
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
            "CREATE TEMP SECRET openai (TYPE duckdb_ai, AI_PROVIDER 'openai', API_KEY 'sk-test''quoted', BASE_URL 'https://api.example.com/v1', MODEL 'gpt-4o');"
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
        let conn = duckdb::Connection::open_in_memory().expect("open in-memory duckdb");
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
        let discovered = collect_required_secrets(&manifest, |op_ref, _| {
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

        // Fail-closed guard refuses running a manifest with step-level secrets until wired.
        let err = refuse_unwired_step_secrets(&manifest).expect_err("unwired step secrets refused");
        assert!(
            err.to_string().contains("not yet wired"),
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
}
