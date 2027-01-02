//! Verified asset downloader, safe archive extraction, and atomic pack installation.
//!
//! Network transfers are gated behind `#[cfg(feature = "http-fetch")]` so a library-only
//! build (`default-features = false`) pulls in neither `ureq` nor its TLS stack. Pure
//! extraction, verification, staging, and progress-throttling logic are always compiled.

// Consumed across the CLI and runner; allowed while Task 3/4 callers are not yet wired.
#![allow(dead_code)]

use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use flate2::read::GzDecoder;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::error::{Error, Result};
use crate::local_assets::catalogue::{
    ArchiveFormat, ExpectedFile, PackDef, PackRevision, PackSource, compute_pack_sha256,
};
use crate::local_assets::store::{
    AssetStore, IndexedRevision, InstalledRevision, InstalledVia, validate_pack_id,
    validate_pack_sha256,
};
use crate::local_assets::verify::{
    PACK_DATA_DIR, PACK_MANIFEST_FILENAME, PackManifest, PackManifestFile, validate_rel_path,
};

/// Minimum interval between intermediate [`DownloadEvent::PackProgress`] callbacks (10 Hz).
const PROGRESS_INTERVAL: Duration = Duration::from_millis(100);

/// Maximum disk-space safety margin added on top of transfer + unpacked size (64 MiB).
const MAX_DISK_MARGIN_BYTES: u64 = 64 * 1024 * 1024;

/// Structured lifecycle events emitted during [`pull_pack`].
///
/// Serialises directly as the NDJSON contract for `arc assets pull --json` and
/// `arc assets update --json`.
#[allow(clippy::enum_variant_names)]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub(crate) enum DownloadEvent {
    PackStart {
        pack_id: String,
        rev: String,
        download_bytes: u64,
        unpacked_bytes: u64,
    },
    PackProgress {
        pack_id: String,
        downloaded_bytes: u64,
        total_bytes: u64,
        bytes_per_sec: u64,
    },
    PackVerifying {
        pack_id: String,
    },
    PackExtracting {
        pack_id: String,
    },
    PackComplete {
        pack_id: String,
        rev: String,
        pack_sha256: String,
        installed_bytes: u64,
        path: PathBuf,
    },
    PackError {
        pack_id: String,
        code: String,
        message: String,
    },
}

/// Disk space required before starting a transfer for `source`:
/// - `Archive` and `Archives`: `unpacked_bytes` plus the `download_bytes` of the largest
///   single archive (each is deleted once extracted, before the next is fetched), plus a
///   safety margin.
/// - `Files`: `unpacked_bytes` plus a safety margin.
pub(crate) fn required_disk_bytes(source: &PackSource) -> u64 {
    let base = match source {
        PackSource::Files(_) => source.unpacked_bytes(),
        // Archives are unpacked one at a time, each removed before the next is fetched.
        _ => {
            let archives = source.archives().iter();
            let largest = archives.map(|a| a.download_bytes).max().unwrap_or(0);
            source.unpacked_bytes().saturating_add(largest)
        }
    };
    let margin = (base / 20).min(MAX_DISK_MARGIN_BYTES);
    base.saturating_add(margin)
}

/// Throttles [`DownloadEvent::PackProgress`] callbacks to at most 10 Hz while ensuring
/// every non-empty transfer emits at least one progress event.
pub(crate) struct ProgressThrottle {
    pack_id: String,
    started_at: Instant,
    last_emitted_at: Option<Instant>,
    last_emitted_bytes: u64,
}

impl ProgressThrottle {
    pub(crate) fn new(pack_id: impl Into<String>) -> Self {
        Self {
            pack_id: pack_id.into(),
            started_at: Instant::now(),
            last_emitted_at: None,
            last_emitted_bytes: 0,
        }
    }

    pub(crate) fn record(
        &mut self,
        downloaded_bytes: u64,
        total_bytes: u64,
        on_event: &mut dyn FnMut(DownloadEvent),
    ) {
        let now = Instant::now();
        let should_emit = match self.last_emitted_at {
            None => downloaded_bytes > 0,
            Some(prev) => {
                downloaded_bytes > self.last_emitted_bytes
                    && now.duration_since(prev) >= PROGRESS_INTERVAL
            }
        };
        if should_emit {
            self.emit(now, downloaded_bytes, total_bytes, on_event);
        }
    }

    pub(crate) fn finish(
        &mut self,
        downloaded_bytes: u64,
        total_bytes: u64,
        on_event: &mut dyn FnMut(DownloadEvent),
    ) {
        if self.last_emitted_at.is_none() || downloaded_bytes > self.last_emitted_bytes {
            self.emit(Instant::now(), downloaded_bytes, total_bytes, on_event);
        }
    }

    fn emit(
        &mut self,
        now: Instant,
        downloaded_bytes: u64,
        total_bytes: u64,
        on_event: &mut dyn FnMut(DownloadEvent),
    ) {
        let elapsed_secs = now.duration_since(self.started_at).as_secs_f64();
        let bytes_per_sec = if elapsed_secs > 0.0 {
            (downloaded_bytes as f64 / elapsed_secs) as u64
        } else {
            downloaded_bytes
        };
        self.last_emitted_at = Some(now);
        self.last_emitted_bytes = downloaded_bytes;
        on_event(DownloadEvent::PackProgress {
            pack_id: self.pack_id.clone(),
            downloaded_bytes,
            total_bytes,
            bytes_per_sec,
        });
    }
}

/// RAII cleanup guard for a staging directory. Removes the directory on drop unless
/// [`Self::disarm`] is called after atomic promotion into `packs/`.
struct StagingGuard {
    path: PathBuf,
    armed: bool,
}

impl StagingGuard {
    fn new(path: PathBuf) -> Self {
        Self { path, armed: true }
    }

