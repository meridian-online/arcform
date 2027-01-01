//! Request headers a step takes from declared secrets (`headers_env:`), shared by the
//! operators and waits that send HTTP requests.

use std::collections::BTreeMap;

use serde::Deserialize;

use crate::error::{Error, Result};

#[cfg(any(feature = "http-fetch", feature = "opendal", test))]
use super::OpContext;

/// One secret-backed HTTP header declaration under `headers_env:`.
///
/// Either a bare environment-variable name (`X-API-Key: MY_KEY`) or a mapping with optional
/// header-safe ASCII prefix/suffix (`Authorization: { env: API_TOK, prefix: "Bearer " }`).
#[derive(Deserialize)]
#[cfg_attr(test, derive(Debug, Clone, PartialEq, Eq))]
#[serde(untagged)]
pub(super) enum HeaderSecret {
    Bare(String),
    Detailed(HeaderSecretDetail),
}

#[derive(Deserialize)]
#[cfg_attr(test, derive(Debug, Clone, PartialEq, Eq))]
#[serde(deny_unknown_fields)]
pub(super) struct HeaderSecretDetail {
    env: String,
    #[serde(default)]
    prefix: Option<String>,
    #[serde(default)]
    suffix: Option<String>,
}

impl HeaderSecret {
    pub(super) fn env_var(&self) -> &str {
        match self {
            HeaderSecret::Bare(var) => var.as_str(),
            HeaderSecret::Detailed(d) => d.env.as_str(),
        }
    }

    #[cfg(any(feature = "http-fetch", feature = "opendal", test))]
    pub(super) fn format_value(&self, resolved: &str) -> String {
        match self {
            HeaderSecret::Bare(_) => resolved.to_string(),
            HeaderSecret::Detailed(d) => format!(
                "{}{}{}",
                d.prefix.as_deref().unwrap_or(""),
                resolved,
                d.suffix.as_deref().unwrap_or("")
            ),
        }
    }

    pub(super) fn validate(&self, op: &str, header_name: &str) -> Result<()> {
        if !crate::secrets::is_env_var_name(self.env_var()) {
            // Never echo the rejected value: authors occasionally paste a live token here.
            return Err(Error::ManifestValidation(format!(
                "{op}: `headers_env.{header_name}` must reference an environment-variable name \
                 matching [A-Za-z_][A-Za-z0-9_]*"
            )));
        }
        if let HeaderSecret::Detailed(d) = self {
            for (field, val) in [("prefix", &d.prefix), ("suffix", &d.suffix)] {
                if let Some(text) = val {
                    let safe = !text.is_empty()
                        && text
                            .bytes()
                            .all(|b| b == b'\t' || (0x20..=0x7E).contains(&b));
                    if !safe {
                        return Err(Error::ManifestValidation(format!(
                            "{op}: `headers_env.{header_name}.{field}` must be non-empty ASCII \
                             header-safe text"
                        )));
                    }
                }
            }
        }
        Ok(())
    }
}

/// Validate `headers:` and `headers_env:` on an HTTP ingress operator:
/// - refuses literal `Authorization` and `Cookie` in `headers:` (directing to `headers_env:`),
/// - refuses case-insensitive duplicate header names across `headers:` and `headers_env:`,
/// - validates every `headers_env:` name and env-var reference without echoing secret values.
pub(super) fn validate_headers_and_env(
    op: &str,
    headers: &BTreeMap<String, String>,
    headers_env: &BTreeMap<String, HeaderSecret>,
) -> Result<()> {
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    for k in headers.keys() {
        if k.eq_ignore_ascii_case("authorization") || k.eq_ignore_ascii_case("cookie") {
            return Err(Error::ManifestValidation(format!(
                "{op}: literal `{k}` header is refused in `headers:`; declare it under \
                 `headers_env:` referencing an environment variable instead"
            )));
        }
        let lower = k.to_ascii_lowercase();
        if !seen.insert(lower) {
            return Err(Error::ManifestValidation(format!(
                "{op}: duplicate header `{k}` (header names are case-insensitive)"
            )));
        }
    }
    for (k, secret) in headers_env {
        if !crate::secrets::is_http_header_name(k) {
            return Err(Error::ManifestValidation(format!(
                "{op}: `headers_env` key `{k}` is not a valid HTTP header name"
            )));
        }
        let lower = k.to_ascii_lowercase();
        if !seen.insert(lower) {
            return Err(Error::ManifestValidation(format!(
                "{op}: duplicate header `{k}` across `headers:` and `headers_env:` \
                 (header names are case-insensitive)"
            )));
        }
        secret.validate(op, k)?;
    }
    Ok(())
}

