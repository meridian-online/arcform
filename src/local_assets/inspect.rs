//! Three-category storage inspector and domain-level operations for `arc assets`.
//!
//! Covers:
//! 1. **Operator packs** (`$ARCFORM_ASSETS_DIR` / `~/.arcform/assets`)
//! 2. **Cached datasets** (`$ARCFORM_FETCH_CACHE` / `~/.arcform/fetch-cache`)
//! 3. **Runtime artefacts** (FineType weights, DuckDB extensions, Working databases, `uv` cache)
//!
//! Kept free of `clap` types so library builds and future in-process callers can inspect
//! storage without pulling in the CLI parser.

use std::collections::{BTreeSet, HashSet};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};
use crate::fetch_cache::{CachedFetchEntry, FetchCache};
use crate::local_assets::catalogue::{PackCatalogue, PackDef, PackPolicy, PackRevision};
use crate::local_assets::store::{
    AssetIndex, AssetStore, InstalledRevision, InstalledVia, PackIndexEntry, dir_size_bytes,
    validate_pack_id,
};
use crate::local_assets::verify::{fast_check_pack, read_pack_manifest};
use crate::manifest::Manifest;
use crate::working_db;

/// High-level installation status for one operator pack row.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum OperatorPackStatus {
    NotDownloaded,
    InstalledCurrent,
    UpdateAvailable,
    Corrupt,
}

impl OperatorPackStatus {
    pub(crate) fn label(self) -> &'static str {
        match self {
            OperatorPackStatus::NotDownloaded => "not downloaded",
            OperatorPackStatus::InstalledCurrent => "installed (current)",
            OperatorPackStatus::UpdateAvailable => "update available",
            OperatorPackStatus::Corrupt => "corrupt",
        }
    }
}

/// How an open Protocol relates to a pack when `--protocol <dir>` is passed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ProtocolPinState {
    /// Protocol neither requires nor pins this pack.
    Unused,
    /// Protocol uses this rolling pack without an explicit pin in `packs:`.
    Floating,
    /// Protocol pins the latest revision in this binary's catalogue.
    PinnedCurrent,
    /// Protocol pins an older known revision; a newer revision exists in this catalogue.
    PinnedOlder,
    /// Protocol pins a revision not present in this binary's catalogue.
    PinnedUnknown,
}

/// Protocol-relative pin details attached to an [`OperatorPackSummary`] when
/// `arc assets list --protocol <dir>` is invoked.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ProtocolPinStatus {
    pub used: bool,
    pub state: ProtocolPinState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pinned_rev: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pinned_sha256: Option<String>,
    pub pinned_installed: bool,
    pub update_available: bool,
}

/// Summary row for one operator pack (one row per pack in the catalogue).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct OperatorPackSummary {
    pub id: String,
    pub name: String,
    pub description: String,
    pub operators: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub connections: Vec<String>,
    pub policy: PackPolicy,
    pub status: OperatorPackStatus,
    pub active_rev: Option<String>,
    pub latest_rev: Option<String>,
    pub installed_revisions: Vec<InstalledRevision>,
    pub total_installed_bytes: u64,
    pub download_bytes: u64,
    pub unpacked_bytes: u64,
    pub licence: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub protocol_pin_status: Option<ProtocolPinStatus>,
}

/// Summary of the shared HTTP fetch cache (`cached_datasets`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct CachedDatasetsSummary {
    pub path: Option<PathBuf>,
    pub file_count: usize,
    pub bytes: u64,
    pub entries: Vec<CachedFetchEntry>,
}

/// One compact aggregate row under [`RuntimeArtefactsSummary`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct RuntimeArtefactItem {
    pub id: String,
    pub name: String,
    pub bytes: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<PathBuf>,
    pub clearable: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clear_category: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

/// Summary of runtime-managed stores (`runtime_artefacts`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct RuntimeArtefactsSummary {
    pub bytes: u64,
    pub items: Vec<RuntimeArtefactItem>,
}

/// Complete three-category storage report returned by `arc assets list --json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct StorageSummary {
    pub assets_root: PathBuf,
    pub free_bytes: u64,
    pub total_bytes: u64,
    pub operator_packs: Vec<OperatorPackSummary>,
    pub cached_datasets: CachedDatasetsSummary,
    pub runtime_artefacts: RuntimeArtefactsSummary,
}

/// Catalogue revision metadata exposed by `arc assets inspect <pack-id> --json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct PackRevisionInfo {
    pub rev: String,
    pub released_at: String,
    pub pack_sha256: String,
    pub download_bytes: u64,
    pub unpacked_bytes: u64,
    pub licence: String,
    pub attribution_url: String,
    pub urls: Vec<String>,
    pub file_count: usize,
    pub installed: bool,
}

