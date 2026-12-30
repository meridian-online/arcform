//! dlt (ingress) — page one resource of a REST API through dlt's `rest_api` source
//! and write its records as sorted JSON Lines.
//!
//! It serves any REST API, not one. Everything
//! particular to one API (base URL, headers, paginator, endpoint, query parameters, data
//! selector) is the step's `source`, which is dlt's own `rest_api` configuration
//! passed through as JSON; arc names none of it. The frozen `rest_fetch.py` adds what
//! a reproducible file needs and dlt does not give: refusals of anything that carries
//! state, secrets or hidden reshaping; canonical, byte-sorted output; an atomic
//! write; the `expect_total` guard against a short fetch; and pacing.
//!
//! arc refuses at load what serde and structural checks decide (an unknown key, a `source`
//! that is not a mapping or has no `client.base_url`, literal credential headers, a negative
//! or non-finite `page_delay_seconds`, a negative `tolerance`); the script refuses the rest,
//! before any request.
//!
//! Ingress, so `reads: []` and `produces: [out]`.

use std::path::Path;

use serde::Deserialize;
use serde_yaml::Value;

use crate::engine::StepOutput;
use crate::error::{Answer, Error, Result};

use super::packaged_script::{materialize_frozen_script_as, refuse_protected_writes, uv_run_args};
use super::process::{OutputMode, run_process};
use super::{OpAssets, OpContext, Operator, source_answered};

/// The dlt fetch script, pinned into the binary. `@1` == these exact bytes.
pub(super) const DLT_PY: &str = include_str!("../../operators/dlt/rest_fetch.py");

/// The script's file name in its cache directory: never `dlt.py`, which would shadow
/// the `dlt` package (see [`materialize_frozen_script_as`]).
pub(super) const DLT_SCRIPT_FILE: &str = "rest_fetch.py";

/// The script cache directory `materialize_frozen_script_as` builds for this
/// operator. Test-only, for the same reason [`UMAP_PROJECT_CACHE_DIR`] is.
#[cfg(test)]
pub(super) const DLT_CACHE_DIR: &str = "arcform-op-dlt-1.1.1";

pub(super) struct Dlt;

/// Where the first response reports the record count, and how many short of it a
/// fetch may come before it is refused as a paging failure.
#[derive(Deserialize)]
#[cfg_attr(test, derive(Debug))]
#[serde(deny_unknown_fields)]
struct ExpectTotal {
    path: String,
    #[serde(default)]
    tolerance: u64,
}

#[derive(Deserialize, Default, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(test, derive(Debug))]
#[serde(rename_all = "snake_case")]
pub(super) enum DltApiKeyLocation {
    #[default]
    Header,
    Query,
}

impl DltApiKeyLocation {
    pub(super) fn as_str(self) -> &'static str {
        match self {
            DltApiKeyLocation::Header => "header",
            DltApiKeyLocation::Query => "query",
        }
    }
}

/// Typed authentication configuration for `dlt@1`, referencing environment-variable names
/// only. Resolved values are written to a mode-0600 file inside an `AnswerDir` and passed
/// to `rest_fetch.py` via `--auth-file` (never in argv).
#[derive(Deserialize)]
#[cfg_attr(test, derive(Debug, Clone, PartialEq, Eq))]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum DltAuth {
    Bearer {
        token_env: String,
    },
    ApiKey {
        api_key_env: String,
        name: String,
        #[serde(default)]
        location: DltApiKeyLocation,
    },
    HttpBasic {
        username_env: String,
        password_env: String,
    },
    Oauth2ClientCredentials {
        access_token_url: String,
        client_id_env: String,
        client_secret_env: String,
        #[serde(default)]
        scope: Option<String>,
    },
}

impl DltAuth {
    fn check_env(field: &str, var: &str) -> Result<()> {
        if !crate::secrets::is_env_var_name(var) {
            return Err(Error::ManifestValidation(format!(
                "dlt: `auth.{field}` must reference an environment-variable name matching \
                 [A-Za-z_][A-Za-z0-9_]*"
            )));
        }
        Ok(())
    }

