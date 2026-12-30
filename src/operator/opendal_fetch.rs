//! opendal_fetch (ingress) — the same fetch over **Apache OpenDAL**, a single
//! operator that reads a scheme-dispatched `from` URL across 40+ backends
//! (http/https, s3, gcs, azblob, …) with a built-in `RetryLayer` (per-request
//! backoff, *on top of* the engine step-retry).
//!
//! MEASURED TRADE-OFF (2026-07-14 spike): OpenDAL's Http *builder* exposes only
//! basic-auth / bearer — no header setter — but arbitrary request headers (a SEC
//! User-Agent) ARE reachable by injecting a reqwest client (`default_headers`)
//! through a custom `ReqwestTransport` (wired below; proven on the live SEC
//! UA-gated fetch). The cost is +2 deps and ~25 lines of transport plumbing vs
//! ureq's one `.set(k, v)`. OpenDAL also buffers the whole object in memory
//! (blocking `read`) and needs a tokio runtime, where ureq streams with zero
//! runtime. OpenDAL's genuine win is **s3://securelake** and multi-backend
//! portability — one operator, many stores. Feature-gated behind `opendal`
//! (Cargo.toml) so the default binary stays lean.

use std::collections::BTreeMap;

use serde::Deserialize;
use serde_yaml::Value;

use crate::engine::StepOutput;
use crate::error::{Error, Result};
use crate::storage::OpendalCredential;

#[cfg(feature = "opendal")]
use super::headers_env::resolve_headers_env;
use super::headers_env::{HeaderSecret, headers_env_requirements, validate_headers_and_env};
#[cfg(not(feature = "opendal"))]
use super::transport_missing;
use super::{OpAssets, OpContext, Operator, store};
#[cfg(feature = "opendal")]
use super::{fetch_failed, now_unix};

pub(super) struct OpendalFetch;

#[derive(Deserialize)]
#[cfg_attr(test, derive(Debug))]
#[cfg_attr(not(feature = "opendal"), allow(dead_code))]
#[serde(deny_unknown_fields)]
pub(super) struct OpendalFetchConfig {
    /// Scheme-dispatched source: `https://host/key`, `s3://bucket/key`, `r2://…`, `gcs://…`, `azblob://…`,
    /// `ftp://…`, `sftp://…`, `webhdfs://…`, `swebhdfs://…`
    from: String,
    /// Destination path, relative to the manifest directory. Written atomically.
    to: String,
    /// Extra non-secret request headers (http/https only).
    #[serde(default)]
    headers: BTreeMap<String, String>,
    /// Secret-backed request headers resolved from declared environment variables (http/https only).
    #[serde(default)]
    pub(super) headers_env: BTreeMap<String, HeaderSecret>,
    /// Optional explicit credential referencing environment-variable names.
    #[serde(default)]
    pub(super) credential: Option<OpendalCredential>,
}

impl OpendalFetchConfig {
    pub(super) fn parse(with: &Value) -> Result<Self> {
        let cfg: Self = serde_yaml::from_value(with.clone()).map_err(|e| {
            Error::ManifestValidation(format!("opendal_fetch: invalid `with:` config: {}", e))
        })?;
        validate_headers_and_env("opendal_fetch", &cfg.headers, &cfg.headers_env)?;
        super::table_cells::check_fetch_dest("opendal_fetch", "to", &cfg.to)?;
        if let Some((scheme, _)) = cfg.from.split_once("://") {
            if !cfg.headers_env.is_empty() && !matches!(scheme, "http" | "https") {
                return Err(Error::ManifestValidation(format!(
                    "opendal_fetch: `headers_env` is only supported for http/https URLs, not '{scheme}://'"
                )));
            }
            if store::has_folders(scheme) {
                let place = store::parse_place(
                    "opendal_fetch",
                    "from",
                    &cfg.from,
                    cfg.credential.as_ref(),
                )?;
                store::require_file("opendal_fetch", "from", &place)?;
            } else {
                store::check_credential("opendal_fetch", scheme, cfg.credential.as_ref())?;
            }
        } else if let Some(ref cred) = cfg.credential {
            cred.validate("opendal_fetch")?;
        }
        Ok(cfg)
    }

    /// The non-secret headers the http(s) backend's client sends with every request.
    #[cfg(any(feature = "opendal", test))]
    pub(super) fn request_headers(&self) -> Vec<(String, String)> {
        self.headers
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect()
    }
}