/// Check a wait's `headers_env:` as `http_fetch` checks its own: each name a header's,
/// none given twice, and each value an environment variable's name or `{ env, prefix,
/// suffix }`. A refusal never repeats a value. `label` leads the refusal.
pub(crate) fn validate_wait_headers_env(
    label: &str,
    headers_env: &indexmap::IndexMap<String, serde_yaml::Value>,
) -> Result<()> {
    let mut read = BTreeMap::new();
    for (name, value) in headers_env {
        let Ok(secret) = serde_yaml::from_value::<HeaderSecret>(value.clone()) else {
            return Err(Error::ManifestValidation(format!(
                "{label}: `headers_env` value for `{name}` is the name of an environment variable, or env with a prefix or suffix"
            )));
        };
        let lower = name.to_ascii_lowercase();
        if read
            .keys()
            .any(|seen: &String| seen.to_ascii_lowercase() == lower)
        {
            return Err(Error::ManifestValidation(format!(
                "{label}: duplicate header `{name}` (header names are case-insensitive)"
            )));
        }
        read.insert(name.clone(), secret);
    }
    validate_headers_and_env(label, &BTreeMap::new(), &read)
}

/// The secrets a wait's `headers_env:` names, as `http_fetch`'s are: each required and
/// sensitive. A value that isn't one is left to [`validate_wait_headers_env`] to refuse.
pub(crate) fn wait_headers_env_requirements(
    headers_env: &indexmap::IndexMap<String, serde_yaml::Value>,
) -> Vec<crate::secrets::SecretRequirement> {
    let read: BTreeMap<String, HeaderSecret> = headers_env
        .iter()
        .filter_map(|(name, value)| {
            let secret = serde_yaml::from_value::<HeaderSecret>(value.clone()).ok()?;
            Some((name.clone(), secret))
        })
        .collect();
    headers_env_requirements(&read)
}

/// A wait's `headers_env:` as the headers it sends, each value read with `secret`.
#[cfg(feature = "http-fetch")]
pub(super) fn resolve_wait_headers_env(
    headers_env: &indexmap::IndexMap<String, serde_yaml::Value>,
    secret: impl Fn(&str) -> Option<String>,
) -> std::result::Result<Vec<(String, String)>, String> {
    let mut resolved = Vec::with_capacity(headers_env.len());
    for (header, value) in headers_env {
        let read = serde_yaml::from_value::<HeaderSecret>(value.clone())
            .map_err(|_| format!("the header {header} names no environment variable"))?;
        let held = secret(read.env_var())
            .ok_or_else(|| format!("the environment variable {} isn't set", read.env_var()))?;
        resolved.push((header.clone(), read.format_value(&held)));
    }
    Ok(resolved)
}

pub(super) fn headers_env_requirements(
    headers_env: &BTreeMap<String, HeaderSecret>,
) -> Vec<crate::secrets::SecretRequirement> {
    headers_env
        .iter()
        .map(|(header, secret)| crate::secrets::SecretRequirement {
            env_var: secret.env_var().to_string(),
            slot: format!("header:{}", header.to_ascii_lowercase()),
            group_kind: None,
            required: true,
            sensitive: true,
        })
        .collect()
}

#[cfg(any(feature = "http-fetch", feature = "opendal", test))]
pub(super) fn resolve_headers_env(
    headers_env: &BTreeMap<String, HeaderSecret>,
    ctx: &OpContext,
) -> Result<Vec<(String, String)>> {
    let mut resolved = Vec::with_capacity(headers_env.len());
    for (header, secret) in headers_env {
        let val = ctx.secret(secret.env_var())?;
        resolved.push((header.clone(), secret.format_value(val)));
    }
    Ok(resolved)
}