    pub(super) fn validate(&self) -> Result<()> {
        match self {
            DltAuth::Bearer { token_env } => Self::check_env("token_env", token_env),
            DltAuth::ApiKey {
                api_key_env, name, ..
            } => {
                Self::check_env("api_key_env", api_key_env)?;
                if name.trim().is_empty() {
                    return Err(Error::ManifestValidation(
                        "dlt: `auth.name` must be non-empty".to_string(),
                    ));
                }
                Ok(())
            }
            DltAuth::HttpBasic {
                username_env,
                password_env,
            } => {
                Self::check_env("username_env", username_env)?;
                Self::check_env("password_env", password_env)
            }
            DltAuth::Oauth2ClientCredentials {
                access_token_url,
                client_id_env,
                client_secret_env,
                scope,
            } => {
                let parsed = url::Url::parse(access_token_url).map_err(|_| {
                    Error::ManifestValidation(
                        "dlt: `auth.access_token_url` must be a valid http/https URL".to_string(),
                    )
                })?;
                if !matches!(parsed.scheme(), "http" | "https")
                    || !parsed.username().is_empty()
                    || parsed.password().is_some()
                {
                    return Err(Error::ManifestValidation(
                        "dlt: `auth.access_token_url` must be an http/https URL without embedded credentials"
                            .to_string(),
                    ));
                }
                Self::check_env("client_id_env", client_id_env)?;
                Self::check_env("client_secret_env", client_secret_env)?;
                if let Some(s) = scope
                    && s.trim().is_empty()
                {
                    return Err(Error::ManifestValidation(
                        "dlt: `auth.scope` must be non-empty when set".to_string(),
                    ));
                }
                Ok(())
            }
        }
    }

    fn requirements(&self) -> Vec<crate::secrets::SecretRequirement> {
        match self {
            DltAuth::Bearer { token_env } => vec![crate::secrets::SecretRequirement {
                env_var: token_env.clone(),
                slot: "token".to_string(),
                group_kind: Some("bearer".to_string()),
                required: true,
                sensitive: true,
            }],
            DltAuth::ApiKey { api_key_env, .. } => vec![crate::secrets::SecretRequirement {
                env_var: api_key_env.clone(),
                slot: "api_key".to_string(),
                group_kind: Some("api_key".to_string()),
                required: true,
                sensitive: true,
            }],
            DltAuth::HttpBasic {
                username_env,
                password_env,
            } => vec![
                crate::secrets::SecretRequirement {
                    env_var: username_env.clone(),
                    slot: "username".to_string(),
                    group_kind: Some("http_basic".to_string()),
                    required: true,
                    sensitive: false,
                },
                crate::secrets::SecretRequirement {
                    env_var: password_env.clone(),
                    slot: "password".to_string(),
                    group_kind: Some("http_basic".to_string()),
                    required: true,
                    sensitive: true,
                },
            ],
            DltAuth::Oauth2ClientCredentials {
                client_id_env,
                client_secret_env,
                ..
            } => vec![
                crate::secrets::SecretRequirement {
                    env_var: client_id_env.clone(),
                    slot: "client_id".to_string(),
                    group_kind: Some("oauth2_client_credentials".to_string()),
                    required: true,
                    sensitive: false,
                },
                crate::secrets::SecretRequirement {
                    env_var: client_secret_env.clone(),
                    slot: "client_secret".to_string(),
                    group_kind: Some("oauth2_client_credentials".to_string()),
                    required: true,
                    sensitive: true,
                },
            ],
        }
    }