/// Installed revision detail exposed by `arc assets inspect <pack-id> --json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct InstalledRevisionInspect {
    pub rev: String,
    pub pack_sha256: String,
    pub installed_bytes: u64,
    pub installed_at: String,
    pub installed_via: InstalledVia,
    pub path: PathBuf,
    pub data_dir: PathBuf,
    pub file_count: usize,
    pub healthy: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Detailed single-pack inspection report returned by `arc assets inspect <pack-id> --json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct PackInspectReport {
    pub id: String,
    pub name: String,
    pub description: String,
    pub operators: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub connections: Vec<String>,
    pub policy: PackPolicy,
    pub status: OperatorPackStatus,
    pub active_rev: Option<String>,
    pub latest_rev: Option<String>,
    pub total_installed_bytes: u64,
    pub licence: String,
    pub attribution_url: String,
    pub installed_revisions: Vec<InstalledRevisionInspect>,
    pub available_revisions: Vec<PackRevisionInfo>,
}

/// Per-revision verification outcome returned by `arc assets verify --json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct VerifyRevisionResult {
    pub pack_id: String,
    pub rev: String,
    pub pack_sha256: String,
    pub path: PathBuf,
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Aggregate verification report returned by `arc assets verify [<pack-id>] --json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct VerifyReport {
    pub ok: bool,
    pub checked: usize,
    pub failed: usize,
    pub results: Vec<VerifyRevisionResult>,
}

/// Result returned by `arc assets remove <pack-id>[@<rev>] --json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct RemoveReport {
    pub pack_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rev: Option<String>,
    pub removed_revisions: Vec<String>,
    pub reclaimed_bytes: u64,
}

/// Disposable storage categories supported by `arc assets clear --category`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ClearCategory {
    CachedDatasets,
    WorkingDbs,
}

impl ClearCategory {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            ClearCategory::CachedDatasets => "cached-datasets",
            ClearCategory::WorkingDbs => "working-dbs",
        }
    }
}

/// Result returned by `arc assets clear --category <cat> --json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ClearReport {
    pub category: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<PathBuf>,
    pub reclaimed_bytes: u64,
}

/// Parse `<pack-id>` or `<pack-id>@<rev>`, validating the pack slug and rejecting an
/// empty revision after `@`.
pub(crate) fn parse_pack_spec(spec: &str) -> Result<(&str, Option<&str>)> {
    match spec.split_once('@') {
        Some((pack_id, rev)) => {
            validate_pack_id(pack_id)?;
            let rev = rev.trim();
            if rev.is_empty() {
                return Err(Error::LocalAssetInvalidId {
                    pack_id: spec.to_string(),
                    reason: "revision after '@' must not be empty".to_string(),
                });
            }
            Ok((pack_id, Some(rev)))
        }
        None => {
            validate_pack_id(spec)?;
            Ok((spec, None))
        }
    }
}

/// Inspect all three local storage categories without modifying any Protocol file.
pub(crate) fn inspect_storage(
    store: &AssetStore,
    catalogue: &PackCatalogue,
    protocol_dir: Option<&Path>,
) -> Result<StorageSummary> {
    let index = store.load_index()?;
    let free_bytes = store.free_bytes()?;

    let protocol_ctx = match protocol_dir {
        Some(dir) => Some(load_protocol_context(dir)?),
        None => None,
    };

    let mut operator_packs = Vec::with_capacity(catalogue.all().len());
    let mut seen_ids = HashSet::new();

    for def in catalogue.all() {
        seen_ids.insert(def.id.as_str());
        let entry = index.packs.get(&def.id);
        let summary = summarise_catalogue_pack(store, def, entry, protocol_ctx.as_ref());
        operator_packs.push(summary);
    }

    // Surface any installed pack present on disk/index that is no longer in the catalogue
    // so total_bytes stays truthful and the analyst can remove retired packs.
    for (pack_id, entry) in &index.packs {
        if seen_ids.contains(pack_id.as_str()) || entry.revisions.is_empty() {
            continue;
        }
        operator_packs.push(summarise_unlisted_pack(
            store,
            pack_id,
            entry,
            protocol_ctx.as_ref(),
        ));
    }

    let cached_datasets = inspect_cached_datasets()?;
    let runtime_artefacts = inspect_runtime_artefacts();

    let packs_bytes: u64 = operator_packs
        .iter()
        .map(|p| p.total_installed_bytes)
        .fold(0u64, u64::saturating_add);
    let total_bytes = packs_bytes
        .saturating_add(cached_datasets.bytes)
        .saturating_add(runtime_artefacts.bytes);

    Ok(StorageSummary {
        assets_root: store.root().to_path_buf(),
        free_bytes,
        total_bytes,
        operator_packs,
        cached_datasets,
        runtime_artefacts,
    })
}