impl Operator for OpendalFetch {
    fn name(&self) -> &'static str {
        "opendal_fetch"
    }

    fn ingress(&self) -> bool {
        true
    }

    fn reports_answer(&self) -> bool {
        true
    }

    fn writes_sidecar(&self) -> bool {
        true
    }

    fn version(&self) -> semver::Version {
        semver::Version::new(1, 0, 0)
    }

    fn assets(&self, with: &Value) -> Result<OpAssets> {
        let cfg = OpendalFetchConfig::parse(with)?;
        let mut assets = OpAssets::default();
        assets.record_produces(cfg.to.clone(), crate::asset_kind::AssetKind::File);
        Ok(assets)
    }

    fn required_secrets(&self, with: &Value) -> Result<Vec<crate::secrets::SecretRequirement>> {
        let cfg = OpendalFetchConfig::parse(with)?;
        let mut reqs = Vec::new();
        if let Some(ref cred) = cfg.credential {
            reqs.extend(cred.requirements());
        }
        reqs.extend(headers_env_requirements(&cfg.headers_env));
        Ok(reqs)
    }

    #[cfg(not(feature = "opendal"))]
    fn missing_feature(&self) -> Option<&'static str> {
        Some("opendal")
    }

    #[cfg(not(feature = "opendal"))]
    fn run(&self, _with: &Value, _ctx: &OpContext) -> Result<StepOutput> {
        Err(transport_missing(
            "opendal_fetch",
            "opendal_fetch",
            "opendal",
        ))
    }

    #[cfg(feature = "opendal")]
    fn run(&self, with: &Value, ctx: &OpContext) -> Result<StepOutput> {
        let cfg = OpendalFetchConfig::parse(with)?;
        let sidecar = format!("{}.arcmeta", cfg.to);
        super::packaged_script::refuse_protected_writes(
            "opendal_fetch",
            &[("to", &cfg.to), ("to", &sidecar)],
            ctx.dir,
        )?;
        let out = ctx.dir.join(&cfg.to);
        if let Some(parent) = out.parent() {
            let _ = std::fs::create_dir_all(parent);
        }

        let (scheme, rest) = cfg.from.split_once("://").ok_or_else(|| {
            Error::ManifestValidation(format!(
                "opendal_fetch: `from` must be a scheme URL (https://…, s3://…, r2://…, gcs://…, azblob://…, ftp://…, sftp://…, webhdfs://…, swebhdfs://…), got '{}'",
                cfg.from
            ))
        })?;
        // authority = host or bucket/container; path = the object key relative to backend root.
        let (authority, path) = rest.split_once('/').unwrap_or((rest, ""));

        let http_opts = if matches!(scheme, "http" | "https") {
            let secret_headers = resolve_headers_env(&cfg.headers_env, ctx)?;
            let credentialed = !secret_headers.is_empty() || cfg.credential.is_some();
            let headers = cfg
                .request_headers()
                .into_iter()
                .chain(secret_headers)
                .collect();
            Some(crate::storage::HttpOperatorOptions {
                headers,
                credentialed,
            })
        } else {
            None
        };

        let store = store::Store::open(
            "opendal_fetch",
            scheme,
            authority,
            cfg.credential.as_ref(),
            http_opts,
            ctx,
        )?;
        // The store is asked for the object's tag before its bytes, so a tag is never newer
        // than the bytes it is kept with: an object replaced in between is fetched again.
        let asked = now_unix();
        let etag = store.etag(path);
        if let Some(tag) = &etag
            && let Some(held) = crate::ingress_meta::read(&out)
            && held.url == cfg.from
            && held.request_headers == cfg.headers
            && held.etag.as_ref() == Some(tag)
            && crate::fetch_cache::hash_file(&out).is_ok_and(|hash| hash == held.sha256)
        {
            let mut meta = held;
            meta.asked_unix = asked;
            let _ = crate::ingress_meta::write(&out, &meta);
            return Ok(StepOutput {
                stderr: String::new(),
                stdout: None,
                report: None,
                child_run: None,
            });
        }
        let tmp = crate::new_file::part_beside(&out);
        let mut file = crate::new_file::create_new_file(&tmp)
            .map_err(|e| fetch_failed(format!("opendal_fetch: write {}: {}", tmp.display(), e)))?;
        let read = store.read(path, &mut file);
        drop(file);
        let sha256 = read
            .and_then(|()| {
                let place = |e| fetch_failed(format!("opendal_fetch: {}: {e}", out.display()));
                crate::fetch_cache::hash_file(&tmp)
                    .and_then(|sha256| std::fs::rename(&tmp, &out).map(|()| sha256))
                    .map_err(place)
            })
            .inspect_err(|_| {
                let _ = std::fs::remove_file(&tmp);
            })?;
        let _ = crate::ingress_meta::write(
            &out,
            &crate::ingress_meta::FetchMeta {
                url: cfg.from.clone(),
                request_headers: cfg.headers.clone(),
                etag,
                sha256,
                fetched_unix: now_unix(),
                asked_unix: asked,
                ..Default::default()
            },
        );

        Ok(StepOutput {
            stderr: String::new(),
            stdout: None,
            report: None,
            child_run: None,
        })
    }
}