    pub(super) fn resolved_json(&self, ctx: &OpContext) -> Result<Vec<u8>> {
        let payload = match self {
            DltAuth::Bearer { token_env } => serde_json::json!({
                "type": "bearer",
                "token": ctx.secret(token_env)?,
            }),
            DltAuth::ApiKey {
                api_key_env,
                name,
                location,
            } => serde_json::json!({
                "type": "api_key",
                "api_key": ctx.secret(api_key_env)?,
                "name": name,
                "location": location.as_str(),
            }),
            DltAuth::HttpBasic {
                username_env,
                password_env,
            } => serde_json::json!({
                "type": "http_basic",
                "username": ctx.secret(username_env)?,
                "password": ctx.secret(password_env)?,
            }),
            DltAuth::Oauth2ClientCredentials {
                access_token_url,
                client_id_env,
                client_secret_env,
                scope,
            } => {
                let mut obj = serde_json::json!({
                    "type": "oauth2_client_credentials",
                    "access_token_url": access_token_url,
                    "client_id": ctx.secret(client_id_env)?,
                    "client_secret": ctx.secret(client_secret_env)?,
                });
                if let Some(scope) = scope {
                    obj["scope"] = serde_json::json!(scope);
                }
                obj
            }
        };
        serde_json::to_vec(&payload).map_err(|e| Error::StepExecution {
            step: "dlt".to_string(),
            source: std::io::Error::other(format!("dlt: serialize auth file: {e}")),
        })
    }
}

#[derive(Deserialize)]
#[cfg_attr(test, derive(Debug))]
#[serde(deny_unknown_fields)]
pub(super) struct DltConfig {
    /// dlt's `rest_api` configuration, passed to the script as JSON.
    source: serde_yaml::Mapping,
    /// Optional secret-backed authentication block passed via `--auth-file`.
    #[serde(default)]
    pub(super) auth: Option<DltAuth>,
    #[serde(default)]
    expect_total: Option<ExpectTotal>,
    /// Seconds to pause between requests. Omitted from the argv when unset.
    #[serde(default)]
    page_delay_seconds: Option<f64>,
    /// The JSON Lines file (the `produces` asset).
    out: String,
}

impl DltConfig {
    pub(super) fn parse(with: &Value) -> Result<Self> {
        // Two refusals said by key, which serde's own messages do not name.
        if let Some(source) = with.get("source")
            && !source.is_mapping()
        {
            let found = match source {
                Value::Null => "nothing",
                Value::Bool(_) => "a boolean",
                Value::Number(_) => "a number",
                Value::String(_) => "a string",
                Value::Sequence(_) => "a list",
                Value::Mapping(_) => "a mapping",
                Value::Tagged(_) => "a tagged value",
            };
            return Err(Error::ManifestValidation(format!(
                "dlt: `source` must be a mapping, dlt's `rest_api` configuration; found {}",
                found
            )));
        }
        if let Some(t) = with
            .get("expect_total")
            .and_then(|e| e.get("tolerance"))
            .and_then(Value::as_i64)
            && t < 0
        {
            return Err(Error::ManifestValidation(format!(
                "dlt: `expect_total.tolerance: {}` must be 0 or more",
                t
            )));
        }
        let cfg: Self = serde_yaml::from_value(with.clone()).map_err(|e| {
            Error::ManifestValidation(format!("dlt: invalid `with:` config: {}", e))
        })?;
        if let Some(d) = cfg.page_delay_seconds
            && !(d.is_finite() && d >= 0.0)
        {
            return Err(Error::ManifestValidation(format!(
                "dlt: `page_delay_seconds: {}` must be a finite number, 0 or more",
                d
            )));
        }
        if let Some(ref auth) = cfg.auth {
            auth.validate()?;
        }
        super::table_cells::check_fetch_dest("dlt", "out", &cfg.out)?;
        Self::refuse_literal_credential_headers(&Value::Mapping(cfg.source.clone()), "source")?;
        Ok(cfg)
    }