/// Inspect one pack in full detail (installed revisions, paths, health, licence,
/// upstream URLs, file counts, sizes, and operators using it).
pub(crate) fn inspect_pack(
    store: &AssetStore,
    catalogue: &PackCatalogue,
    pack_id: &str,
) -> Result<PackInspectReport> {
    validate_pack_id(pack_id)?;
    let index = store.load_index()?;
    let def = catalogue.get(pack_id);
    let entry = index.packs.get(pack_id);

    if def.is_none() && entry.is_none_or(|e| e.revisions.is_empty()) {
        return Err(Error::LocalAssetUnknownPack {
            pack_id: pack_id.to_string(),
        });
    }

    let installed_raw = sorted_installed_revisions(store, pack_id, entry);
    let mut installed_revisions = Vec::with_capacity(installed_raw.len());
    let mut any_corrupt = false;
    for inst in &installed_raw {
        match fast_check_pack(inst) {
            Ok(manifest) => installed_revisions.push(InstalledRevisionInspect {
                rev: inst.rev.clone(),
                pack_sha256: inst.pack_sha256.clone(),
                installed_bytes: inst.installed_bytes,
                installed_at: inst.installed_at.clone(),
                installed_via: inst.installed_via,
                path: inst.path.clone(),
                data_dir: inst.data_dir(),
                file_count: manifest.files.len(),
                healthy: true,
                error: None,
            }),
            Err(e) => {
                any_corrupt = true;
                let file_count = read_pack_manifest(&inst.path, pack_id)
                    .map(|m| m.files.len())
                    .unwrap_or(0);
                installed_revisions.push(InstalledRevisionInspect {
                    rev: inst.rev.clone(),
                    pack_sha256: inst.pack_sha256.clone(),
                    installed_bytes: inst.installed_bytes,
                    installed_at: inst.installed_at.clone(),
                    installed_via: inst.installed_via,
                    path: inst.path.clone(),
                    data_dir: inst.data_dir(),
                    file_count,
                    healthy: false,
                    error: Some(e.to_string()),
                });
            }
        }
    }

    let total_installed_bytes = sum_installed_bytes(&installed_raw);
    let active_rev = active_revision_label(entry, &installed_raw);

    if let Some(def) = def {
        let status = compute_pack_status(def, entry, &installed_raw, any_corrupt);
        let latest = def.latest_revision();
        let available_revisions = def
            .revisions
            .iter()
            .map(|r| {
                let is_installed = installed_raw.iter().any(|inst| {
                    inst.rev == r.rev && inst.pack_sha256.eq_ignore_ascii_case(&r.pack_sha256)
                });
                PackRevisionInfo {
                    rev: r.rev.clone(),
                    released_at: r.released_at.clone(),
                    pack_sha256: r.pack_sha256.clone(),
                    download_bytes: r.download_bytes(),
                    unpacked_bytes: r.unpacked_bytes(),
                    licence: r.licence.clone(),
                    attribution_url: r.attribution_url.clone(),
                    urls: r.source.urls().into_iter().map(str::to_string).collect(),
                    file_count: r.source.file_count(),
                    installed: is_installed,
                }
            })
            .collect();

        Ok(PackInspectReport {
            id: def.id.clone(),
            name: def.name.clone(),
            description: def.description.clone(),
            operators: def.operators.clone(),
            connections: def.connections.clone(),
            policy: def.policy,
            status,
            active_rev,
            latest_rev: latest.map(|r| r.rev.clone()),
            total_installed_bytes,
            licence: latest.map(|r| r.licence.clone()).unwrap_or_default(),
            attribution_url: latest
                .map(|r| r.attribution_url.clone())
                .unwrap_or_default(),
            installed_revisions,
            available_revisions,
        })
    } else {
        let licence = installed_raw
            .first()
            .and_then(|inst| read_pack_manifest(&inst.path, pack_id).ok())
            .map(|m| m.licence)
            .unwrap_or_default();
        let status = if any_corrupt {
            OperatorPackStatus::Corrupt
        } else {
            OperatorPackStatus::InstalledCurrent
        };
        Ok(PackInspectReport {
            id: pack_id.to_string(),
            name: pack_id.to_string(),
            description: String::new(),
            operators: Vec::new(),
            connections: Vec::new(),
            policy: PackPolicy::Rolling,
            status,
            active_rev,
            latest_rev: None,
            total_installed_bytes,
            licence,
            attribution_url: String::new(),
            installed_revisions,
            available_revisions: Vec::new(),
        })
    }
}

/// Full SHA-256 verification of one installed pack or all installed packs.
pub(crate) fn verify_packs(store: &AssetStore, pack_id: Option<&str>) -> Result<VerifyReport> {
    let index = store.load_index()?;
    let targets: Vec<(String, Vec<InstalledRevision>)> = match pack_id {
        Some(id) => {
            validate_pack_id(id)?;
            let entry = index.packs.get(id);
            let revs = sorted_installed_revisions(store, id, entry);
            if revs.is_empty() {
                return Err(Error::LocalAssetNotInstalled {
                    pack_id: id.to_string(),
                });
            }
            vec![(id.to_string(), revs)]
        }
        None => index
            .packs
            .iter()
            .map(|(id, entry)| {
                (
                    id.clone(),
                    sorted_installed_revisions(store, id, Some(entry)),
                )
            })
            .collect(),
    };

    let mut results = Vec::new();
    let mut failed = 0usize;
    for (id, revs) in targets {
        for rev in revs {
            match store.full_verify(&rev) {
                Ok(()) => results.push(VerifyRevisionResult {
                    pack_id: id.clone(),
                    rev: rev.rev,
                    pack_sha256: rev.pack_sha256,
                    path: rev.path,
                    ok: true,
                    error: None,
                }),
                Err(e) => {
                    failed += 1;
                    results.push(VerifyRevisionResult {
                        pack_id: id.clone(),
                        rev: rev.rev,
                        pack_sha256: rev.pack_sha256,
                        path: rev.path,
                        ok: false,
                        error: Some(e.to_string()),
                    });
                }
            }
        }
    }

    let checked = results.len();
    Ok(VerifyReport {
        ok: failed == 0,
        checked,
        failed,
        results,
    })
}