    fn path(&self) -> &Path {
        &self.path
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for StagingGuard {
    fn drop(&mut self) {
        if self.armed {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }
}

/// Download, SHA-256 verify, safely extract, and atomically commit `rev` of `def` into
/// `store`.
///
/// Guarantees:
/// - Cleans up dead-PID staging directories before starting.
/// - Acquires the per-pack advisory lock for the full install lifecycle.
/// - Checks free disk space before making any HTTP request.
/// - Streams downloads into `staging/<pack-id>-<pid>-<n>/`, verifies SHA-256 before
///   extracting or committing, deletes compressed archives immediately after extraction
///   (no double disk usage), and atomically promotes into `packs/<pack-id>/<pack_sha256>/`.
/// - Emits [`DownloadEvent::PackError`] on failure and leaves `packs/` untouched.
pub(crate) fn pull_pack(
    store: &AssetStore,
    def: &PackDef,
    rev: &PackRevision,
    via: InstalledVia,
    force: bool,
    on_event: &mut dyn FnMut(DownloadEvent),
) -> Result<InstalledRevision> {
    let result = pull_pack_inner(store, def, rev, via, force, on_event);
    if let Err(ref err) = result {
        on_event(DownloadEvent::PackError {
            pack_id: def.id.clone(),
            code: error_code(err).to_string(),
            message: err.to_string(),
        });
    }
    result
}

fn pull_pack_inner(
    store: &AssetStore,
    def: &PackDef,
    rev: &PackRevision,
    via: InstalledVia,
    force: bool,
    on_event: &mut dyn FnMut(DownloadEvent),
) -> Result<InstalledRevision> {
    validate_pack_id(&def.id)?;
    validate_pack_sha256(&def.id, &rev.pack_sha256)?;

    store.ensure_root()?;
    store.cleanup_stale_staging()?;

    let _pack_lock = store.lock_pack(&def.id)?;

    // Fast path: already installed and passes fast_check when not forced.
    if !force
        && let Some(existing) = find_installed_by_sha(store, &def.id, &rev.pack_sha256)?
        && store.fast_check(&existing).is_ok()
    {
        on_event(DownloadEvent::PackStart {
            pack_id: def.id.clone(),
            rev: rev.rev.clone(),
            download_bytes: rev.download_bytes(),
            unpacked_bytes: rev.unpacked_bytes(),
        });
        let record = IndexedRevision {
            rev: rev.rev.clone(),
            pack_sha256: rev.pack_sha256.clone(),
            installed_bytes: existing.installed_bytes,
            installed_at: existing.installed_at.clone(),
            installed_via: via,
        };
        let (installed, superseded_dirs) = store.commit_index_entry(&def.id, record)?;
        remove_superseded_dirs(&superseded_dirs);
        on_event(DownloadEvent::PackComplete {
            pack_id: def.id.clone(),
            rev: installed.rev.clone(),
            pack_sha256: installed.pack_sha256.clone(),
            installed_bytes: installed.installed_bytes,
            path: installed.path.clone(),
        });
        return Ok(installed);
    }

    // Disk-space pre-check BEFORE touching the network.
    let needed = required_disk_bytes(&rev.source);
    let available = store.free_bytes()?;
    if available < needed {
        return Err(Error::LocalAssetInsufficientSpace {
            pack_id: def.id.clone(),
            needed_bytes: needed,
            available_bytes: available,
        });
    }

    let staging_dir = store.allocate_staging_dir(&def.id)?;
    let mut staging_guard = StagingGuard::new(staging_dir);
    let data_dir = staging_guard.path().join(PACK_DATA_DIR);
    std::fs::create_dir_all(&data_dir).map_err(|source| Error::LocalAssetStoreIo {
        path: data_dir.clone(),
        source,
    })?;

    on_event(DownloadEvent::PackStart {
        pack_id: def.id.clone(),
        rev: rev.rev.clone(),
        download_bytes: rev.download_bytes(),
        unpacked_bytes: rev.unpacked_bytes(),
    });

    let mut throttle = ProgressThrottle::new(&def.id);
    let manifest_files = match &rev.source {
        PackSource::Archive(_) | PackSource::Archives(_) => {
            let total_bytes = rev.download_bytes();
            let archive_path = staging_guard.path().join("archive.part");
            let mut downloaded_so_far = 0u64;
            let mut collected: Vec<PackManifestFile> = Vec::new();

            for archive in rev.source.archives() {
                let (actual_archive_sha, bytes) = stream_url_to_file(
                    FileDownload {
                        pack_id: &def.id,
                        url: &archive.url,
                        dest: &archive_path,
                        expected_bytes: archive.download_bytes,
                        base_downloaded: downloaded_so_far,
                        total_bytes,
                    },
                    &mut throttle,
                    on_event,
                )?;
                downloaded_so_far = downloaded_so_far.saturating_add(bytes);
                throttle.finish(downloaded_so_far, total_bytes, on_event);

                on_event(DownloadEvent::PackVerifying {
                    pack_id: def.id.clone(),
                });
                if !actual_archive_sha.eq_ignore_ascii_case(archive.sha256.trim()) {
                    return Err(Error::LocalAssetDigestMismatch {
                        pack_id: def.id.clone(),
                        target: format!("archive {}", archive.url),
                        expected: archive.sha256.to_ascii_lowercase(),
                        actual: actual_archive_sha,
                    });
                }

                on_event(DownloadEvent::PackExtracting {
                    pack_id: def.id.clone(),
                });
                let extracted = extract_archive(archive.format, &archive_path, &data_dir, &def.id)?;

                // Remove the downloaded archive immediately so only the unpacked payload
                // survives on disk (no double disk usage).
                std::fs::remove_file(&archive_path).map_err(|source| Error::LocalAssetStoreIo {
                    path: archive_path.clone(),
                    source,
                })?;

                verify_archive_contents(&def.id, &archive.files, &extracted)?;
                if let Some(twice) = extracted
                    .iter()
                    .find(|f| collected.iter().any(|c| c.rel_path == f.rel_path))
                {
                    return Err(Error::LocalAssetExtract {
                        pack_id: def.id.clone(),
                        detail: format!("two archives hold the file '{}'", twice.rel_path),
                    });
                }
                collected.extend(extracted);
            }
            collected.sort_by(|a, b| a.rel_path.cmp(&b.rel_path));
            verify_pack_digest(&def.id, rev, &collected)?;
            collected
        }
        PackSource::Files(file_specs) => {
            let total_bytes = rev.download_bytes();
            let mut downloaded_so_far = 0u64;
            let mut collected: Vec<PackManifestFile> = Vec::with_capacity(file_specs.len());

            for spec in file_specs {
                let (canonical, rel_path) =
                    validate_rel_path(&spec.rel_path).map_err(|detail| {
                        Error::LocalAssetExtract {
                            pack_id: def.id.clone(),
                            detail: format!("unsafe target path '{}': {detail}", spec.rel_path),
                        }
                    })?;
                let dest = data_dir.join(&rel_path);
                if let Some(parent) = dest.parent() {
                    std::fs::create_dir_all(parent).map_err(|source| Error::LocalAssetStoreIo {
                        path: parent.to_path_buf(),
                        source,
                    })?;
                }
                let (actual_sha, bytes) = stream_url_to_file(
                    FileDownload {
                        pack_id: &def.id,
                        url: &spec.url,
                        dest: &dest,
                        expected_bytes: spec.download_bytes,
                        base_downloaded: downloaded_so_far,
                        total_bytes,
                    },
                    &mut throttle,
                    on_event,
                )?;
                downloaded_so_far = downloaded_so_far.saturating_add(bytes);
                collected.push(PackManifestFile {
                    rel_path: canonical,
                    sha256: actual_sha,
                    bytes,
                });
            }
            throttle.finish(downloaded_so_far, total_bytes, on_event);

            on_event(DownloadEvent::PackVerifying {
                pack_id: def.id.clone(),
            });
            for (spec, got) in file_specs.iter().zip(collected.iter()) {
                if !got.sha256.eq_ignore_ascii_case(spec.sha256.trim()) {
                    return Err(Error::LocalAssetDigestMismatch {
                        pack_id: def.id.clone(),
                        target: got.rel_path.clone(),
                        expected: spec.sha256.to_ascii_lowercase(),
                        actual: got.sha256.clone(),
                    });
                }
            }
            collected.sort_by(|a, b| a.rel_path.cmp(&b.rel_path));
            verify_pack_digest(&def.id, rev, &collected)?;
            collected
        }
    };

    let installed_bytes: u64 = manifest_files.iter().map(|f| f.bytes).sum();
    let installed_at = humantime::format_rfc3339_seconds(SystemTime::now()).to_string();

    let manifest = PackManifest {
        id: def.id.clone(),
        rev: rev.rev.clone(),
        pack_sha256: rev.pack_sha256.clone(),
        files: manifest_files,
        installed_bytes,
        installed_at: installed_at.clone(),
        licence: rev.licence.clone(),
    };
    write_pack_manifest(staging_guard.path(), &manifest)?;

    // Atomically promote staging dir into `packs/<pack-id>/<pack_sha256>/`.
    let final_dir = store.pack_dir(&def.id, &rev.pack_sha256);
    if let Some(parent) = final_dir.parent() {
        std::fs::create_dir_all(parent).map_err(|source| Error::LocalAssetStoreIo {
            path: parent.to_path_buf(),
            source,
        })?;
    }

    if final_dir.exists() {
        let swap_dir = store.allocate_swap_dir(&def.id)?;
        std::fs::rename(&final_dir, &swap_dir).map_err(|source| Error::LocalAssetStoreIo {
            path: final_dir.clone(),
            source,
        })?;
        if let Err(source) = std::fs::rename(staging_guard.path(), &final_dir) {
            let _ = std::fs::rename(&swap_dir, &final_dir);
            return Err(Error::LocalAssetStoreIo {
                path: final_dir,
                source,
            });
        }
        staging_guard.disarm();
        let _ = std::fs::remove_dir_all(&swap_dir);
    } else {
        std::fs::rename(staging_guard.path(), &final_dir).map_err(|source| {
            Error::LocalAssetStoreIo {
                path: final_dir.clone(),
                source,
            }
        })?;
        staging_guard.disarm();
    }

    let record = IndexedRevision {
        rev: rev.rev.clone(),
        pack_sha256: rev.pack_sha256.clone(),
        installed_bytes,
        installed_at,
        installed_via: via,
    };
    let (installed, superseded_dirs) = store.commit_index_entry(&def.id, record)?;
    remove_superseded_dirs(&superseded_dirs);

    on_event(DownloadEvent::PackComplete {
        pack_id: def.id.clone(),
        rev: installed.rev.clone(),
        pack_sha256: installed.pack_sha256.clone(),
        installed_bytes: installed.installed_bytes,
        path: installed.path.clone(),
    });

    Ok(installed)
}

fn find_installed_by_sha(
    store: &AssetStore,
    pack_id: &str,
    pack_sha256: &str,
) -> Result<Option<InstalledRevision>> {
    let index = store.load_index()?;
    let Some(entry) = index.packs.get(pack_id) else {
        return Ok(None);
    };
    Ok(entry
        .revisions
        .iter()
        .find(|r| r.pack_sha256.eq_ignore_ascii_case(pack_sha256))
        .map(|r| store.to_installed_revision(pack_id, r)))
}

fn remove_superseded_dirs(dirs: &[PathBuf]) {
    for dir in dirs {
        if dir.exists() {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

fn write_pack_manifest(staging_dir: &Path, manifest: &PackManifest) -> Result<()> {
    let path = staging_dir.join(PACK_MANIFEST_FILENAME);
    let bytes = serde_json::to_vec_pretty(manifest).map_err(|e| Error::LocalAssetStoreIo {
        path: path.clone(),
        source: std::io::Error::other(e),
    })?;
    let mut f = File::create(&path).map_err(|source| Error::LocalAssetStoreIo {
        path: path.clone(),
        source,
    })?;
    f.write_all(&bytes)
        .and_then(|()| f.write_all(b"\n"))
        .and_then(|()| f.sync_all())
        .map_err(|source| Error::LocalAssetStoreIo { path, source })
}

fn verify_archive_contents(
    pack_id: &str,
    expected: &[ExpectedFile],
    extracted: &[PackManifestFile],
) -> Result<()> {
    if extracted.is_empty() {
        return Err(Error::LocalAssetExtract {
            pack_id: pack_id.to_string(),
            detail: "archive contained no regular files".to_string(),
        });
    }

    if !expected.is_empty() {
        let by_path: BTreeMap<&str, &PackManifestFile> =
            extracted.iter().map(|f| (f.rel_path.as_str(), f)).collect();
        let mut expected_set = BTreeSet::new();

        for exp in expected {
            let (canonical, _) =
                validate_rel_path(&exp.rel_path).map_err(|detail| Error::LocalAssetExtract {
                    pack_id: pack_id.to_string(),
                    detail: format!("invalid expected file path '{}': {detail}", exp.rel_path),
                })?;
            let Some(got) = by_path.get(canonical.as_str()) else {
                return Err(Error::LocalAssetExtract {
                    pack_id: pack_id.to_string(),
                    detail: format!("archive is missing expected file '{canonical}'"),
                });
            };
            if !got.sha256.eq_ignore_ascii_case(exp.sha256.trim()) {
                return Err(Error::LocalAssetDigestMismatch {
                    pack_id: pack_id.to_string(),
                    target: canonical,
                    expected: exp.sha256.to_ascii_lowercase(),
                    actual: got.sha256.clone(),
                });
            }
            if got.bytes != exp.bytes {
                return Err(Error::LocalAssetExtract {
                    pack_id: pack_id.to_string(),
                    detail: format!(
                        "extracted file '{canonical}' has {} bytes, expected {}",
                        got.bytes, exp.bytes
                    ),
                });
            }
            expected_set.insert(canonical);
        }

        for got in extracted {
            if !expected_set.contains(&got.rel_path) {
                return Err(Error::LocalAssetExtract {
                    pack_id: pack_id.to_string(),
                    detail: format!("archive contained unexpected file '{}'", got.rel_path),
                });
            }
        }
    }

    Ok(())
}

fn verify_pack_digest(pack_id: &str, rev: &PackRevision, files: &[PackManifestFile]) -> Result<()> {
    let pairs: Vec<(String, String)> = files
        .iter()
        .map(|f| (f.rel_path.clone(), f.sha256.clone()))
        .collect();
    let actual = compute_pack_sha256(&pairs);
    if !actual.eq_ignore_ascii_case(rev.pack_sha256.trim()) {
        return Err(Error::LocalAssetDigestMismatch {
            pack_id: pack_id.to_string(),
            target: "unpacked pack_sha256".to_string(),
            expected: rev.pack_sha256.to_ascii_lowercase(),
            actual,
        });
    }
    Ok(())
}

/// Safely extract a `.tar.gz` or `.zip` archive into `data_dir`, refusing path
/// traversal (`..`), absolute paths, drive prefixes, backslashes, duplicate paths,
/// symlinks, hardlinks, and special device entries.
pub(crate) fn extract_archive(
    format: ArchiveFormat,
    archive_path: &Path,
    data_dir: &Path,
    pack_id: &str,
) -> Result<Vec<PackManifestFile>> {
    match format {
        ArchiveFormat::TarGz => extract_tar_gz(archive_path, data_dir, pack_id),
        ArchiveFormat::Zip => extract_zip(archive_path, data_dir, pack_id),
    }
}

/// Safely extract a `.tar.gz` archive into `data_dir`, returning sorted file manifests
/// with computed SHA-256 digests and byte counts.
pub(crate) fn extract_tar_gz(
    archive_path: &Path,
    data_dir: &Path,
    pack_id: &str,
) -> Result<Vec<PackManifestFile>> {
    let file = File::open(archive_path).map_err(|source| Error::LocalAssetStoreIo {
        path: archive_path.to_path_buf(),
        source,
    })?;
    let decoder = GzDecoder::new(file);
    let mut archive = tar::Archive::new(decoder);

    let entries = archive.entries().map_err(|e| Error::LocalAssetExtract {
        pack_id: pack_id.to_string(),
        detail: format!("cannot read tar.gz entries: {e}"),
    })?;

    let mut extracted = Vec::new();
    let mut seen_paths = BTreeSet::new();

    for entry_res in entries {
        let mut entry = entry_res.map_err(|e| Error::LocalAssetExtract {
            pack_id: pack_id.to_string(),
            detail: format!("corrupt tar.gz entry: {e}"),
        })?;
        let entry_type = entry.header().entry_type();

        if matches!(
            entry_type,
            tar::EntryType::XGlobalHeader | tar::EntryType::XHeader
        ) {
            continue;
        }
        if matches!(entry_type, tar::EntryType::Symlink | tar::EntryType::Link) {
            let raw = String::from_utf8_lossy(&entry.path_bytes()).into_owned();
            return Err(Error::LocalAssetExtract {
                pack_id: pack_id.to_string(),
                detail: format!("symlinks and hardlinks are not allowed in pack archives: {raw:?}"),
            });
        }

        let raw_bytes = entry.path_bytes();
        let raw_path = std::str::from_utf8(&raw_bytes).map_err(|_| Error::LocalAssetExtract {
            pack_id: pack_id.to_string(),
            detail: "non-UTF-8 entry path in tar.gz archive".to_string(),
        })?;

        if entry_type == tar::EntryType::Directory {
            let trimmed = raw_path.trim_end_matches('/');
            if trimmed.is_empty() || trimmed == "." {
                continue;
            }
            let (_, rel_path) =
                validate_rel_path(trimmed).map_err(|detail| Error::LocalAssetExtract {
                    pack_id: pack_id.to_string(),
                    detail: format!("unsafe directory entry in tar.gz: {detail}"),
                })?;
            let target = data_dir.join(&rel_path);
            std::fs::create_dir_all(&target).map_err(|source| Error::LocalAssetStoreIo {
                path: target,
                source,
            })?;
            continue;
        }

        if !matches!(
            entry_type,
            tar::EntryType::Regular | tar::EntryType::Continuous
        ) {
            return Err(Error::LocalAssetExtract {
                pack_id: pack_id.to_string(),
                detail: format!(
                    "unsupported tar entry type {:?} for {raw_path:?}",
                    entry_type
                ),
            });
        }

        let (canonical, rel_path) =
            validate_rel_path(raw_path).map_err(|detail| Error::LocalAssetExtract {
                pack_id: pack_id.to_string(),
                detail: format!("unsafe file entry in tar.gz: {detail}"),
            })?;
        if !seen_paths.insert(canonical.clone()) {
            return Err(Error::LocalAssetExtract {
                pack_id: pack_id.to_string(),
                detail: format!("duplicate file entry '{canonical}' in tar.gz"),
            });
        }

        let target = data_dir.join(&rel_path);
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent).map_err(|source| Error::LocalAssetStoreIo {
                path: parent.to_path_buf(),
                source,
            })?;
        }
        let (sha256, bytes) = copy_stream_hashing(&mut entry, &target, pack_id)?;
        extracted.push(PackManifestFile {
            rel_path: canonical,
            sha256,
            bytes,
        });
    }

    extracted.sort_by(|a, b| a.rel_path.cmp(&b.rel_path));
    Ok(extracted)
}

/// Safely extract a `.zip` archive into `data_dir`, returning sorted file manifests with
/// computed SHA-256 digests and byte counts.
pub(crate) fn extract_zip(
    archive_path: &Path,
    data_dir: &Path,
    pack_id: &str,
) -> Result<Vec<PackManifestFile>> {
    let file = File::open(archive_path).map_err(|source| Error::LocalAssetStoreIo {
        path: archive_path.to_path_buf(),
        source,
    })?;
    let mut archive = zip::ZipArchive::new(file).map_err(|e| Error::LocalAssetExtract {
        pack_id: pack_id.to_string(),
        detail: format!("cannot open zip archive: {e}"),
    })?;

    let mut extracted = Vec::new();
    let mut seen_paths = BTreeSet::new();

    for i in 0..archive.len() {
        let mut entry = archive.by_index(i).map_err(|e| Error::LocalAssetExtract {
            pack_id: pack_id.to_string(),
            detail: format!("cannot read zip entry #{i}: {e}"),
        })?;
        let raw_name = entry
            .name()
            .map_err(|e| Error::LocalAssetExtract {
                pack_id: pack_id.to_string(),
                detail: format!("cannot read zip entry #{i} name: {e}"),
            })?
            .into_owned();

        let is_unix_symlink = entry
            .unix_mode()
            .is_some_and(|mode| (mode & 0o170000) == 0o120000);
        if entry.is_symlink() || is_unix_symlink {
            return Err(Error::LocalAssetExtract {
                pack_id: pack_id.to_string(),
                detail: format!("symlinks are not allowed in pack archives: {raw_name:?}"),
            });
        }

        if entry.is_dir() {
            let trimmed = raw_name.trim_end_matches('/');
            if trimmed.is_empty() || trimmed == "." {
                continue;
            }
            let (_, rel_path) =
                validate_rel_path(trimmed).map_err(|detail| Error::LocalAssetExtract {
                    pack_id: pack_id.to_string(),
                    detail: format!("unsafe directory entry in zip: {detail}"),
                })?;
            let target = data_dir.join(&rel_path);
            std::fs::create_dir_all(&target).map_err(|source| Error::LocalAssetStoreIo {
                path: target,
                source,
            })?;
            continue;
        }

        let (canonical, rel_path) =
            validate_rel_path(&raw_name).map_err(|detail| Error::LocalAssetExtract {
                pack_id: pack_id.to_string(),
                detail: format!("unsafe file entry in zip: {detail}"),
            })?;
        if !seen_paths.insert(canonical.clone()) {
            return Err(Error::LocalAssetExtract {
                pack_id: pack_id.to_string(),
                detail: format!("duplicate file entry '{canonical}' in zip"),
            });
        }

        let target = data_dir.join(&rel_path);
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent).map_err(|source| Error::LocalAssetStoreIo {
                path: parent.to_path_buf(),
                source,
            })?;
        }
        let (sha256, bytes) = copy_stream_hashing(&mut entry, &target, pack_id)?;
        extracted.push(PackManifestFile {
            rel_path: canonical,
            sha256,
            bytes,
        });
    }

    extracted.sort_by(|a, b| a.rel_path.cmp(&b.rel_path));
    Ok(extracted)
}

fn copy_stream_hashing<R: Read>(
    reader: &mut R,
    dest: &Path,
    pack_id: &str,
) -> Result<(String, u64)> {
    let mut out = File::create(dest).map_err(|source| Error::LocalAssetStoreIo {
        path: dest.to_path_buf(),
        source,
    })?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    let mut total = 0u64;
    loop {
        let n = reader
            .read(&mut buf)
            .map_err(|e| Error::LocalAssetExtract {
                pack_id: pack_id.to_string(),
                detail: format!("read error while extracting {}: {e}", dest.display()),
            })?;
        if n == 0 {
            break;
        }
        out.write_all(&buf[..n])
            .map_err(|source| Error::LocalAssetStoreIo {
                path: dest.to_path_buf(),
                source,
            })?;
        hasher.update(&buf[..n]);
        total = total.saturating_add(n as u64);
    }
    out.sync_all().map_err(|source| Error::LocalAssetStoreIo {
        path: dest.to_path_buf(),
        source,
    })?;
    Ok((format!("{:x}", hasher.finalize()), total))
}

/// One file of a pack to download, and where it falls in the pack's progress.
#[derive(Clone, Copy)]
#[cfg_attr(
    not(feature = "http-fetch"),
    expect(
        dead_code,
        reason = "a build without `http-fetch` refuses the download"
    )
)]
struct FileDownload<'a> {
    pack_id: &'a str,
    url: &'a str,
    dest: &'a Path,
    /// The size the pack declares; a longer response is refused. 0 sets no limit.
    expected_bytes: u64,
    /// What the pack's earlier files came to, out of `total_bytes` for all of them.
    base_downloaded: u64,
    total_bytes: u64,
}