    /// Refuse literal `Authorization` or `Cookie` headers anywhere under `headers:` inside
    /// `source:` (such as `source.client.headers`, `source.resource_defaults.endpoint.headers`,
    /// or `source.resources[*].endpoint.headers`) so secret headers never enter `--source-json`.
    fn refuse_literal_credential_headers(value: &Value, at: &str) -> Result<()> {
        match value {
            Value::Mapping(map) => {
                for (k, v) in map {
                    let Some(key) = k.as_str() else { continue };
                    let here = format!("{at}.{key}");
                    if key == "headers"
                        && let Some(headers) = v.as_mapping()
                    {
                        for (hk, _) in headers {
                            if let Some(hdr) = hk.as_str()
                                && (hdr.eq_ignore_ascii_case("authorization")
                                    || hdr.eq_ignore_ascii_case("cookie"))
                            {
                                return Err(Error::ManifestValidation(format!(
                                    "dlt: literal `{hdr}` header in `{here}` is refused; \
                                     declare credentials under `with.auth:` referencing environment variables instead"
                                )));
                            }
                        }
                        continue;
                    }
                    if matches!(key, "params" | "json" | "data") {
                        continue;
                    }
                    Self::refuse_literal_credential_headers(v, &here)?;
                }
            }
            Value::Sequence(items) => {
                for (i, item) in items.iter().enumerate() {
                    Self::refuse_literal_credential_headers(item, &format!("{at}[{i}]"))?;
                }
            }
            _ => {}
        }
        Ok(())
    }

    /// Refuse a `source` mapping without a non-empty string `client.base_url`,
    /// matching `rest_fetch.py`'s pre-request guard so invalid drafts are caught
    /// at manifest load and during `check_operator_with`.
    fn validate_source(&self) -> Result<()> {
        let base_url = self
            .source
            .get(Value::String("client".to_string()))
            .and_then(Value::as_mapping)
            .and_then(|c| c.get(Value::String("base_url".to_string())))
            .and_then(Value::as_str);
        if base_url.is_none_or(|u| u.trim().is_empty()) {
            return Err(Error::ManifestValidation(
                "dlt: source has no client.base_url".to_string(),
            ));
        }
        Ok(())
    }

    /// `source` as the JSON the script reads. A value JSON would alter on the way is
    /// refused, naming its dotted path: a non-finite number (`.inf`, `.nan`), which
    /// serde_json writes as null; a YAML tagged value (`!foo bar`), which it writes as
    /// `{"!foo": "bar"}`; and a key that is not a string (`200:`, `true:`, `~:`), which
    /// it writes as a string or refuses. A key meant as text is quoted (`"200":`).
    fn source_json(&self) -> Result<String> {
        fn walk(value: &Value, at: &str) -> Result<()> {
            let refuse = |what: String| {
                Err(Error::ManifestValidation(format!(
                    "dlt: {at} {what}, which JSON cannot carry unchanged"
                )))
            };
            match value {
                Value::Number(n) if n.as_f64().is_some_and(|f| !f.is_finite()) => {
                    refuse(format!("is {}", n))
                }
                Value::Tagged(t) => refuse(format!("is a tagged value ({})", t.tag)),
                Value::Sequence(items) => items
                    .iter()
                    .enumerate()
                    .try_for_each(|(i, v)| walk(v, &format!("{at}[{i}]"))),
                Value::Mapping(map) => map.iter().try_for_each(|(k, v)| match k {
                    Value::String(k) => walk(v, &format!("{at}.{k}")),
                    other => refuse(format!(
                        "has the key {}, which is not a string; quote it",
                        serde_yaml::to_string(other).unwrap_or_default().trim_end()
                    )),
                }),
                _ => Ok(()),
            }
        }
        let source = Value::Mapping(self.source.clone());
        walk(&source, "source")?;
        serde_json::to_string(&source).map_err(|e| {
            Error::ManifestValidation(format!("dlt: source cannot be written as JSON: {}", e))
        })
    }
}