/// Remove one installed revision (`rev = Some(...)`) or all installed revisions
/// (`rev = None`) of `pack_id`, returning the removed revision labels and reclaimed bytes.
pub(crate) fn remove_pack(
    store: &AssetStore,
    pack_id: &str,
    rev: Option<&str>,
) -> Result<RemoveReport> {
    validate_pack_id(pack_id)?;
    let before = store.load_index()?;
    let removed_revisions: Vec<String> = before
        .packs
        .get(pack_id)
        .map(|entry| {
            entry
                .revisions
                .iter()
                .filter(|r| match rev {
                    None => true,
                    Some(sel) => r.rev == sel || r.pack_sha256.eq_ignore_ascii_case(sel),
                })
                .map(|r| r.rev.clone())
                .collect()
        })
        .unwrap_or_default();

    let reclaimed_bytes = store.remove(pack_id, rev)?;
    Ok(RemoveReport {
        pack_id: pack_id.to_string(),
        rev: rev.map(str::to_string),
        removed_revisions,
        reclaimed_bytes,
    })
}

/// Clear one safe disposable storage category (`cached-datasets` or `working-dbs`).
/// Never touches operator packs.
pub(crate) fn clear_category(category: ClearCategory) -> Result<ClearReport> {
    match category {
        ClearCategory::CachedDatasets => match FetchCache::from_env() {
            Some(cache) => {
                let path = cache.root().to_path_buf();
                let reclaimed_bytes = cache.clear()?;
                Ok(ClearReport {
                    category: category.as_str().to_string(),
                    path: Some(path),
                    reclaimed_bytes,
                })
            }
            None => Ok(ClearReport {
                category: category.as_str().to_string(),
                path: None,
                reclaimed_bytes: 0,
            }),
        },
        ClearCategory::WorkingDbs => {
            let root = working_db::root_from_env()?;
            let reclaimed_bytes = working_db::clear(&root)?;
            Ok(ClearReport {
                category: category.as_str().to_string(),
                path: Some(root),
                reclaimed_bytes,
            })
        }
    }
}

/// Determine which installed packs in `catalogue` have a newer revision available.
pub(crate) fn packs_with_updates<'a>(
    store: &AssetStore,
    catalogue: &'a PackCatalogue,
    index: &AssetIndex,
) -> Vec<(&'a PackDef, &'a PackRevision)> {
    let mut updates = Vec::new();
    for def in catalogue.all() {
        let Some(latest) = def.latest_revision() else {
            continue;
        };
        let Some(entry) = index.packs.get(&def.id) else {
            continue;
        };
        if entry.revisions.is_empty() {
            continue;
        }
        let installed = sorted_installed_revisions(store, &def.id, Some(entry));
        let any_corrupt = installed.iter().any(|r| store.fast_check(r).is_err());
        if compute_pack_status(def, Some(entry), &installed, any_corrupt)
            == OperatorPackStatus::UpdateAvailable
        {
            updates.push((def, latest));
        }
    }
    updates
}

/// Format a byte count into a concise human-readable string (`0 B`, `512 B`, `141 MB`, `1.8 GB`).
pub(crate) fn format_bytes(bytes: u64) -> String {
    const KB: f64 = 1_000.0;
    const MB: f64 = 1_000_000.0;
    const GB: f64 = 1_000_000_000.0;

    let b = bytes as f64;
    if b >= GB {
        format!("{:.1} GB", b / GB)
    } else if b >= MB {
        let mb = b / MB;
        if mb >= 10.0 {
            format!("{mb:.0} MB")
        } else {
            format!("{mb:.1} MB")
        }
    } else if b >= KB {
        let kb = b / KB;
        if kb >= 10.0 {
            format!("{kb:.0} KB")
        } else {
            format!("{kb:.1} KB")
        }
    } else {
        format!("{bytes} B")
    }
}

struct ProtocolContext {
    manifest: Manifest,
    used_pack_ids: HashSet<String>,
}