#[cfg(feature = "http-fetch")]
fn stream_url_to_file(
    download: FileDownload<'_>,
    throttle: &mut ProgressThrottle,
    on_event: &mut dyn FnMut(DownloadEvent),
) -> Result<(String, u64)> {
    let FileDownload {
        pack_id,
        url,
        dest,
        expected_bytes,
        base_downloaded,
        total_bytes,
    } = download;
    const MAX_ATTEMPTS: usize = 3;
    const BACKOFF_MS: [u64; 2] = [100, 300];
    const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
    const READ_TIMEOUT: Duration = Duration::from_secs(120);
    const WRITE_TIMEOUT: Duration = Duration::from_secs(30);

    let agent = ureq::AgentBuilder::new()
        .timeout_connect(CONNECT_TIMEOUT)
        .timeout_read(READ_TIMEOUT)
        .timeout_write(WRITE_TIMEOUT)
        .user_agent(&crate::user_agent::naming_caller(&format!(
            "arcform/{}",
            env!("CARGO_PKG_VERSION")
        )))
        .build();

    let mut last_err = String::new();
    for attempt in 0..MAX_ATTEMPTS {
        let resp = match agent.get(url).call() {
            Ok(resp) => resp,
            Err(ureq::Error::Status(code, resp)) => {
                let status_text = resp.status_text().to_string();
                last_err = format!("HTTP {code} {status_text} from {url}");
                let retryable = code == 429 || code >= 500;
                if retryable && let Some(&delay_ms) = BACKOFF_MS.get(attempt) {
                    std::thread::sleep(Duration::from_millis(delay_ms));
                    continue;
                }
                return Err(Error::LocalAssetDownload {
                    pack_id: pack_id.to_string(),
                    detail: last_err,
                });
            }
            Err(ureq::Error::Transport(transport)) => {
                last_err = format!("transport error fetching {url}: {transport}");
                if let Some(&delay_ms) = BACKOFF_MS.get(attempt) {
                    std::thread::sleep(Duration::from_millis(delay_ms));
                    continue;
                }
                return Err(Error::LocalAssetDownload {
                    pack_id: pack_id.to_string(),
                    detail: last_err,
                });
            }
        };

        let mut reader = resp.into_reader();
        let mut out = File::create(dest).map_err(|source| Error::LocalAssetStoreIo {
            path: dest.to_path_buf(),
            source,
        })?;
        let mut hasher = Sha256::new();
        let mut buf = [0u8; 64 * 1024];
        let mut written = 0u64;
        let mut read_err: Option<std::io::Error> = None;

        loop {
            match reader.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    if expected_bytes > 0 && written.saturating_add(n as u64) > expected_bytes {
                        drop(out);
                        let _ = std::fs::remove_file(dest);
                        return Err(Error::LocalAssetDownload {
                            pack_id: pack_id.to_string(),
                            detail: format!(
                                "response from {url} exceeded expected size of {expected_bytes} bytes"
                            ),
                        });
                    }
                    out.write_all(&buf[..n])
                        .map_err(|source| Error::LocalAssetStoreIo {
                            path: dest.to_path_buf(),
                            source,
                        })?;
                    hasher.update(&buf[..n]);
                    written = written.saturating_add(n as u64);
                    throttle.record(
                        base_downloaded.saturating_add(written),
                        total_bytes,
                        on_event,
                    );
                }
                Err(e) => {
                    read_err = Some(e);
                    break;
                }
            }
        }

        if let Some(e) = read_err {
            drop(out);
            let _ = std::fs::remove_file(dest);
            last_err = format!("interrupted while reading {url}: {e}");
            if let Some(&delay_ms) = BACKOFF_MS.get(attempt) {
                std::thread::sleep(Duration::from_millis(delay_ms));
                continue;
            }
            return Err(Error::LocalAssetDownload {
                pack_id: pack_id.to_string(),
                detail: last_err,
            });
        }

        out.sync_all().map_err(|source| Error::LocalAssetStoreIo {
            path: dest.to_path_buf(),
            source,
        })?;
        return Ok((format!("{:x}", hasher.finalize()), written));
    }

    Err(Error::LocalAssetDownload {
        pack_id: pack_id.to_string(),
        detail: last_err,
    })
}