impl Operator for Dlt {
    fn name(&self) -> &'static str {
        "dlt"
    }

    fn ingress(&self) -> bool {
        true
    }

    fn reports_answer(&self) -> bool {
        true
    }

    fn version(&self) -> semver::Version {
        semver::Version::new(1, 1, 1)
    }

    fn assets(&self, with: &Value) -> Result<OpAssets> {
        let cfg = DltConfig::parse(with)?;
        cfg.validate_source()?;
        cfg.source_json()?;
        let mut assets = OpAssets::default();
        assets.record_produces(cfg.out.clone(), crate::asset_kind::AssetKind::File);
        Ok(assets)
    }

    fn required_secrets(&self, with: &Value) -> Result<Vec<crate::secrets::SecretRequirement>> {
        let cfg = DltConfig::parse(with)?;
        Ok(cfg
            .auth
            .as_ref()
            .map(DltAuth::requirements)
            .unwrap_or_default())
    }

    fn run(&self, with: &Value, ctx: &OpContext) -> Result<StepOutput> {
        let cfg = DltConfig::parse(with)?;
        cfg.validate_source()?;
        refuse_protected_writes("dlt", &[("out", &cfg.out)], ctx.dir)?;
        let (_answer_dir, auth_file) = if let Some(ref auth) = cfg.auth {
            let bytes = auth.resolved_json(ctx)?;
            let dir = crate::engine::AnswerDir::new().ok_or_else(|| Error::StepExecution {
                step: "dlt".to_string(),
                source: std::io::Error::other("dlt: could not create private temporary directory"),
            })?;
            let path = dir
                .write_private_file("auth.json", &bytes)
                .map_err(|source| Error::StepExecution {
                    step: "dlt".to_string(),
                    source,
                })?;
            (Some(dir), Some(path))
        } else {
            (None, None)
        };
        // Built before `out`'s parent, so a refused source creates nothing.
        let args = dlt_invocation(&cfg, ctx.dir, auth_file.as_deref())?;
        let out = ctx.dir.join(&cfg.out);
        if let Some(parent) = out.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        run_process("uv", &args, ctx, OutputMode::Capture, "dlt").map_err(dlt_answer)
    }
}

/// `e`, or what the API answered when the last line `rest_fetch.py` printed says so
/// (`arc-source-status: 404`). That line is for arc, so the message leaves it out.
pub(super) fn dlt_answer(e: Error) -> Error {
    let Error::StepFailed {
        code: 1, stderr, ..
    } = &e
    else {
        return e;
    };
    let said = stderr.trim_end();
    let (before, last) = said.rsplit_once('\n').unwrap_or(("", said));
    match last
        .strip_prefix("arc-source-status: ")
        .and_then(|code| code.trim().parse().ok())
    {
        Some(code) => source_answered(
            Answer::Status {
                code,
                retry_after: None,
            },
            before.to_string(),
        ),
        None => e,
    }
}

/// The full argv `run` hands `uv`: materialise the frozen script and build its
/// arguments. The source as one JSON argument, then the output, then each option the
/// step sets. `expect_total` passes its tolerance whenever it is set, the default 0
/// included. Resolved credentials never enter argv; when `auth_file` is `Some`, only
/// its mode-0600 path is passed via `--auth-file`.
pub(super) fn dlt_invocation(
    cfg: &DltConfig,
    dir: &Path,
    auth_file: Option<&Path>,
) -> Result<Vec<String>> {
    let source = cfg.source_json()?;
    let script = materialize_frozen_script_as("dlt", "1.1.1", DLT_SCRIPT_FILE, DLT_PY)?;
    let mut extra = vec![
        "--source-json".to_string(),
        source,
        "--out".to_string(),
        dir.join(&cfg.out).display().to_string(),
    ];
    if let Some(expect) = &cfg.expect_total {
        extra.push("--expect-total-path".to_string());
        extra.push(expect.path.clone());
        extra.push("--expect-total-tolerance".to_string());
        extra.push(expect.tolerance.to_string());
    }
    if let Some(d) = cfg.page_delay_seconds {
        extra.push("--page-delay-seconds".to_string());
        extra.push(d.to_string());
    }
    if let Some(auth_path) = auth_file {
        extra.push("--auth-file".to_string());
        extra.push(auth_path.display().to_string());
    }
    Ok(uv_run_args(&script.to_string_lossy(), &extra))
}