fn load_protocol_context(protocol_dir: &Path) -> Result<ProtocolContext> {
    let manifest = Manifest::load(protocol_dir)?;
    let mut used_pack_ids: HashSet<String> = manifest.packs.keys().cloned().collect();
    for step in manifest.leaves_to_read() {
        if let Some(ref op_ref) = step.op
            && let Ok(reqs) = crate::operator::required_packs_for(op_ref, step.with.as_ref())
        {
            for req in reqs {
                used_pack_ids.insert(req.pack_id);
            }
        }
    }
    let uses_snowflake = manifest
        .connections
        .values()
        .any(|c| c.r#type == crate::connection::ConnectionType::Snowflake)
        || crate::connection::ConnectionType::from_engine_name(&manifest.engine)
            == Some(crate::connection::ConnectionType::Snowflake);
    if uses_snowflake
        && let Some((pack_id, _)) = crate::local_assets::catalogue::snowflake_driver_pack_for_host()
    {
        used_pack_ids.insert(pack_id.to_string());
    }
    Ok(ProtocolContext {
        manifest,
        used_pack_ids,
    })
}

fn summarise_catalogue_pack(
    store: &AssetStore,
    def: &PackDef,
    entry: Option<&PackIndexEntry>,
    protocol: Option<&ProtocolContext>,
) -> OperatorPackSummary {
    let installed_revisions = sorted_installed_revisions(store, &def.id, entry);
    let any_corrupt = installed_revisions
        .iter()
        .any(|r| store.fast_check(r).is_err());
    let status = compute_pack_status(def, entry, &installed_revisions, any_corrupt);
    let active_rev = active_revision_label(entry, &installed_revisions);
    let total_installed_bytes = sum_installed_bytes(&installed_revisions);
    let latest = def.latest_revision();

    let protocol_pin_status = protocol.map(|ctx| {
        compute_protocol_pin_status(store, &def.id, Some(def), &installed_revisions, status, ctx)
    });

    OperatorPackSummary {
        id: def.id.clone(),
        name: def.name.clone(),
        description: def.description.clone(),
        operators: def.operators.clone(),
        connections: def.connections.clone(),
        policy: def.policy,
        status,
        active_rev,
        latest_rev: latest.map(|r| r.rev.clone()),
        installed_revisions,
        total_installed_bytes,
        download_bytes: latest.map_or(0, PackRevision::download_bytes),
        unpacked_bytes: latest.map_or(0, PackRevision::unpacked_bytes),
        licence: latest.map(|r| r.licence.clone()).unwrap_or_default(),
        protocol_pin_status,
    }
}

fn summarise_unlisted_pack(
    store: &AssetStore,
    pack_id: &str,
    entry: &PackIndexEntry,
    protocol: Option<&ProtocolContext>,
) -> OperatorPackSummary {
    let installed_revisions = sorted_installed_revisions(store, pack_id, Some(entry));
    let any_corrupt = installed_revisions
        .iter()
        .any(|r| store.fast_check(r).is_err());
    let status = if any_corrupt {
        OperatorPackStatus::Corrupt
    } else {
        OperatorPackStatus::InstalledCurrent
    };
    let active_rev = active_revision_label(Some(entry), &installed_revisions);
    let total_installed_bytes = sum_installed_bytes(&installed_revisions);
    let licence = installed_revisions
        .first()
        .and_then(|inst| read_pack_manifest(&inst.path, pack_id).ok())
        .map(|m| m.licence)
        .unwrap_or_default();
    let protocol_pin_status = protocol.map(|ctx| {
        compute_protocol_pin_status(store, pack_id, None, &installed_revisions, status, ctx)
    });

    OperatorPackSummary {
        id: pack_id.to_string(),
        name: pack_id.to_string(),
        description: String::new(),
        operators: Vec::new(),
        connections: Vec::new(),
        policy: PackPolicy::Rolling,
        status,
        active_rev,
        latest_rev: None,
        installed_revisions,
        total_installed_bytes,
        download_bytes: 0,
        unpacked_bytes: total_installed_bytes,
        licence,
        protocol_pin_status,
    }
}

fn compute_protocol_pin_status(
    store: &AssetStore,
    pack_id: &str,
    def: Option<&PackDef>,
    installed_revisions: &[InstalledRevision],
    pack_status: OperatorPackStatus,
    ctx: &ProtocolContext,
) -> ProtocolPinStatus {
    let used = ctx.used_pack_ids.contains(pack_id);
    if let Some(pin) = ctx.manifest.packs.get(pack_id) {
        let pinned_installed = installed_revisions.iter().any(|r| {
            r.rev == pin.rev
                && r.pack_sha256.eq_ignore_ascii_case(pin.sha256.trim())
                && store.fast_check(r).is_ok()
        });
        let (state, update_available) = match def {
            Some(def) => match def.find_revision(&pin.rev) {
                Some(known) if known.pack_sha256.eq_ignore_ascii_case(pin.sha256.trim()) => {
                    let is_latest = def.latest_revision().is_some_and(|latest| {
                        latest.rev == pin.rev
                            && latest.pack_sha256.eq_ignore_ascii_case(pin.sha256.trim())
                    });
                    if is_latest {
                        (ProtocolPinState::PinnedCurrent, false)
                    } else {
                        (ProtocolPinState::PinnedOlder, true)
                    }
                }
                _ => (ProtocolPinState::PinnedUnknown, false),
            },
            None => (ProtocolPinState::PinnedUnknown, false),
        };
        return ProtocolPinStatus {
            used: true,
            state,
            pinned_rev: Some(pin.rev.clone()),
            pinned_sha256: Some(pin.sha256.clone()),
            pinned_installed,
            update_available,
        };
    }

    if used {
        return ProtocolPinStatus {
            used: true,
            state: ProtocolPinState::Floating,
            pinned_rev: None,
            pinned_sha256: None,
            pinned_installed: false,
            update_available: pack_status == OperatorPackStatus::UpdateAvailable,
        };
    }

    ProtocolPinStatus {
        used: false,
        state: ProtocolPinState::Unused,
        pinned_rev: None,
        pinned_sha256: None,
        pinned_installed: false,
        update_available: false,
    }
}

fn sorted_installed_revisions(
    store: &AssetStore,
    pack_id: &str,
    entry: Option<&PackIndexEntry>,
) -> Vec<InstalledRevision> {
    let Some(entry) = entry else {
        return Vec::new();
    };
    let mut revs: Vec<InstalledRevision> = entry
        .revisions
        .iter()
        .map(|r| store.to_installed_revision(pack_id, r))
        .collect();
    // Stable sort by RFC3339 timestamp descending preserves `index.json` newest-inserted-first
    // order when two revisions share the same second.
    revs.sort_by(|a, b| b.installed_at.cmp(&a.installed_at));
    revs
}

fn active_revision_label(
    entry: Option<&PackIndexEntry>,
    installed: &[InstalledRevision],
) -> Option<String> {
    if let Some(active_sha) = entry.and_then(|e| e.active_rolling.as_deref())
        && let Some(found) = installed
            .iter()
            .find(|r| r.pack_sha256.eq_ignore_ascii_case(active_sha))
    {
        return Some(found.rev.clone());
    }
    installed.first().map(|r| r.rev.clone())
}

fn sum_installed_bytes(installed: &[InstalledRevision]) -> u64 {
    let mut seen_shas = BTreeSet::new();
    let mut total = 0u64;
    for rev in installed {
        if seen_shas.insert(rev.pack_sha256.to_ascii_lowercase()) {
            total = total.saturating_add(rev.installed_bytes);
        }
    }
    total
}

fn compute_pack_status(
    def: &PackDef,
    entry: Option<&PackIndexEntry>,
    installed: &[InstalledRevision],
    any_corrupt: bool,
) -> OperatorPackStatus {
    if installed.is_empty() {
        return OperatorPackStatus::NotDownloaded;
    }
    if any_corrupt {
        return OperatorPackStatus::Corrupt;
    }
    let Some(latest) = def.latest_revision() else {
        return OperatorPackStatus::InstalledCurrent;
    };

    let is_current = match def.policy {
        PackPolicy::Rolling => {
            if let Some(active_sha) = entry.and_then(|e| e.active_rolling.as_deref()) {
                active_sha.eq_ignore_ascii_case(&latest.pack_sha256)
            } else {
                installed.iter().any(|r| {
                    r.rev == latest.rev && r.pack_sha256.eq_ignore_ascii_case(&latest.pack_sha256)
                })
            }
        }
        PackPolicy::Pinned => installed.iter().any(|r| {
            r.rev == latest.rev && r.pack_sha256.eq_ignore_ascii_case(&latest.pack_sha256)
        }),
    };

    if is_current {
        OperatorPackStatus::InstalledCurrent
    } else {
        OperatorPackStatus::UpdateAvailable
    }
}

fn inspect_cached_datasets() -> Result<CachedDatasetsSummary> {
    let Some(cache) = FetchCache::from_env() else {
        return Ok(CachedDatasetsSummary {
            path: None,
            file_count: 0,
            bytes: 0,
            entries: Vec::new(),
        });
    };
    let entries = cache.list_entries()?;
    let file_count = entries.len();
    let bytes = cache.total_bytes();
    Ok(CachedDatasetsSummary {
        path: Some(cache.root().to_path_buf()),
        file_count,
        bytes,
        entries,
    })
}

fn inspect_runtime_artefacts() -> RuntimeArtefactsSummary {
    let home = dirs::home_dir();
    inspect_runtime_artefacts_with(home.as_deref())
}

fn inspect_runtime_artefacts_with(home: Option<&Path>) -> RuntimeArtefactsSummary {
    let mut items = Vec::new();

    if let Some((path, note)) = detect_finetype_weights_dir(home) {
        let bytes = dir_size_bytes(&path);
        items.push(RuntimeArtefactItem {
            id: "finetype_weights".to_string(),
            name: "FineType weights".to_string(),
            bytes,
            path: Some(path),
            clearable: false,
            clear_category: None,
            note,
        });
    }

    if let Some(path) = detect_duckdb_extensions_dir(home) {
        let bytes = dir_size_bytes(&path);
        items.push(RuntimeArtefactItem {
            id: "duckdb_extensions".to_string(),
            name: "DuckDB extensions".to_string(),
            bytes,
            path: Some(path),
            clearable: false,
            clear_category: None,
            note: None,
        });
    }

    if let Ok(db_root) = working_db::root_from_env() {
        let bytes = working_db::dir_bytes(&db_root);
        items.push(RuntimeArtefactItem {
            id: "working_dbs".to_string(),
            name: "Working databases".to_string(),
            bytes,
            path: Some(db_root),
            clearable: true,
            clear_category: Some(ClearCategory::WorkingDbs.as_str().to_string()),
            note: None,
        });
    }

    if let Some(path) = detect_uv_cache_dir(home) {
        let bytes = dir_size_bytes(&path);
        items.push(RuntimeArtefactItem {
            id: "uv_cache".to_string(),
            name: "Python environments (uv)".to_string(),
            bytes,
            path: Some(path),
            clearable: false,
            clear_category: None,
            note: None,
        });
    }

    let bytes = items
        .iter()
        .map(|i| i.bytes)
        .fold(0u64, u64::saturating_add);
    RuntimeArtefactsSummary { bytes, items }
}

fn non_empty_env_path(var: &str) -> Option<PathBuf> {
    std::env::var_os(var)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

fn detect_finetype_weights_dir(home: Option<&Path>) -> Option<(PathBuf, Option<String>)> {
    if let Some(bundled) = non_empty_env_path("BRIGHTFIELD_FINETYPE_MODEL")
        && bundled.exists()
    {
        return Some((bundled, Some("Bundled".to_string())));
    }
    if let Some(explicit) = non_empty_env_path("FINETYPE_MODEL_DIR")
        && explicit.exists()
    {
        return Some((explicit, None));
    }
    let hf_base = non_empty_env_path("HF_HOME")
        .or_else(|| home.map(|h| h.join(".cache").join("huggingface")));
    if let Some(base) = hf_base {
        let candidate = base.join("hub").join("models--meridian-online--finetype");
        if candidate.exists() {
            return Some((candidate, None));
        }
    }
    None
}

fn detect_duckdb_extensions_dir(home: Option<&Path>) -> Option<PathBuf> {
    if let Some(explicit) = non_empty_env_path("DUCKDB_EXTENSION_DIRECTORY") {
        return explicit.exists().then_some(explicit);
    }
    let default = home?.join(".duckdb").join("extensions");
    default.exists().then_some(default)
}

fn detect_uv_cache_dir(home: Option<&Path>) -> Option<PathBuf> {
    if let Some(explicit) = non_empty_env_path("UV_CACHE_DIR") {
        return explicit.exists().then_some(explicit);
    }
    if let Some(xdg) = non_empty_env_path("XDG_CACHE_HOME") {
        let p = xdg.join("uv");
        if p.exists() {
            return Some(p);
        }
    }
    let home = home?;
    #[cfg(target_os = "macos")]
    {
        let mac_cache = home.join("Library").join("Caches").join("uv");
        if mac_cache.exists() {
            return Some(mac_cache);
        }
    }
    let xdg_default = home.join(".cache").join("uv");
    xdg_default.exists().then_some(xdg_default)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::local_assets::catalogue::{PackFileSpec, PackSource, compute_pack_sha256};

    #[test]
    fn parse_pack_spec_splits_optional_revision_and_rejects_malformed() {
        assert_eq!(parse_pack_spec("libpostal").unwrap(), ("libpostal", None));
        assert_eq!(
            parse_pack_spec("clip-vit-b32@2026-01").unwrap(),
            ("clip-vit-b32", Some("2026-01"))
        );
        assert!(parse_pack_spec("").is_err());
        assert!(parse_pack_spec("@2026-01").is_err());
        assert!(parse_pack_spec("clip-vit-b32@").is_err());
        assert!(parse_pack_spec("clip-vit-b32@   ").is_err());
        assert!(parse_pack_spec("../escape@2026-01").is_err());
    }

    #[test]
    fn a_pack_in_several_archives_reports_the_files_of_all_of_them() {
        let dir = tempfile::tempdir().unwrap();
        let store = AssetStore::at(dir.path().join("assets"));
        let report = inspect_pack(&store, &PackCatalogue::builtin(), "libpostal").unwrap();
        let revision = &report.available_revisions[0];
        assert_eq!((revision.urls.len(), revision.file_count), (2, 7));
        assert!(!revision.installed);
    }

    #[test]
    fn format_bytes_scales_cleanly_across_units() {
        assert_eq!(format_bytes(0), "0 B");
        assert_eq!(format_bytes(512), "512 B");
        assert_eq!(format_bytes(1_500), "1.5 KB");
        assert_eq!(format_bytes(42_000), "42 KB");
        assert_eq!(format_bytes(2_500_000), "2.5 MB");
        assert_eq!(format_bytes(141_000_000), "141 MB");
        assert_eq!(format_bytes(1_800_000_000), "1.8 GB");
    }

    #[test]
    fn sum_installed_bytes_deduplicates_shared_pack_sha256() {
        let sha = "a".repeat(64);
        let revs = vec![
            InstalledRevision {
                rev: "2026-02".to_string(),
                pack_sha256: sha.clone(),
                installed_bytes: 500,
                installed_at: "2026-02-01T00:00:00Z".to_string(),
                installed_via: InstalledVia::Pinned,
                path: PathBuf::from("/tmp/a"),
            },
            InstalledRevision {
                rev: "2026-01".to_string(),
                pack_sha256: sha,
                installed_bytes: 500,
                installed_at: "2026-01-01T00:00:00Z".to_string(),
                installed_via: InstalledVia::Pinned,
                path: PathBuf::from("/tmp/a"),
            },
            InstalledRevision {
                rev: "2025-12".to_string(),
                pack_sha256: "b".repeat(64),
                installed_bytes: 300,
                installed_at: "2025-12-01T00:00:00Z".to_string(),
                installed_via: InstalledVia::Pinned,
                path: PathBuf::from("/tmp/b"),
            },
        ];
        assert_eq!(sum_installed_bytes(&revs), 800);
    }

    #[test]
    fn compute_pack_status_handles_rolling_and_pinned_states() {
        let h1 = "1".repeat(64);
        let h2 = "2".repeat(64);
        let p1 = compute_pack_sha256(&[("a.bin".into(), h1.clone())]);
        let p2 = compute_pack_sha256(&[("a.bin".into(), h2.clone())]);

        let rev2 = PackRevision {
            rev: "2026-02".into(),
            released_at: "2026-02-01".into(),
            source: PackSource::Files(vec![PackFileSpec {
                rel_path: "a.bin".into(),
                url: "https://example.invalid/a2.bin".into(),
                sha256: h2,
                download_bytes: 20,
            }]),
            pack_sha256: p2.clone(),
            licence: "MIT".into(),
            attribution_url: "https://example.invalid".into(),
        };
        let rev1 = PackRevision {
            rev: "2026-01".into(),
            released_at: "2026-01-01".into(),
            source: PackSource::Files(vec![PackFileSpec {
                rel_path: "a.bin".into(),
                url: "https://example.invalid/a1.bin".into(),
                sha256: h1,
                download_bytes: 10,
            }]),
            pack_sha256: p1.clone(),
            licence: "MIT".into(),
            attribution_url: "https://example.invalid".into(),
        };
        let def = PackDef {
            id: "demo".into(),
            name: "Demo".into(),
            description: "Demo".into(),
            operators: vec![],
            connections: Vec::new(),
            policy: PackPolicy::Rolling,
            revisions: vec![rev2, rev1],
        };

        assert_eq!(
            compute_pack_status(&def, None, &[], false),
            OperatorPackStatus::NotDownloaded
        );

        let inst_old = InstalledRevision {
            rev: "2026-01".into(),
            pack_sha256: p1.clone(),
            installed_bytes: 10,
            installed_at: "2026-01-01T00:00:00Z".into(),
            installed_via: InstalledVia::Rolling,
            path: PathBuf::from("/tmp/1"),
        };
        let entry_old = PackIndexEntry {
            active_rolling: Some(p1),
            revisions: vec![],
        };
        assert_eq!(
            compute_pack_status(
                &def,
                Some(&entry_old),
                std::slice::from_ref(&inst_old),
                true
            ),
            OperatorPackStatus::Corrupt
        );
        assert_eq!(
            compute_pack_status(&def, Some(&entry_old), &[inst_old], false),
            OperatorPackStatus::UpdateAvailable
        );

        let inst_new = InstalledRevision {
            rev: "2026-02".into(),
            pack_sha256: p2.clone(),
            installed_bytes: 20,
            installed_at: "2026-02-01T00:00:00Z".into(),
            installed_via: InstalledVia::Rolling,
            path: PathBuf::from("/tmp/2"),
        };
        let entry_new = PackIndexEntry {
            active_rolling: Some(p2),
            revisions: vec![],
        };
        assert_eq!(
            compute_pack_status(&def, Some(&entry_new), &[inst_new], false),
            OperatorPackStatus::InstalledCurrent
        );
    }

    #[test]
    fn load_protocol_context_marks_snowflake_driver_pack_used_when_connection_declared() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("arcform.yaml"),
            "name: sf_proto\nconnections:\n  wh:\n    type: snowflake\n    host: acme\n    database: ANALYTICS\nsteps: []\n",
        )
        .unwrap();
        let ctx = load_protocol_context(dir.path()).unwrap();
        if let Some((pack_id, _)) = crate::local_assets::catalogue::snowflake_driver_pack_for_host()
        {
            assert!(
                ctx.used_pack_ids.contains(pack_id),
                "expected Snowflake driver pack '{pack_id}' in used_pack_ids: {:?}",
                ctx.used_pack_ids
            );

            // Snowflake driver pack exposes `connections: ["snowflake"]` in both
            // `summarise_catalogue_pack` and `inspect_pack`, while operator-only packs
            // omit `connections` from JSON and still round-trip through serde.
            let store = AssetStore::at(dir.path().join("empty_assets"));
            let catalogue = PackCatalogue::builtin();
            let sf_def = catalogue.get(pack_id).expect("snowflake driver pack");
            let sf_summary = summarise_catalogue_pack(&store, sf_def, None, Some(&ctx));
            assert_eq!(sf_summary.connections, vec!["snowflake".to_string()]);
            let sf_summary_json = serde_json::to_value(&sf_summary).unwrap();
            assert_eq!(
                sf_summary_json["connections"],
                serde_json::json!(["snowflake"])
            );

            let sf_inspect = inspect_pack(&store, &catalogue, pack_id).unwrap();
            assert_eq!(sf_inspect.connections, vec!["snowflake".to_string()]);
            let sf_inspect_json = serde_json::to_value(&sf_inspect).unwrap();
            assert_eq!(
                sf_inspect_json["connections"],
                serde_json::json!(["snowflake"])
            );

            if let Some(op_def) = catalogue.get("clip-vit-b32") {
                let op_summary = summarise_catalogue_pack(&store, op_def, None, None);
                let mut op_json = serde_json::to_value(&op_summary).unwrap();
                assert!(
                    op_json.get("connections").is_none(),
                    "empty connections must be omitted from OperatorPackSummary JSON: {op_json}"
                );
                let round_tripped: OperatorPackSummary =
                    serde_json::from_value(op_json.clone()).unwrap();
                assert!(round_tripped.connections.is_empty());

                let op_inspect = inspect_pack(&store, &catalogue, &op_def.id).unwrap();
                let op_inspect_json = serde_json::to_value(&op_inspect).unwrap();
                assert!(
                    op_inspect_json.get("connections").is_none(),
                    "empty connections must be omitted from PackInspectReport JSON: {op_inspect_json}"
                );
                let round_tripped_inspect: PackInspectReport =
                    serde_json::from_value(op_inspect_json).unwrap();
                assert!(round_tripped_inspect.connections.is_empty());
                op_json.as_object_mut().unwrap().remove("connections");
            }
        }
    }
}