#[cfg(not(feature = "http-fetch"))]
fn stream_url_to_file(
    download: FileDownload<'_>,
    _throttle: &mut ProgressThrottle,
    _on_event: &mut dyn FnMut(DownloadEvent),
) -> Result<(String, u64)> {
    Err(Error::LocalAssetDownload {
        pack_id: download.pack_id.to_string(),
        detail: "HTTP downloads require building arcform with the `http-fetch` feature".to_string(),
    })
}

pub(crate) fn error_code(err: &Error) -> &'static str {
    match err {
        Error::LocalAssetInsufficientSpace { .. } => "insufficient_disk_space",
        Error::LocalAssetDigestMismatch { .. } => "sha256_mismatch",
        Error::LocalAssetExtract { .. } => "extract_failed",
        Error::LocalAssetDownload { .. } => "download_failed",
        Error::LocalAssetCorrupt { .. } => "pack_corrupt",
        Error::LocalAssetInvalidId { .. } => "invalid_pack_id",
        Error::LocalAssetUnknownPack { .. } => "unknown_pack",
        Error::LocalAssetUnknownRevision { .. } => "unknown_revision",
        Error::LocalAssetNotInstalled { .. } => "not_installed",
        _ => "store_error",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::local_assets::catalogue::{PackArchive, PackFileSpec, PackPolicy};
    use crate::manifest::PackPin;
    use crate::state::content_hash;
    use flate2::Compression;
    use flate2::write::GzEncoder;
    use std::io::Cursor;
    use std::net::{TcpListener, TcpStream};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::thread;

    /// Minimal local HTTP server serving static byte routes on `127.0.0.1:0` (zero external network).
    struct LocalHttpServer {
        base_url: String,
        requests: Arc<AtomicUsize>,
        stop: Arc<AtomicBool>,
        handle: Option<thread::JoinHandle<()>>,
    }

    impl LocalHttpServer {
        fn start(routes: Vec<(&str, Vec<u8>)>) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            listener.set_nonblocking(true).unwrap();
            let addr = listener.local_addr().unwrap();
            let route_map: BTreeMap<String, Vec<u8>> = routes
                .into_iter()
                .map(|(k, v)| (k.to_string(), v))
                .collect();
            let requests = Arc::new(AtomicUsize::new(0));
            let stop = Arc::new(AtomicBool::new(false));
            let req_clone = Arc::clone(&requests);
            let stop_clone = Arc::clone(&stop);

            let handle = thread::spawn(move || {
                while !stop_clone.load(Ordering::Relaxed) {
                    match listener.accept() {
                        Ok((stream, _)) => {
                            req_clone.fetch_add(1, Ordering::Relaxed);
                            let _ = handle_conn(stream, &route_map);
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(5));
                        }
                        Err(_) => break,
                    }
                }
            });

            Self {
                base_url: format!("http://{addr}"),
                requests,
                stop,
                handle: Some(handle),
            }
        }

        fn url(&self, path: &str) -> String {
            format!("{}{}", self.base_url, path)
        }

        fn request_count(&self) -> usize {
            self.requests.load(Ordering::Relaxed)
        }
    }

    impl Drop for LocalHttpServer {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Relaxed);
            if let Some(h) = self.handle.take() {
                let _ = h.join();
            }
        }
    }

    fn handle_conn(
        mut stream: TcpStream,
        routes: &BTreeMap<String, Vec<u8>>,
    ) -> std::io::Result<()> {
        stream.set_nonblocking(false)?;
        stream.set_read_timeout(Some(Duration::from_secs(5)))?;
        let mut buf = [0u8; 4096];
        let n = stream.read(&mut buf)?;
        let req = String::from_utf8_lossy(&buf[..n]);
        let path = req
            .lines()
            .next()
            .and_then(|line| line.split_whitespace().nth(1))
            .unwrap_or("/");
        if let Some(body) = routes.get(path) {
            let header = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            stream.write_all(header.as_bytes())?;
            stream.write_all(body)?;
        } else {
            let body = b"not found";
            let header = format!(
                "HTTP/1.1 404 Not Found\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            stream.write_all(header.as_bytes())?;
            stream.write_all(body)?;
        }
        stream.flush()
    }

    fn build_tar_gz(files: &[(&str, &[u8])]) -> Vec<u8> {
        let encoder = GzEncoder::new(Vec::new(), Compression::default());
        let mut builder = tar::Builder::new(encoder);
        for (path, bytes) in files {
            let mut header = tar::Header::new_gnu();
            header.set_size(bytes.len() as u64);
            header.set_mode(0o644);
            header.set_cksum();
            builder.append_data(&mut header, *path, *bytes).unwrap();
        }
        builder.into_inner().unwrap().finish().unwrap()
    }

    /// Build a raw `.tar.gz` whose header path bypasses `tar::Builder`'s own validation,
    /// so hostile paths (`../outside.txt`, `/tmp/abs.txt`) and symlinks are genuinely tested.
    fn build_hostile_tar_gz(
        raw_path: &str,
        entry_type: tar::EntryType,
        link_target: Option<&str>,
        data: &[u8],
    ) -> Vec<u8> {
        let mut header = tar::Header::new_gnu();
        let raw_bytes = header.as_mut_bytes();
        let name_bytes = raw_path.as_bytes();
        raw_bytes[..name_bytes.len()].copy_from_slice(name_bytes);
        header.set_entry_type(entry_type);
        header.set_mode(0o644);
        header.set_size(if entry_type == tar::EntryType::Regular {
            data.len() as u64
        } else {
            0
        });
        if let Some(target) = link_target {
            let tb = target.as_bytes();
            let link_slot = &mut header.as_mut_bytes()[157..157 + tb.len()];
            link_slot.copy_from_slice(tb);
        }
        header.set_cksum();

        let mut tar_bytes = Vec::new();
        tar_bytes.extend_from_slice(header.as_bytes());
        if entry_type == tar::EntryType::Regular {
            tar_bytes.extend_from_slice(data);
            let rem = data.len() % 512;
            if rem != 0 {
                tar_bytes.resize(tar_bytes.len() + (512 - rem), 0);
            }
        }
        // Two 512-byte zero blocks terminate a tar stream.
        tar_bytes.resize(tar_bytes.len() + 1024, 0);

        let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(&tar_bytes).unwrap();
        encoder.finish().unwrap()
    }

    fn build_zip(files: &[(&str, &[u8])]) -> Vec<u8> {
        let mut cursor = Cursor::new(Vec::new());
        {
            let mut zip = zip::ZipWriter::new(&mut cursor);
            let opts = zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Deflated);
            for (path, bytes) in files {
                zip.start_file(*path, opts).unwrap();
                zip.write_all(bytes).unwrap();
            }
            zip.finish().unwrap();
        }
        cursor.into_inner()
    }

    fn build_symlink_zip(name: &str, target: &str) -> Vec<u8> {
        let mut cursor = Cursor::new(Vec::new());
        {
            let mut zip = zip::ZipWriter::new(&mut cursor);
            let opts = zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Stored)
                .unix_permissions(0o120777);
            zip.add_symlink(name, target, opts).unwrap();
            zip.finish().unwrap();
        }
        cursor.into_inner()
    }

    fn make_archive_pack(
        id: &str,
        rev_tag: &str,
        policy: PackPolicy,
        format: ArchiveFormat,
        url: String,
        archive_bytes: &[u8],
        members: &[(&str, &[u8])],
    ) -> (PackDef, PackRevision) {
        let expected: Vec<ExpectedFile> = members
            .iter()
            .map(|(p, b)| ExpectedFile {
                rel_path: (*p).to_string(),
                sha256: content_hash(b),
                bytes: b.len() as u64,
            })
            .collect();
        let pairs: Vec<(String, String)> = expected
            .iter()
            .map(|e| (e.rel_path.clone(), e.sha256.clone()))
            .collect();
        let pack_sha256 = compute_pack_sha256(&pairs);
        let unpacked_bytes: u64 = expected.iter().map(|e| e.bytes).sum();
        let rev = PackRevision {
            rev: rev_tag.to_string(),
            released_at: "2026-12-01".to_string(),
            source: PackSource::Archive(PackArchive {
                format,
                url,
                sha256: content_hash(archive_bytes),
                download_bytes: archive_bytes.len() as u64,
                unpacked_bytes,
                files: expected,
            }),
            pack_sha256,
            licence: "MIT".to_string(),
            attribution_url: "https://example.invalid/pack".to_string(),
        };
        let def = PackDef {
            id: id.to_string(),
            name: format!("Test pack {id}"),
            description: "Fixture pack for local HTTP tests".to_string(),
            operators: vec!["test.op".to_string()],
            connections: Vec::new(),
            policy,
            revisions: vec![rev.clone()],
        };
        (def, rev)
    }

    fn collect_all_paths(root: &Path) -> Vec<PathBuf> {
        let mut out = Vec::new();
        fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
            let Ok(entries) = std::fs::read_dir(dir) else {
                return;
            };
            for e in entries.flatten() {
                let p = e.path();
                if p.is_dir() {
                    walk(&p, out);
                } else {
                    out.push(p);
                }
            }
        }
        walk(root, &mut out);
        out
    }

    #[cfg(feature = "http-fetch")]
    #[test]
    fn pull_archive_pack_verifies_sha256_extracts_deletes_archive_and_commits_atomically() {
        let tar_members: &[(&str, &[u8])] = &[
            ("weights/model.bin", b"tar-model-bytes-0123456789"),
            ("vocab.txt", b"alpha\nbeta\ngamma\n"),
        ];
        let tar_bytes = build_tar_gz(tar_members);

        let zip_members: &[(&str, &[u8])] = &[
            ("nested/table.dat", b"zip-table-bytes-abcdef"),
            ("README.txt", b"hello zip pack\n"),
        ];
        let zip_bytes = build_zip(zip_members);

        let server = LocalHttpServer::start(vec![
            ("/pack.tar.gz", tar_bytes.clone()),
            ("/pack.zip", zip_bytes.clone()),
        ]);

        let tmp = tempfile::tempdir().unwrap();
        let store = AssetStore::at(tmp.path().join("assets"));

        // 1. Pull .tar.gz archive pack
        let (tar_def, tar_rev) = make_archive_pack(
            "demo-tar",
            "2026-12",
            PackPolicy::Rolling,
            ArchiveFormat::TarGz,
            server.url("/pack.tar.gz"),
            &tar_bytes,
            tar_members,
        );
        let mut events = Vec::new();
        let installed = pull_pack(
            &store,
            &tar_def,
            &tar_rev,
            InstalledVia::Rolling,
            false,
            &mut |ev| events.push(ev),
        )
        .unwrap();

        assert_eq!(installed.rev, "2026-12");
        assert_eq!(installed.pack_sha256, tar_rev.pack_sha256);
        assert_eq!(
            installed.path,
            store
                .root()
                .join("packs")
                .join("demo-tar")
                .join(&tar_rev.pack_sha256)
        );
        assert_eq!(
            std::fs::read(installed.data_dir().join("weights/model.bin")).unwrap(),
            b"tar-model-bytes-0123456789"
        );
        assert_eq!(
            std::fs::read(installed.data_dir().join("vocab.txt")).unwrap(),
            b"alpha\nbeta\ngamma\n"
        );
        assert!(installed.manifest_path().exists(), "pack.json must exist");
        store.fast_check(&installed).unwrap();
        store.full_verify(&installed).unwrap();

        // Confirm no .tar.gz / .part archive survives anywhere under the store root.
        let remaining_files = collect_all_paths(store.root());
        assert!(
            !remaining_files.iter().any(|p| {
                let s = p.to_string_lossy();
                s.ends_with(".tar.gz") || s.ends_with(".part") || s.contains("/staging/")
            }),
            "no archive or staging file may remain on disk: {remaining_files:?}"
        );

        // Confirm event sequence: PackStart -> PackProgress -> PackVerifying -> PackExtracting -> PackComplete
        assert!(matches!(
            events.first(),
            Some(DownloadEvent::PackStart { .. })
        ));
        assert!(
            events
                .iter()
                .any(|e| matches!(e, DownloadEvent::PackProgress { .. }))
        );
        assert!(
            events
                .iter()
                .any(|e| matches!(e, DownloadEvent::PackVerifying { .. }))
        );
        assert!(
            events
                .iter()
                .any(|e| matches!(e, DownloadEvent::PackExtracting { .. }))
        );
        assert!(matches!(
            events.last(),
            Some(DownloadEvent::PackComplete { .. })
        ));

        // 2. Pull .zip archive pack
        let (zip_def, zip_rev) = make_archive_pack(
            "demo-zip",
            "2026-12",
            PackPolicy::Pinned,
            ArchiveFormat::Zip,
            server.url("/pack.zip"),
            &zip_bytes,
            zip_members,
        );
        let mut zip_events = Vec::new();
        let zip_installed = pull_pack(
            &store,
            &zip_def,
            &zip_rev,
            InstalledVia::Pinned,
            false,
            &mut |ev| zip_events.push(ev),
        )
        .unwrap();

        assert_eq!(
            std::fs::read(zip_installed.data_dir().join("nested/table.dat")).unwrap(),
            b"zip-table-bytes-abcdef"
        );
        assert!(zip_installed.manifest_path().exists());
        store.full_verify(&zip_installed).unwrap();
        assert!(!collect_all_paths(store.root()).iter().any(|p| {
            p.to_string_lossy().ends_with(".zip") || p.to_string_lossy().ends_with(".part")
        }));
        assert!(
            zip_events
                .iter()
                .any(|e| matches!(e, DownloadEvent::PackExtracting { .. }))
        );
        assert!(matches!(
            zip_events.last(),
            Some(DownloadEvent::PackComplete { .. })
        ));
    }

    #[cfg(feature = "http-fetch")]
    #[test]
    fn a_pack_in_two_archives_lands_as_one_and_no_file_may_be_in_both() {
        let tables: &[(&str, &[u8])] = &[("tables/words.dat", b"words")];
        let model: &[(&str, &[u8])] = &[("model/a.dat", b"model-a"), ("model/b.dat", b"b")];
        let (tables_gz, model_gz) = (build_tar_gz(tables), build_tar_gz(model));
        let server = LocalHttpServer::start(vec![
            ("/tables.tar.gz", tables_gz.clone()),
            ("/model.tar.gz", model_gz.clone()),
        ]);
        let part = |path: &str, bytes: &[u8], members: &[(&str, &[u8])]| {
            let (_, rev) = make_archive_pack(
                "part",
                "1",
                PackPolicy::Rolling,
                ArchiveFormat::TarGz,
                server.url(path),
                bytes,
                members,
            );
            rev.source.archives()[0].clone()
        };
        let first = part("/tables.tar.gz", &tables_gz, tables);
        let second = part("/model.tar.gz", &model_gz, model);
        let two = |archives: Vec<PackArchive>, members: &[(&str, &[u8])]| {
            let (mut def, mut rev) = make_archive_pack(
                "in-parts",
                "1",
                PackPolicy::Rolling,
                ArchiveFormat::TarGz,
                String::new(),
                b"",
                members,
            );
            rev.source = PackSource::Archives(archives);
            def.revisions = vec![rev.clone()];
            (def, rev)
        };

        let tmp = tempfile::tempdir().unwrap();
        let store = AssetStore::at(tmp.path().join("assets"));
        let (def, rev) = two(
            vec![first.clone(), second.clone()],
            &[tables, model].concat(),
        );
        let total = (tables_gz.len() + model_gz.len()) as u64;
        assert_eq!(rev.download_bytes(), total);
        // One archive is on disk at a time, beside everything unpacked.
        let peak = rev.unpacked_bytes() + tables_gz.len().max(model_gz.len()) as u64;
        assert_eq!(required_disk_bytes(&rev.source), peak + peak / 20);

        let mut progress = Vec::new();
        let installed = pull_pack(
            &store,
            &def,
            &rev,
            InstalledVia::Rolling,
            false,
            &mut |ev| {
                if let DownloadEvent::PackProgress {
                    downloaded_bytes,
                    total_bytes,
                    ..
                } = ev
                {
                    progress.push((downloaded_bytes, total_bytes));
                }
            },
        )
        .unwrap();
        store.full_verify(&installed).unwrap();
        assert_eq!(installed.installed_bytes, 13);
        assert_eq!(
            std::fs::read(installed.data_dir().join("model/a.dat")).unwrap(),
            b"model-a"
        );
        // Progress counts both archives as one download, and never goes back.
        assert!(progress.is_sorted(), "{progress:?}");
        assert_eq!(progress.last(), Some(&(total, total)));

        let (def, rev) = two(vec![first.clone(), first], tables);
        let other = AssetStore::at(tmp.path().join("other"));
        let refused = pull_pack(
            &other,
            &def,
            &rev,
            InstalledVia::Rolling,
            false,
            &mut |_| {},
        );
        assert!(
            matches!(&refused, Err(Error::LocalAssetExtract { detail, .. })
                if detail.contains("two archives hold the file 'tables/words.dat'")),
            "{refused:?}"
        );
    }

    #[cfg(feature = "http-fetch")]
    #[test]
    fn pull_files_pack_downloads_multiple_files_and_skips_when_already_installed() {
        let model_bytes = b"onnx-weights-payload";
        let vocab_bytes = b"token-vocab-payload";
        let server = LocalHttpServer::start(vec![
            ("/model.onnx", model_bytes.to_vec()),
            ("/vocab.txt", vocab_bytes.to_vec()),
        ]);

        let rev = PackRevision {
            rev: "2026-01".to_string(),
            released_at: "2026-01-15".to_string(),
            source: PackSource::Files(vec![
                PackFileSpec {
                    rel_path: "model.onnx".to_string(),
                    url: server.url("/model.onnx"),
                    sha256: content_hash(model_bytes),
                    download_bytes: model_bytes.len() as u64,
                },
                PackFileSpec {
                    rel_path: "sub/vocab.txt".to_string(),
                    url: server.url("/vocab.txt"),
                    sha256: content_hash(vocab_bytes),
                    download_bytes: vocab_bytes.len() as u64,
                },
            ]),
            pack_sha256: compute_pack_sha256(&[
                ("model.onnx".to_string(), content_hash(model_bytes)),
                ("sub/vocab.txt".to_string(), content_hash(vocab_bytes)),
            ]),
            licence: "Apache-2.0".to_string(),
            attribution_url: "https://example.invalid/files-pack".to_string(),
        };
        let def = PackDef {
            id: "clip-vit-b32".to_string(),
            name: "CLIP".to_string(),
            description: "Embeddings".to_string(),
            operators: vec!["model.text.embed".to_string()],
            connections: Vec::new(),
            policy: PackPolicy::Pinned,
            revisions: vec![rev.clone()],
        };

        let tmp = tempfile::tempdir().unwrap();
        let store = AssetStore::at(tmp.path().join("assets"));

        let first =
            pull_pack(&store, &def, &rev, InstalledVia::Pinned, false, &mut |_| {}).unwrap();
        assert_eq!(server.request_count(), 2);
        store.full_verify(&first).unwrap();

        // Second pull without force skips network completely.
        let second =
            pull_pack(&store, &def, &rev, InstalledVia::Pinned, false, &mut |_| {}).unwrap();
        assert_eq!(
            server.request_count(),
            2,
            "must not re-download when already valid"
        );
        assert_eq!(first.pack_sha256, second.pack_sha256);

        // Pull with force re-downloads and atomically replaces.
        let forced =
            pull_pack(&store, &def, &rev, InstalledVia::Pinned, true, &mut |_| {}).unwrap();
        assert_eq!(server.request_count(), 4, "--force must re-download");
        store.full_verify(&forced).unwrap();
    }

    #[cfg(feature = "http-fetch")]
    #[test]
    fn pull_rejects_archive_sha256_mismatch_leaving_packs_untouched() {
        let good_members: &[(&str, &[u8])] = &[("data.bin", b"expected-bytes")];
        let good_archive = build_tar_gz(good_members);
        let mut tampered_archive = good_archive.clone();
        // Flip a byte while preserving exact length so the SHA-256 check (not the size cap) triggers.
        let mid = tampered_archive.len() / 2;
        tampered_archive[mid] ^= 0xff;

        let server = LocalHttpServer::start(vec![("/pack.tar.gz", tampered_archive)]);
        let (def, rev) = make_archive_pack(
            "corrupt-test",
            "2026-12",
            PackPolicy::Rolling,
            ArchiveFormat::TarGz,
            server.url("/pack.tar.gz"),
            &good_archive,
            good_members,
        );

        let tmp = tempfile::tempdir().unwrap();
        let store = AssetStore::at(tmp.path().join("assets"));
        let mut events = Vec::new();
        let err = pull_pack(
            &store,
            &def,
            &rev,
            InstalledVia::Rolling,
            false,
            &mut |ev| events.push(ev),
        )
        .unwrap_err();

        assert!(
            matches!(err, Error::LocalAssetDigestMismatch { .. }),
            "expected digest mismatch error, got: {err:?}"
        );
        assert!(
            !store.root().join("packs").exists(),
            "packs/ must remain untouched on SHA-256 mismatch"
        );
        assert!(
            store.load_index().unwrap().packs.is_empty(),
            "index.json must not record a failed download"
        );
        assert!(
            matches!(
                events.last(),
                Some(DownloadEvent::PackError { code, .. }) if code == "sha256_mismatch"
            ),
            "must emit PackError with sha256_mismatch: {events:?}"
        );
        // Staging directory cleaned up on error.
        let staging_entries: Vec<_> = std::fs::read_dir(store.staging_root())
            .unwrap()
            .flatten()
            .collect();
        assert!(
            staging_entries.is_empty(),
            "staging must be cleaned on failure"
        );
    }

    #[test]
    fn extract_refuses_path_traversal_absolute_path_and_symlink_escape() {
        let tmp = tempfile::tempdir().unwrap();
        let staging = tmp.path().join("staging");
        let data_dir = staging.join("data");
        std::fs::create_dir_all(&data_dir).unwrap();
        let outside_marker = tmp.path().join("outside.txt");

        // 1. tar.gz with `../outside.txt`
        let tar_traversal = tmp.path().join("traversal.tar.gz");
        std::fs::write(
            &tar_traversal,
            build_hostile_tar_gz("../outside.txt", tar::EntryType::Regular, None, b"pwned"),
        )
        .unwrap();
        let err = extract_tar_gz(&tar_traversal, &data_dir, "evil").unwrap_err();
        assert!(matches!(err, Error::LocalAssetExtract { .. }), "{err:?}");
        assert!(!outside_marker.exists(), "must not write outside staging");
        assert!(!staging.join("outside.txt").exists());

        // 2. tar.gz with absolute path `/tmp/abs.txt`
        let abs_victim = tmp.path().join("abs_victim.txt");
        let tar_abs = tmp.path().join("abs.tar.gz");
        std::fs::write(
            &tar_abs,
            build_hostile_tar_gz(
                abs_victim.to_str().unwrap(),
                tar::EntryType::Regular,
                None,
                b"pwned",
            ),
        )
        .unwrap();
        let err = extract_tar_gz(&tar_abs, &data_dir, "evil").unwrap_err();
        assert!(matches!(err, Error::LocalAssetExtract { .. }), "{err:?}");
        assert!(!abs_victim.exists(), "must not write to absolute path");

        // 3. tar.gz with symlink pointing outside staging
        let tar_symlink = tmp.path().join("symlink.tar.gz");
        std::fs::write(
            &tar_symlink,
            build_hostile_tar_gz(
                "escape_link",
                tar::EntryType::Symlink,
                Some("/etc/passwd"),
                b"",
            ),
        )
        .unwrap();
        let err = extract_tar_gz(&tar_symlink, &data_dir, "evil").unwrap_err();
        assert!(matches!(err, Error::LocalAssetExtract { .. }), "{err:?}");
        assert!(!data_dir.join("escape_link").exists());

        // 4. zip with `../outside.txt`
        let zip_traversal = tmp.path().join("traversal.zip");
        std::fs::write(&zip_traversal, build_zip(&[("../outside.txt", b"pwned")])).unwrap();
        let err = extract_zip(&zip_traversal, &data_dir, "evil").unwrap_err();
        assert!(matches!(err, Error::LocalAssetExtract { .. }), "{err:?}");
        assert!(!outside_marker.exists());
        assert!(!staging.join("outside.txt").exists());

        // 5. zip with absolute path `/tmp/abs.txt`
        let zip_abs = tmp.path().join("abs.zip");
        std::fs::write(
            &zip_abs,
            build_zip(&[(abs_victim.to_str().unwrap(), b"pwned")]),
        )
        .unwrap();
        let err = extract_zip(&zip_abs, &data_dir, "evil").unwrap_err();
        assert!(matches!(err, Error::LocalAssetExtract { .. }), "{err:?}");
        assert!(!abs_victim.exists());

        // 6. zip with symlink pointing outside staging
        let zip_symlink = tmp.path().join("symlink.zip");
        std::fs::write(
            &zip_symlink,
            build_symlink_zip("escape_link", "/etc/passwd"),
        )
        .unwrap();
        let err = extract_zip(&zip_symlink, &data_dir, "evil").unwrap_err();
        assert!(matches!(err, Error::LocalAssetExtract { .. }), "{err:?}");
        assert!(!data_dir.join("escape_link").exists());
    }

    #[cfg(feature = "http-fetch")]
    #[test]
    fn stale_staging_from_dead_pid_is_cleaned_and_retry_succeeds() {
        let members: &[(&str, &[u8])] = &[("addresses.dat", b"libpostal-fixture-data")];
        let archive = build_tar_gz(members);
        let server = LocalHttpServer::start(vec![("/libpostal.tar.gz", archive.clone())]);
        let (def, rev) = make_archive_pack(
            "libpostal",
            "2026-12",
            PackPolicy::Rolling,
            ArchiveFormat::TarGz,
            server.url("/libpostal.tar.gz"),
            &archive,
            members,
        );

        let tmp = tempfile::tempdir().unwrap();
        let store = AssetStore::at(tmp.path().join("assets"));
        let dead_staging = store.staging_root().join("libpostal-999999-1");
        std::fs::create_dir_all(&dead_staging).unwrap();
        std::fs::write(dead_staging.join("partial.bin"), b"abandoned").unwrap();

        let installed = pull_pack(
            &store,
            &def,
            &rev,
            InstalledVia::Rolling,
            false,
            &mut |_| {},
        )
        .unwrap();
        assert!(
            !dead_staging.exists(),
            "dead-PID staging dir must be cleaned automatically on pull_pack"
        );
        store.full_verify(&installed).unwrap();
    }

    #[cfg(feature = "http-fetch")]
    #[test]
    fn fast_check_catches_missing_or_truncated_file_and_full_verify_catches_same_length_byte_flip()
    {
        let payload = b"0123456789abcdef";
        let members: &[(&str, &[u8])] = &[("model.bin", payload)];
        let archive = build_tar_gz(members);
        let server = LocalHttpServer::start(vec![("/pack.tar.gz", archive.clone())]);
        let (def, rev) = make_archive_pack(
            "verify-pack",
            "2026-12",
            PackPolicy::Pinned,
            ArchiveFormat::TarGz,
            server.url("/pack.tar.gz"),
            &archive,
            members,
        );

        let tmp = tempfile::tempdir().unwrap();
        let store = AssetStore::at(tmp.path().join("assets"));
        let installed =
            pull_pack(&store, &def, &rev, InstalledVia::Pinned, false, &mut |_| {}).unwrap();

        store.fast_check(&installed).unwrap();
        store.full_verify(&installed).unwrap();

        let model_path = installed.data_dir().join("model.bin");

        // 1. Same-length byte flip: fast_check passes, full_verify catches it naming the pack
        //    and `arc assets pull --force`.
        let mut flipped = payload.to_vec();
        flipped[0] ^= 0xff;
        std::fs::write(&model_path, &flipped).unwrap();

        store
            .fast_check(&installed)
            .expect("fast_check only checks manifest + byte lengths");
        let err = store.full_verify(&installed).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("verify-pack"), "error must name pack: {msg}");
        assert!(
            msg.contains("arc assets pull --force verify-pack"),
            "error must instruct force re-download: {msg}"
        );

        // 2. Truncated file: fast_check catches it naming the pack and force re-download.
        std::fs::write(&model_path, b"short").unwrap();
        let trunc_err = store.fast_check(&installed).unwrap_err().to_string();
        assert!(trunc_err.contains("verify-pack"), "{trunc_err}");
        assert!(
            trunc_err.contains("arc assets pull --force verify-pack"),
            "{trunc_err}"
        );

        // 3. Missing file: fast_check catches it.
        std::fs::remove_file(&model_path).unwrap();
        let missing_err = store.fast_check(&installed).unwrap_err().to_string();
        assert!(missing_err.contains("verify-pack"), "{missing_err}");
        assert!(
            missing_err.contains("arc assets pull --force verify-pack"),
            "{missing_err}"
        );
    }

    #[cfg(feature = "http-fetch")]
    #[test]
    fn rolling_update_replaces_prior_rolling_revision_but_preserves_explicitly_pinned_revision() {
        let a_members: &[(&str, &[u8])] = &[("data.bin", b"revision-A-pinned")];
        let a2_members: &[(&str, &[u8])] = &[("data.bin", b"revision-A2-rolling")];
        let b_members: &[(&str, &[u8])] = &[("data.bin", b"revision-B-rolling")];
        let a_arc = build_tar_gz(a_members);
        let a2_arc = build_tar_gz(a2_members);
        let b_arc = build_tar_gz(b_members);

        let server = LocalHttpServer::start(vec![
            ("/a.tar.gz", a_arc.clone()),
            ("/a2.tar.gz", a2_arc.clone()),
            ("/b.tar.gz", b_arc.clone()),
        ]);

        let (def_a, rev_a) = make_archive_pack(
            "libpostal",
            "rev-A",
            PackPolicy::Rolling,
            ArchiveFormat::TarGz,
            server.url("/a.tar.gz"),
            &a_arc,
            a_members,
        );
        let (def_a2, rev_a2) = make_archive_pack(
            "libpostal",
            "rev-A2",
            PackPolicy::Rolling,
            ArchiveFormat::TarGz,
            server.url("/a2.tar.gz"),
            &a2_arc,
            a2_members,
        );
        let (def_b, rev_b) = make_archive_pack(
            "libpostal",
            "rev-B",
            PackPolicy::Rolling,
            ArchiveFormat::TarGz,
            server.url("/b.tar.gz"),
            &b_arc,
            b_members,
        );

        let tmp = tempfile::tempdir().unwrap();
        let store = AssetStore::at(tmp.path().join("assets"));

        let inst_a = pull_pack(
            &store,
            &def_a,
            &rev_a,
            InstalledVia::Pinned,
            false,
            &mut |_| {},
        )
        .unwrap();
        let inst_a2 = pull_pack(
            &store,
            &def_a2,
            &rev_a2,
            InstalledVia::Rolling,
            false,
            &mut |_| {},
        )
        .unwrap();
        let inst_b = pull_pack(
            &store,
            &def_b,
            &rev_b,
            InstalledVia::Rolling,
            false,
            &mut |_| {},
        )
        .unwrap();

        // rev A2 (prior rolling) must be removed from disk and index.json.
        assert!(
            !inst_a2.path.exists(),
            "superseded rolling rev A2 must be deleted"
        );
        // rev A (explicitly pinned) must remain on disk and in index.json.
        assert!(
            inst_a.path.exists(),
            "explicitly pinned rev A must be preserved"
        );
        // rev B (new rolling) must be active on disk and in index.json.
        assert!(inst_b.path.exists(), "new rolling rev B must exist");

        let index = store.load_index().unwrap();
        let entry = index.packs.get("libpostal").unwrap();
        assert_eq!(
            entry.active_rolling.as_deref(),
            Some(rev_b.pack_sha256.as_str())
        );
        let revs: Vec<&str> = entry.revisions.iter().map(|r| r.rev.as_str()).collect();
        assert!(
            revs.contains(&"rev-A"),
            "pinned rev-A must stay in index: {revs:?}"
        );
        assert!(
            revs.contains(&"rev-B"),
            "new rolling rev-B must be in index: {revs:?}"
        );
        assert!(
            !revs.contains(&"rev-A2"),
            "superseded rolling rev-A2 must be gone: {revs:?}"
        );

        // Resolve via rolling -> rev-B; resolve via explicit pin -> rev-A.
        let resolved_rolling = store
            .resolve_installed("libpostal", None, PackPolicy::Rolling)
            .unwrap()
            .unwrap();
        assert_eq!(resolved_rolling.rev, "rev-B");
        let pin_a = PackPin {
            rev: "rev-A".to_string(),
            sha256: rev_a.pack_sha256.clone(),
        };
        let resolved_pinned = store
            .resolve_installed("libpostal", Some(&pin_a), PackPolicy::Rolling)
            .unwrap()
            .unwrap();
        assert_eq!(resolved_pinned.rev, "rev-A");

        // Remove single revision `rev-A` leaves `rev-B` intact and returns reclaimed bytes > 0.
        let reclaimed_a = store.remove("libpostal", Some("rev-A")).unwrap();
        assert!(reclaimed_a > 0);
        assert!(!inst_a.path.exists());
        assert!(inst_b.path.exists());

        // Remove all revisions clears pack cleanly.
        let reclaimed_b = store.remove("libpostal", None).unwrap();
        assert!(reclaimed_b > 0);
        assert!(!inst_b.path.exists());
        assert!(store.load_index().unwrap().packs.is_empty());
    }

    #[cfg(feature = "http-fetch")]
    #[test]
    fn disk_space_precheck_fails_before_transfer_when_insufficient() {
        let members: &[(&str, &[u8])] = &[("big.bin", &[42u8; 4096])];
        let archive = build_tar_gz(members);
        let server = LocalHttpServer::start(vec![("/big.tar.gz", archive.clone())]);
        let (def, rev) = make_archive_pack(
            "big-pack",
            "2026-12",
            PackPolicy::Rolling,
            ArchiveFormat::TarGz,
            server.url("/big.tar.gz"),
            &archive,
            members,
        );

        let tmp = tempfile::tempdir().unwrap();
        // Provide fewer bytes than download_bytes + unpacked_bytes.
        let tight_bytes = rev.download_bytes() + rev.unpacked_bytes() - 1;
        let store = AssetStore::at(tmp.path().join("assets")).with_free_bytes_override(tight_bytes);

        let mut events = Vec::new();
        let err = pull_pack(
            &store,
            &def,
            &rev,
            InstalledVia::Rolling,
            false,
            &mut |ev| events.push(ev),
        )
        .unwrap_err();

        assert!(
            matches!(err, Error::LocalAssetInsufficientSpace { .. }),
            "expected insufficient disk space error, got: {err:?}"
        );
        assert_eq!(
            server.request_count(),
            0,
            "must fail before making any HTTP request"
        );
        assert!(
            matches!(
                events.last(),
                Some(DownloadEvent::PackError { code, .. }) if code == "insufficient_disk_space"
            ),
            "must emit PackError(insufficient_disk_space): {events:?}"
        );
    }

    #[cfg(feature = "http-fetch")]
    #[test]
    fn force_pull_repairs_same_length_byte_flip_and_files_pack_rejects_bad_digest() {
        let payload = b"clean-model-bytes-1234";
        let server = LocalHttpServer::start(vec![
            ("/model.bin", payload.to_vec()),
            ("/bad.bin", b"wrong-model-bytes-1234".to_vec()),
        ]);

        let good_rev = PackRevision {
            rev: "2026-12".to_string(),
            released_at: "2026-12-01".to_string(),
            source: PackSource::Files(vec![PackFileSpec {
                rel_path: "model.bin".to_string(),
                url: server.url("/model.bin"),
                sha256: content_hash(payload),
                download_bytes: payload.len() as u64,
            }]),
            pack_sha256: compute_pack_sha256(&[("model.bin".to_string(), content_hash(payload))]),
            licence: "MIT".to_string(),
            attribution_url: "https://example.invalid/repair".to_string(),
        };
        let def = PackDef {
            id: "repair-pack".to_string(),
            name: "Repair pack".to_string(),
            description: "Fixture".to_string(),
            operators: vec!["test.op".to_string()],
            connections: Vec::new(),
            policy: PackPolicy::Pinned,
            revisions: vec![good_rev.clone()],
        };

        let tmp = tempfile::tempdir().unwrap();
        let store = AssetStore::at(tmp.path().join("assets"));
        let installed = pull_pack(
            &store,
            &def,
            &good_rev,
            InstalledVia::Pinned,
            false,
            &mut |_| {},
        )
        .unwrap();

        // Corrupt with a same-length byte flip.
        let mut flipped = payload.to_vec();
        flipped[0] ^= 0x55;
        std::fs::write(installed.data_dir().join("model.bin"), &flipped).unwrap();
        assert!(store.full_verify(&installed).is_err());

        // `--force` re-downloads and atomically repairs the pack.
        let repaired = pull_pack(
            &store,
            &def,
            &good_rev,
            InstalledVia::Pinned,
            true,
            &mut |_| {},
        )
        .unwrap();
        store.full_verify(&repaired).unwrap();
        assert_eq!(
            std::fs::read(repaired.data_dir().join("model.bin")).unwrap(),
            payload
        );

        // Files pack with mismatched SHA-256 is rejected and leaves a new pack uncreated.
        let mut bad_rev = good_rev.clone();
        bad_rev.source = PackSource::Files(vec![PackFileSpec {
            rel_path: "model.bin".to_string(),
            url: server.url("/bad.bin"),
            sha256: content_hash(payload),
            download_bytes: payload.len() as u64,
        }]);
        let mut bad_def = def.clone();
        bad_def.id = "bad-files-pack".to_string();
        let err = pull_pack(
            &store,
            &bad_def,
            &bad_rev,
            InstalledVia::Pinned,
            false,
            &mut |_| {},
        )
        .unwrap_err();
        assert!(
            matches!(err, Error::LocalAssetDigestMismatch { .. }),
            "{err:?}"
        );
        assert!(!store.root().join("packs").join("bad-files-pack").exists());

        // HTTP 404 fails cleanly with download_failed.
        let mut missing_rev = good_rev;
        missing_rev.source = PackSource::Files(vec![PackFileSpec {
            rel_path: "model.bin".to_string(),
            url: server.url("/does-not-exist"),
            sha256: content_hash(payload),
            download_bytes: payload.len() as u64,
        }]);
        let mut evs = Vec::new();
        let err = pull_pack(
            &store,
            &bad_def,
            &missing_rev,
            InstalledVia::Pinned,
            false,
            &mut |e| evs.push(e),
        )
        .unwrap_err();
        assert!(
            matches!(err, Error::LocalAssetDownload { ref pack_id, .. } if pack_id == "bad-files-pack"),
            "{err:?}"
        );
        assert!(matches!(
            evs.last(),
            Some(DownloadEvent::PackError { code, .. }) if code == "download_failed"
        ));
    }

    #[test]
    fn extract_refuses_hardlink_backslash_and_duplicate_entries_and_normalises_dot_prefix() {
        let tmp = tempfile::tempdir().unwrap();
        let data_dir = tmp.path().join("data");
        std::fs::create_dir_all(&data_dir).unwrap();

        // 1. tar.gz hardlink rejected
        let tar_hardlink = tmp.path().join("hardlink.tar.gz");
        std::fs::write(
            &tar_hardlink,
            build_hostile_tar_gz("hlink", tar::EntryType::Link, Some("/etc/hosts"), b""),
        )
        .unwrap();
        assert!(matches!(
            extract_tar_gz(&tar_hardlink, &data_dir, "evil"),
            Err(Error::LocalAssetExtract { .. })
        ));

        // 2. zip backslash traversal rejected
        let zip_bs = tmp.path().join("backslash.zip");
        std::fs::write(&zip_bs, build_zip(&[("..\\outside.txt", b"pwned")])).unwrap();
        assert!(matches!(
            extract_zip(&zip_bs, &data_dir, "evil"),
            Err(Error::LocalAssetExtract { .. })
        ));

        // 3. leading `./` in tar.gz normalises cleanly
        let tar_dot = tmp.path().join("dot.tar.gz");
        std::fs::write(
            &tar_dot,
            build_hostile_tar_gz("./nested/file.txt", tar::EntryType::Regular, None, b"ok"),
        )
        .unwrap();
        let files = extract_tar_gz(&tar_dot, &data_dir, "dot-pack").unwrap();
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].rel_path, "nested/file.txt");
        assert_eq!(
            std::fs::read(data_dir.join("nested/file.txt")).unwrap(),
            b"ok"
        );
    }

    #[test]
    fn download_event_serialises_expected_ndjson_tags_and_throttle_caps_frequency() {
        let ev = DownloadEvent::PackStart {
            pack_id: "libpostal".to_string(),
            rev: "2026-12".to_string(),
            download_bytes: 100,
            unpacked_bytes: 200,
        };
        let json: serde_json::Value = serde_json::to_value(&ev).unwrap();
        assert_eq!(json["event"], "pack_start");
        assert_eq!(json["pack_id"], "libpostal");
        assert_eq!(json["download_bytes"], 100);
        assert_eq!(json["unpacked_bytes"], 200);

        let mut throttle = ProgressThrottle::new("libpostal");
        let mut emitted = Vec::new();
        throttle.record(10, 100, &mut |e| emitted.push(e));
        // Immediate second chunk within 100 ms is throttled.
        throttle.record(50, 100, &mut |e| emitted.push(e));
        assert_eq!(
            emitted.len(),
            1,
            "rapid intermediate updates must be throttled"
        );
        // Finish flushes final byte count.
        throttle.finish(100, 100, &mut |e| emitted.push(e));
        assert_eq!(emitted.len(), 2);
        assert!(matches!(
            emitted.last(),
            Some(DownloadEvent::PackProgress {
                downloaded_bytes: 100,
                total_bytes: 100,
                ..
            })
        ));
    }

    #[cfg(feature = "http-fetch")]
    #[test]
    fn full_verify_catches_unexpected_extra_file_and_concurrent_pulls_stay_consistent() {
        let members: &[(&str, &[u8])] = &[("weights.bin", b"concurrent-safe-bytes")];
        let archive = build_tar_gz(members);
        let server = LocalHttpServer::start(vec![("/pack.tar.gz", archive.clone())]);
        let (def, rev) = make_archive_pack(
            "concurrent-pack",
            "2026-12",
            PackPolicy::Rolling,
            ArchiveFormat::TarGz,
            server.url("/pack.tar.gz"),
            &archive,
            members,
        );

        let tmp = tempfile::tempdir().unwrap();
        let store = AssetStore::at(tmp.path().join("assets"));

        let s1 = store.clone();
        let d1 = def.clone();
        let r1 = rev.clone();
        let t1 = thread::spawn(move || {
            pull_pack(&s1, &d1, &r1, InstalledVia::Rolling, false, &mut |_| {})
        });

        let s2 = store.clone();
        let d2 = def.clone();
        let r2 = rev.clone();
        let t2 = thread::spawn(move || {
            pull_pack(&s2, &d2, &r2, InstalledVia::Rolling, false, &mut |_| {})
        });

        let inst1 = t1.join().unwrap().unwrap();
        let inst2 = t2.join().unwrap().unwrap();
        assert_eq!(inst1.pack_sha256, inst2.pack_sha256);
        store.full_verify(&inst1).unwrap();

        // Planting an unexpected extra file inside `data/` must fail `full_verify`.
        let extra = inst1.data_dir().join("injected.bin");
        std::fs::write(&extra, b"unlisted").unwrap();
        let err = store.full_verify(&inst1).unwrap_err();
        assert!(
            err.to_string().contains("unexpected extra file"),
            "unexpected error: {err}"
        );
    }

    #[cfg(feature = "http-fetch")]
    #[test]
    fn shared_digest_across_revisions_keeps_fast_check_pins_and_refcounts_disk_dir() {
        let same_members: &[(&str, &[u8])] = &[("table.bin", b"unchanged-upstream-bytes")];
        let next_members: &[(&str, &[u8])] = &[("table.bin", b"newer-upstream-bytes")];
        let same_arc = build_tar_gz(same_members);
        let next_arc = build_tar_gz(next_members);

        let server = LocalHttpServer::start(vec![
            ("/same.tar.gz", same_arc.clone()),
            ("/next.tar.gz", next_arc.clone()),
        ]);

        let (def_a, rev_a) = make_archive_pack(
            "shared-pack",
            "2026-01",
            PackPolicy::Rolling,
            ArchiveFormat::TarGz,
            server.url("/same.tar.gz"),
            &same_arc,
            same_members,
        );
        let (def_b, rev_b) = make_archive_pack(
            "shared-pack",
            "2026-02",
            PackPolicy::Rolling,
            ArchiveFormat::TarGz,
            server.url("/same.tar.gz"),
            &same_arc,
            same_members,
        );
        let (def_c, rev_c) = make_archive_pack(
            "shared-pack",
            "2026-03",
            PackPolicy::Rolling,
            ArchiveFormat::TarGz,
            server.url("/next.tar.gz"),
            &next_arc,
            next_members,
        );
        assert_eq!(rev_a.pack_sha256, rev_b.pack_sha256);

        let tmp = tempfile::tempdir().unwrap();
        let store = AssetStore::at(tmp.path().join("assets"));

        // Pull rev A as Pinned, then pull rev B (same digest) as Rolling.
        let inst_a = pull_pack(
            &store,
            &def_a,
            &rev_a,
            InstalledVia::Pinned,
            false,
            &mut |_| {},
        )
        .unwrap();
        let inst_b = pull_pack(
            &store,
            &def_b,
            &rev_b,
            InstalledVia::Rolling,
            false,
            &mut |_| {},
        )
        .unwrap();
        assert_eq!(inst_a.path, inst_b.path);
        assert_eq!(
            server.request_count(),
            1,
            "second rev sharing digest must reuse verified payload without re-downloading"
        );

        // Both rev A and rev B pass fast_check and full_verify, and pin for rev A still resolves.
        store.fast_check(&inst_a).unwrap();
        store.fast_check(&inst_b).unwrap();
        store.full_verify(&inst_b).unwrap();

        let pin_a = PackPin {
            rev: "2026-01".to_string(),
            sha256: rev_a.pack_sha256.clone(),
        };
        let resolved_a = store
            .resolve_installed("shared-pack", Some(&pin_a), PackPolicy::Rolling)
            .unwrap()
            .expect("pin for 2026-01 must still resolve after 2026-02 shares its digest");
        assert_eq!(resolved_a.rev, "2026-01");
        let resolved_rolling = store
            .resolve_installed("shared-pack", None, PackPolicy::Rolling)
            .unwrap()
            .expect("rolling pointer must resolve to 2026-02");
        assert_eq!(resolved_rolling.rev, "2026-02");

        // Updating rolling to rev C supersedes rev B in index.json but must NOT delete the
        // shared content-addressed directory still referenced by pinned rev A.
        let inst_c = pull_pack(
            &store,
            &def_c,
            &rev_c,
            InstalledVia::Rolling,
            false,
            &mut |_| {},
        )
        .unwrap();
        assert!(
            inst_a.path.exists(),
            "shared directory must stay on disk while pinned rev A still references it"
        );
        store.full_verify(&inst_a).unwrap();
        store.full_verify(&inst_c).unwrap();

        // Removing pinned rev A drops the final reference to the shared digest and deletes it.
        let reclaimed = store.remove("shared-pack", Some("2026-01")).unwrap();
        assert!(reclaimed > 0);
        assert!(!inst_a.path.exists());
        assert!(inst_c.path.exists());
    }

    #[cfg(feature = "http-fetch")]
    #[test]
    fn pull_aborts_immediately_when_response_exceeds_expected_download_bytes() {
        let members: &[(&str, &[u8])] = &[("tiny.bin", b"small")];
        let small_archive = build_tar_gz(members);
        let oversized_body = vec![b'X'; small_archive.len() + 8192];

        let server = LocalHttpServer::start(vec![("/oversized.tar.gz", oversized_body)]);
        let (def, rev) = make_archive_pack(
            "capped-pack",
            "2026-12",
            PackPolicy::Rolling,
            ArchiveFormat::TarGz,
            server.url("/oversized.tar.gz"),
            &small_archive,
            members,
        );

        let tmp = tempfile::tempdir().unwrap();
        let store = AssetStore::at(tmp.path().join("assets"));
        let mut events = Vec::new();
        let err = pull_pack(&store, &def, &rev, InstalledVia::Rolling, false, &mut |e| {
            events.push(e)
        })
        .unwrap_err();

        assert!(
            matches!(err, Error::LocalAssetDownload { ref pack_id, ref detail } if pack_id == "capped-pack" && detail.contains("exceeded expected size")),
            "expected oversized download error, got: {err:?}"
        );
        assert_eq!(
            server.request_count(),
            1,
            "oversized response must abort without retrying"
        );
        assert!(!store.root().join("packs").exists());
        assert!(matches!(
            events.last(),
            Some(DownloadEvent::PackError { code, .. }) if code == "download_failed"
        ));
    }

    #[test]
    fn staging_guard_deletes_dir_on_drop_unless_disarmed() {
        let tmp = tempfile::tempdir().unwrap();

        let armed_dir = tmp.path().join("armed");
        std::fs::create_dir_all(&armed_dir).unwrap();
        std::fs::write(armed_dir.join("part.bin"), b"partial").unwrap();
        {
            let guard = StagingGuard::new(armed_dir.clone());
            assert_eq!(guard.path(), armed_dir.as_path());
        }
        assert!(
            !armed_dir.exists(),
            "armed guard must remove staging dir on drop"
        );

        let disarmed_dir = tmp.path().join("disarmed");
        std::fs::create_dir_all(&disarmed_dir).unwrap();
        std::fs::write(disarmed_dir.join("kept.bin"), b"kept").unwrap();
        {
            let mut guard = StagingGuard::new(disarmed_dir.clone());
            guard.disarm();
        }
        assert!(
            disarmed_dir.join("kept.bin").exists(),
            "disarmed guard must leave its directory intact on drop"
        );
    }

    #[test]
    fn verify_archive_contents_and_pack_digest_reject_mismatched_unpacked_payload() {
        let actual_file = PackManifestFile {
            rel_path: "model.bin".to_string(),
            sha256: content_hash(b"actual-bytes"),
            bytes: 12,
        };
        let rev = PackRevision {
            rev: "2026-12".to_string(),
            released_at: "2026-12-01".to_string(),
            source: PackSource::Files(Vec::new()),
            pack_sha256: compute_pack_sha256(&[(
                "model.bin".to_string(),
                content_hash(b"expected-bytes"),
            )]),
            licence: "MIT".to_string(),
            attribution_url: "https://example.invalid/test".to_string(),
        };

        // Direct pack_sha256 mismatch is rejected.
        assert!(matches!(
            verify_pack_digest("test-pack", &rev, std::slice::from_ref(&actual_file)),
            Err(Error::LocalAssetDigestMismatch { .. })
        ));

        // ExpectedFile mismatch inside archive manifest is rejected.
        let expected = vec![ExpectedFile {
            rel_path: "model.bin".to_string(),
            sha256: content_hash(b"expected-bytes"),
            bytes: 14,
        }];
        assert!(matches!(
            verify_archive_contents("test-pack", &expected, &[actual_file]),
            Err(Error::LocalAssetDigestMismatch { .. })
        ));

        // Empty archive is rejected.
        assert!(matches!(
            verify_archive_contents("test-pack", &expected, &[]),
            Err(Error::LocalAssetExtract { .. })
        ));
    }
}
