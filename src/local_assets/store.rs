//! Atomic machine-level local asset store (`~/.arcform/assets` or `$ARCFORM_ASSETS_DIR`).
//!
//! Layout under `<root>`:
//! ```text
//! <root>/
//!   index.json                      # installed packs, active rolling pointers, installed_via
//!   locks/<pack-id>.lock            # advisory lock preventing concurrent downloads of one pack
//!   locks/.index.lock               # brief advisory lock around index.json read-modify-write
//!   staging/<pack-id>-<pid>-<n>/    # temp download + extraction workspace; dead PIDs cleaned up
//!   packs/<pack-id>/<pack_sha256>/
//!     pack.json                     # verified manifest
//!     data/...                      # unpacked payload
//! ```
//!
//! Lock ordering invariant: whenever both locks are held, the per-pack lock
//! (`locks/<pack-id>.lock`) is ALWAYS acquired before the index lock (`locks/.index.lock`),
//! and the index lock is released immediately after `index.json` is atomically renamed.

// Consumed across the downloader, CLI, and runner; allowed while Task 3/4 callers are not yet wired.
#![allow(dead_code)]

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};
use crate::local_assets::catalogue::{PackPolicy, is_valid_sha256_hex};
use crate::local_assets::verify::{
    PACK_DATA_DIR, PACK_MANIFEST_FILENAME, fast_check_pack, full_verify_pack,
};
use crate::manifest::PackPin;

/// Environment variable overriding the machine-level asset store root.
pub(crate) const ASSETS_DIR_ENV: &str = "ARCFORM_ASSETS_DIR";

/// Default subdirectory under `~/.arcform/` when [`ASSETS_DIR_ENV`] is unset or empty.
const DEFAULT_ASSETS_SUBDIR: &str = "assets";

const INDEX_FILENAME: &str = "index.json";
const LOCKS_DIR: &str = "locks";
const INDEX_LOCK_NAME: &str = ".index.lock";
const STAGING_DIR: &str = "staging";
const PACKS_DIR: &str = "packs";
const INDEX_SCHEMA_VERSION: u32 = 1;

/// Monotonic counter so sibling temp files and staging directories within one process
/// never collide across threads.
static TEMP_SEQ: AtomicUsize = AtomicUsize::new(0);

/// How an installed revision entered the local store.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum InstalledVia {
    Rolling,
    Pinned,
}

/// On-disk record for one installed revision inside `index.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct IndexedRevision {
    pub rev: String,
    pub pack_sha256: String,
    pub installed_bytes: u64,
    pub installed_at: String,
    pub installed_via: InstalledVia,
}

/// Per-pack entry inside `index.json`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct PackIndexEntry {
    /// `pack_sha256` of the active rolling revision, if a rolling install is active.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_rolling: Option<String>,
    /// Installed revisions for this pack, newest installed first.
    #[serde(default)]
    pub revisions: Vec<IndexedRevision>,
}

/// Root store index serialised at `<root>/index.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct AssetIndex {
    #[serde(default = "default_index_version")]
    pub version: u32,
    #[serde(default)]
    pub packs: BTreeMap<String, PackIndexEntry>,
}

fn default_index_version() -> u32 {
    INDEX_SCHEMA_VERSION
}

impl Default for AssetIndex {
    fn default() -> Self {
        Self {
            version: INDEX_SCHEMA_VERSION,
            packs: BTreeMap::new(),
        }
    }
}

/// One installed pack revision resolved to its local directory on disk.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct InstalledRevision {
    pub rev: String,
    pub pack_sha256: String,
    pub installed_bytes: u64,
    pub installed_at: String,
    pub installed_via: InstalledVia,
    pub path: PathBuf,
}

impl InstalledRevision {
    /// Directory holding the unpacked payload files (`<path>/data`).
    pub(crate) fn data_dir(&self) -> PathBuf {
        self.path.join(PACK_DATA_DIR)
    }

    /// Path to the verified `pack.json` manifest (`<path>/pack.json`).
    pub(crate) fn manifest_path(&self) -> PathBuf {
        self.path.join(PACK_MANIFEST_FILENAME)
    }
}

/// RAII advisory file lock guard for a pack or the store index.
pub(crate) struct FileLockGuard {
    file: File,
}

impl Drop for FileLockGuard {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

/// Machine-level local asset store handle.
#[derive(Debug, Clone)]
pub(crate) struct AssetStore {
    root: PathBuf,
    #[cfg(test)]
    free_bytes_override: Option<u64>,
}

impl AssetStore {
    /// Resolve the asset store root from `$ARCFORM_ASSETS_DIR`, falling back to
    /// `~/.arcform/assets`.
    pub(crate) fn from_env() -> Result<Self> {
        let root = Self::resolve_root(std::env::var_os(ASSETS_DIR_ENV), dirs::home_dir())
            .ok_or(Error::LocalAssetRootMissing)?;
        Ok(Self::at(root))
    }

    /// Construct a store handle rooted at `root`. The directory is created lazily when
    /// writes occur (or explicitly via [`Self::ensure_root`]).
    pub(crate) fn at(root: PathBuf) -> Self {
        Self {
            root,
            #[cfg(test)]
            free_bytes_override: None,
        }
    }

    /// Override [`Self::free_bytes`] in unit tests to simulate low-disk conditions
    /// without filling a real volume.
    #[cfg(test)]
    pub(crate) fn with_free_bytes_override(mut self, bytes: u64) -> Self {
        self.free_bytes_override = Some(bytes);
        self
    }

    /// `$ARCFORM_ASSETS_DIR` if set and non-empty, else `<home>/.arcform/assets`.
    pub(crate) fn resolve_root(env: Option<OsString>, home: Option<PathBuf>) -> Option<PathBuf> {
        if let Some(dir) = env
            && !dir.is_empty()
        {
            return Some(PathBuf::from(dir));
        }
        home.map(|h| h.join(".arcform").join(DEFAULT_ASSETS_SUBDIR))
    }

    /// Root directory of the store.
    pub(crate) fn root(&self) -> &Path {
        &self.root
    }

    /// Ensure the store root directory exists and, on macOS, carries the Time Machine
    /// backup exclusion extended attribute.
    pub(crate) fn ensure_root(&self) -> Result<()> {
        std::fs::create_dir_all(&self.root).map_err(|source| Error::LocalAssetStoreIo {
            path: self.root.clone(),
            source,
        })?;
        apply_backup_exclusion(&self.root)?;
        Ok(())
    }

    /// Available free bytes for unprivileged writes on the filesystem containing the
    /// store root (or its nearest existing ancestor if the root has not been created yet).
    pub(crate) fn free_bytes(&self) -> Result<u64> {
        #[cfg(test)]
        if let Some(bytes) = self.free_bytes_override {
            return Ok(bytes);
        }
        let target = nearest_existing_ancestor(&self.root)?;
        available_bytes_on_fs(&target)
    }

    /// Directory path for a specific installed pack revision:
    /// `<root>/packs/<pack-id>/<pack_sha256>`.
    pub(crate) fn pack_dir(&self, pack_id: &str, pack_sha256: &str) -> PathBuf {
        self.root.join(PACKS_DIR).join(pack_id).join(pack_sha256)
    }

    /// Path to `<root>/index.json`.
    pub(crate) fn index_path(&self) -> PathBuf {
        self.root.join(INDEX_FILENAME)
    }

    /// Path to `<root>/staging`.
    pub(crate) fn staging_root(&self) -> PathBuf {
        self.root.join(STAGING_DIR)
    }

    /// Acquire the per-pack advisory lock at `<root>/locks/<pack-id>.lock`.
    pub(crate) fn lock_pack(&self, pack_id: &str) -> Result<FileLockGuard> {
        validate_pack_id(pack_id)?;
        self.ensure_root()?;
        let locks_dir = self.root.join(LOCKS_DIR);
        std::fs::create_dir_all(&locks_dir).map_err(|source| Error::LocalAssetStoreIo {
            path: locks_dir.clone(),
            source,
        })?;
        acquire_lock(&locks_dir.join(format!("{pack_id}.lock")))
    }

    /// Acquire the brief advisory lock guarding `index.json` read-modify-write.
    fn lock_index(&self) -> Result<FileLockGuard> {
        let locks_dir = self.root.join(LOCKS_DIR);
        std::fs::create_dir_all(&locks_dir).map_err(|source| Error::LocalAssetStoreIo {
            path: locks_dir.clone(),
            source,
        })?;
        acquire_lock(&locks_dir.join(INDEX_LOCK_NAME))
    }

    /// Allocate a fresh staging workspace `<root>/staging/<pack-id>-<pid>-<n>/`.
    pub(crate) fn allocate_staging_dir(&self, pack_id: &str) -> Result<PathBuf> {
        validate_pack_id(pack_id)?;
        let staging_root = self.staging_root();
        std::fs::create_dir_all(&staging_root).map_err(|source| Error::LocalAssetStoreIo {
            path: staging_root.clone(),
            source,
        })?;
        let pid = std::process::id();
        let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = staging_root.join(format!("{pack_id}-{pid}-{seq}"));
        std::fs::create_dir_all(&dir).map_err(|source| Error::LocalAssetStoreIo {
            path: dir.clone(),
            source,
        })?;
        Ok(dir)
    }

    /// Allocate a sibling staging path for rotating an existing pack directory out of
    /// the way during an atomic `--force` replacement.
    pub(crate) fn allocate_swap_dir(&self, pack_id: &str) -> Result<PathBuf> {
        validate_pack_id(pack_id)?;
        let staging_root = self.staging_root();
        std::fs::create_dir_all(&staging_root).map_err(|source| Error::LocalAssetStoreIo {
            path: staging_root.clone(),
            source,
        })?;
        let pid = std::process::id();
        let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        Ok(staging_root.join(format!("{pack_id}-{pid}-{seq}-old")))
    }

    /// Remove abandoned `staging/<pack-id>-<pid>-<n>` (and `-old`) entries whose owning
    /// process is no longer alive. Returns the number of staging entries removed.
    pub(crate) fn cleanup_stale_staging(&self) -> Result<usize> {
        let staging_root = self.staging_root();
        if !staging_root.exists() {
            return Ok(0);
        }
        let entries =
            std::fs::read_dir(&staging_root).map_err(|source| Error::LocalAssetStoreIo {
                path: staging_root.clone(),
                source,
            })?;
        let mut cleaned = 0usize;
        for entry in entries {
            let entry = entry.map_err(|source| Error::LocalAssetStoreIo {
                path: staging_root.clone(),
                source,
            })?;
            let name = entry.file_name();
            let Some(name_str) = name.to_str() else {
                continue;
            };
            let Some(pid) = parse_staging_pid(name_str) else {
                continue;
            };
            if is_pid_alive(pid) {
                continue;
            }
            let path = entry.path();
            let remove_res = if path.is_dir() {
                std::fs::remove_dir_all(&path)
            } else {
                std::fs::remove_file(&path)
            };
            match remove_res {
                Ok(()) => cleaned += 1,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(source) => return Err(Error::LocalAssetStoreIo { path, source }),
            }
        }
        Ok(cleaned)
    }

    /// Load `index.json`, returning an empty [`AssetIndex`] if the store has not been
    /// initialised yet.
    pub(crate) fn load_index(&self) -> Result<AssetIndex> {
        let path = self.index_path();
        match std::fs::read_to_string(&path) {
            Ok(raw) => serde_json::from_str(&raw).map_err(|e| Error::LocalAssetStoreIo {
                path,
                source: std::io::Error::new(std::io::ErrorKind::InvalidData, e),
            }),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(AssetIndex::default()),
            Err(source) => Err(Error::LocalAssetStoreIo { path, source }),
        }
    }

    /// Atomically write `index.json` via a sibling `.part-<pid>-<n>` temp file and rename.
    fn write_index_atomic(&self, index: &AssetIndex) -> Result<()> {
        self.ensure_root()?;
        let index_path = self.index_path();
        let pid = std::process::id();
        let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp_path = self.root.join(format!("{INDEX_FILENAME}.part-{pid}-{seq}"));

        let bytes = serde_json::to_vec_pretty(index).map_err(|e| Error::LocalAssetStoreIo {
            path: index_path.clone(),
            source: std::io::Error::other(e),
        })?;

        let write_result = (|| -> std::io::Result<()> {
            let mut f = File::create(&tmp_path)?;
            f.write_all(&bytes)?;
            f.write_all(b"\n")?;
            f.sync_all()?;
            Ok(())
        })();
        if let Err(source) = write_result {
            let _ = std::fs::remove_file(&tmp_path);
            return Err(Error::LocalAssetStoreIo {
                path: tmp_path,
                source,
            });
        }

        std::fs::rename(&tmp_path, &index_path).map_err(|source| {
            let _ = std::fs::remove_file(&tmp_path);
            Error::LocalAssetStoreIo {
                path: index_path,
                source,
            }
        })
    }

    /// Record a newly installed revision in `index.json`.
    ///
    /// Caller MUST hold `lock_pack(pack_id)`. When `record.installed_via` is
    /// [`InstalledVia::Rolling`], updates `active_rolling` and removes superseded
    /// `Rolling` revisions from the index while leaving explicitly `Pinned` revisions
    /// untouched. Returns the resolved [`InstalledRevision`] and any superseded pack
    /// directories to remove from disk after the index commit.
    pub(crate) fn commit_index_entry(
        &self,
        pack_id: &str,
        record: IndexedRevision,
    ) -> Result<(InstalledRevision, Vec<PathBuf>)> {
        let _idx_lock = self.lock_index()?;
        let mut index = self.load_index()?;
        let entry = index.packs.entry(pack_id.to_string()).or_default();

        let incoming_via = record.installed_via;
        let new_sha = record.pack_sha256.clone();
        let new_rev = record.rev.clone();

        // Key index records by `(rev, pack_sha256)` so two revisions sharing identical
        // unpacked bytes (`pack_sha256`) keep their own revision records without clobbering
        // an existing pin. Preserve an explicit `Pinned` marker on the same `(rev, sha)`.
        let existing_was_pinned = entry
            .revisions
            .iter()
            .find(|r| r.rev == new_rev && r.pack_sha256.eq_ignore_ascii_case(&new_sha))
            .is_some_and(|r| r.installed_via == InstalledVia::Pinned);

        let final_via = if existing_was_pinned || incoming_via == InstalledVia::Pinned {
            InstalledVia::Pinned
        } else {
            InstalledVia::Rolling
        };

        let stored = IndexedRevision {
            installed_via: final_via,
            ..record
        };

        entry
            .revisions
            .retain(|r| !(r.rev == new_rev && r.pack_sha256.eq_ignore_ascii_case(&new_sha)));
        entry.revisions.insert(0, stored.clone());

        let mut superseded_dirs = Vec::new();
        if incoming_via == InstalledVia::Rolling {
            entry.active_rolling = Some(new_sha.clone());
            let mut removed_shas = Vec::new();
            let mut kept = Vec::with_capacity(entry.revisions.len());
            for rev in entry.revisions.drain(..) {
                let is_incoming =
                    rev.rev == new_rev && rev.pack_sha256.eq_ignore_ascii_case(&new_sha);
                if !is_incoming && rev.installed_via == InstalledVia::Rolling {
                    removed_shas.push(rev.pack_sha256);
                } else {
                    kept.push(rev);
                }
            }
            entry.revisions = kept;
            // Only delete a superseded content-addressed directory if no remaining
            // revision record still references that `pack_sha256`.
            for sha in removed_shas {
                let still_referenced = entry
                    .revisions
                    .iter()
                    .any(|r| r.pack_sha256.eq_ignore_ascii_case(&sha));
                if !still_referenced {
                    let dir = self.pack_dir(pack_id, &sha);
                    if !superseded_dirs.contains(&dir) {
                        superseded_dirs.push(dir);
                    }
                }
            }
        }

        self.write_index_atomic(&index)?;
        let installed = self.to_installed_revision(pack_id, &stored);
        Ok((installed, superseded_dirs))
    }

    /// Look up an installed revision satisfying `(pack_id, pin, policy)`.
    ///
    /// - When `pin` is `Some(pin)`: returns the installed revision whose `rev` and
    ///   `pack_sha256` match the pin.
    /// - When `pin` is `None` and `policy` is [`PackPolicy::Rolling`]: returns the active
    ///   rolling revision, if one is installed.
    /// - When `pin` is `None` and `policy` is [`PackPolicy::Pinned`]: returns `None`
    ///   (pinned packs require an explicit pin).
    pub(crate) fn resolve_installed(
        &self,
        pack_id: &str,
        pin: Option<&PackPin>,
        policy: PackPolicy,
    ) -> Result<Option<InstalledRevision>> {
        validate_pack_id(pack_id)?;
        let index = self.load_index()?;
        let Some(entry) = index.packs.get(pack_id) else {
            return Ok(None);
        };

        if let Some(pin) = pin {
            let found = entry.revisions.iter().find(|r| {
                r.rev == pin.rev && r.pack_sha256.eq_ignore_ascii_case(pin.sha256.trim())
            });
            return Ok(found.map(|r| self.to_installed_revision(pack_id, r)));
        }

        match policy {
            PackPolicy::Rolling => {
                let Some(active_sha) = entry.active_rolling.as_deref() else {
                    return Ok(None);
                };
                let found = entry
                    .revisions
                    .iter()
                    .find(|r| {
                        r.pack_sha256.eq_ignore_ascii_case(active_sha)
                            && r.installed_via == InstalledVia::Rolling
                    })
                    .or_else(|| {
                        entry
                            .revisions
                            .iter()
                            .find(|r| r.pack_sha256.eq_ignore_ascii_case(active_sha))
                    });
                Ok(found.map(|r| self.to_installed_revision(pack_id, r)))
            }
            PackPolicy::Pinned => Ok(None),
        }
    }

    /// Fast integrity check: verifies `pack.json` matches `rev` and every listed file
    /// exists as a regular file with matching byte length.
    pub(crate) fn fast_check(&self, rev: &InstalledRevision) -> Result<()> {
        let _ = fast_check_pack(rev)?;
        Ok(())
    }

    /// Full content verification: re-hashes every file under `data/` and verifies
    /// `compute_pack_sha256` matches `rev.pack_sha256` with no extra files or symlinks.
    pub(crate) fn full_verify(&self, rev: &InstalledRevision) -> Result<()> {
        full_verify_pack(rev)
    }

    /// Remove one installed revision (`rev = Some("<rev-or-sha256>")`) or all installed
    /// revisions (`rev = None`) of `pack_id`. Returns the bytes reclaimed on disk.
    pub(crate) fn remove(&self, pack_id: &str, rev: Option<&str>) -> Result<u64> {
        validate_pack_id(pack_id)?;
        let pack_root = self.root.join(PACKS_DIR).join(pack_id);
        if !self.index_path().exists() && !pack_root.exists() {
            return Ok(0);
        }

        let _pack_lock = self.lock_pack(pack_id)?;
        let dirs_to_remove: Vec<PathBuf> = {
            let _idx_lock = self.lock_index()?;
            let mut index = self.load_index()?;
            let Some(entry) = index.packs.get_mut(pack_id) else {
                return Ok(0);
            };

            let mut removed_shas = Vec::new();
            match rev {
                None => {
                    for r in entry.revisions.drain(..) {
                        removed_shas.push(r.pack_sha256);
                    }
                    entry.active_rolling = None;
                }
                Some(selector) => {
                    let mut kept = Vec::with_capacity(entry.revisions.len());
                    for r in entry.revisions.drain(..) {
                        if r.rev == selector || r.pack_sha256.eq_ignore_ascii_case(selector) {
                            removed_shas.push(r.pack_sha256);
                        } else {
                            kept.push(r);
                        }
                    }
                    entry.revisions = kept;
                    if let Some(active) = entry.active_rolling.as_deref()
                        && removed_shas
                            .iter()
                            .any(|sha| sha.eq_ignore_ascii_case(active))
                    {
                        entry.active_rolling = entry
                            .revisions
                            .iter()
                            .find(|r| r.installed_via == InstalledVia::Rolling)
                            .map(|r| r.pack_sha256.clone());
                    }
                }
            }

            if removed_shas.is_empty() {
                return Ok(0);
            }

            // Only delete content-addressed directories that no remaining index record
            // still references (e.g. two rev labels sharing the same `pack_sha256`).
            let mut unreferenced_dirs = Vec::new();
            for sha in removed_shas {
                let still_referenced = entry
                    .revisions
                    .iter()
                    .any(|r| r.pack_sha256.eq_ignore_ascii_case(&sha));
                if !still_referenced {
                    let dir = self.pack_dir(pack_id, &sha);
                    if !unreferenced_dirs.contains(&dir) {
                        unreferenced_dirs.push(dir);
                    }
                }
            }

            if entry.revisions.is_empty() {
                index.packs.remove(pack_id);
            }
            self.write_index_atomic(&index)?;

            unreferenced_dirs
        };

        let mut reclaimed = 0u64;
        for dir in dirs_to_remove {
            if dir.exists() {
                reclaimed = reclaimed.saturating_add(dir_size_bytes(&dir));
                std::fs::remove_dir_all(&dir)
                    .map_err(|source| Error::LocalAssetStoreIo { path: dir, source })?;
            }
        }

        // Clean up the empty `<root>/packs/<pack-id>` directory if nothing remains in it.
        if pack_root.exists() {
            let _ = std::fs::remove_dir(&pack_root);
        }

        Ok(reclaimed)
    }

    pub(crate) fn to_installed_revision(
        &self,
        pack_id: &str,
        rec: &IndexedRevision,
    ) -> InstalledRevision {
        InstalledRevision {
            rev: rec.rev.clone(),
            pack_sha256: rec.pack_sha256.clone(),
            installed_bytes: rec.installed_bytes,
            installed_at: rec.installed_at.clone(),
            installed_via: rec.installed_via,
            path: self.pack_dir(pack_id, &rec.pack_sha256),
        }
    }
}

/// Validate that a pack id is a safe single-segment slug usable in paths and lock names.
pub(crate) fn validate_pack_id(pack_id: &str) -> Result<()> {
    if pack_id.is_empty() {
        return Err(Error::LocalAssetInvalidId {
            pack_id: pack_id.to_string(),
            reason: "pack id must not be empty".to_string(),
        });
    }
    let first = pack_id.as_bytes()[0];
    if !first.is_ascii_alphanumeric() {
        return Err(Error::LocalAssetInvalidId {
            pack_id: pack_id.to_string(),
            reason: "pack id must start with an ASCII letter or digit".to_string(),
        });
    }
    if pack_id.contains("..")
        || !pack_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    {
        return Err(Error::LocalAssetInvalidId {
            pack_id: pack_id.to_string(),
            reason: "pack id may only contain ASCII letters, digits, '-', '_', and '.' (no '..')"
                .to_string(),
        });
    }
    Ok(())
}

/// Validate that a digest string is 64 lower-case hex characters.
pub(crate) fn validate_pack_sha256(pack_id: &str, sha256: &str) -> Result<()> {
    if !is_valid_sha256_hex(sha256) {
        return Err(Error::LocalAssetInvalidId {
            pack_id: pack_id.to_string(),
            reason: format!("invalid pack_sha256 '{sha256}' (expected 64 lower-case hex chars)"),
        });
    }
    Ok(())
}

/// Parse the owning PID from a staging directory name (`<pack-id>-<pid>-<n>` or
/// `<pack-id>-<pid>-<n>-old`).
fn parse_staging_pid(name: &str) -> Option<u32> {
    let base = name.strip_suffix("-old").unwrap_or(name);
    let mut parts = base.rsplitn(3, '-');
    let seq = parts.next()?;
    let pid_str = parts.next()?;
    let pack_id = parts.next()?;
    if pack_id.is_empty() || seq.parse::<u64>().is_err() {
        return None;
    }
    let pid = pid_str.parse::<u32>().ok()?;
    (pid > 0).then_some(pid)
}

/// Return true if process `pid` is currently alive on this machine.
fn is_pid_alive(pid: u32) -> bool {
    if pid == std::process::id() {
        return true;
    }
    #[cfg(unix)]
    {
        if pid == 0 || pid > i32::MAX as u32 {
            return false;
        }
        // `kill(pid, 0)` performs an existence/permission check without sending a signal.
        let rc = unsafe { libc::kill(pid as libc::pid_t, 0) };
        if rc == 0 {
            return true;
        }
        let err = std::io::Error::last_os_error();
        match err.raw_os_error() {
            Some(code) if code == libc::ESRCH => false,
            Some(code) if code == libc::EPERM => true,
            _ => true,
        }
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
        false
    }
}

fn acquire_lock(path: &Path) -> Result<FileLockGuard> {
    let file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(path)
        .map_err(|source| Error::LocalAssetStoreIo {
            path: path.to_path_buf(),
            source,
        })?;
    file.lock().map_err(|source| Error::LocalAssetStoreIo {
        path: path.to_path_buf(),
        source,
    })?;
    Ok(FileLockGuard { file })
}

fn nearest_existing_ancestor(path: &Path) -> Result<PathBuf> {
    let mut cur = path.to_path_buf();
    loop {
        if cur.exists() {
            return Ok(cur);
        }
        if !cur.pop() {
            return std::env::current_dir().map_err(|source| Error::LocalAssetStoreIo {
                path: path.to_path_buf(),
                source,
            });
        }
    }
}

fn available_bytes_on_fs(path: &Path) -> Result<u64> {
    #[cfg(unix)]
    {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;

        let c_path =
            CString::new(path.as_os_str().as_bytes()).map_err(|e| Error::LocalAssetStoreIo {
                path: path.to_path_buf(),
                source: std::io::Error::new(std::io::ErrorKind::InvalidInput, e),
            })?;
        let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
        let rc = unsafe { libc::statvfs(c_path.as_ptr(), &mut stat) };
        if rc != 0 {
            return Err(Error::LocalAssetStoreIo {
                path: path.to_path_buf(),
                source: std::io::Error::last_os_error(),
            });
        }
        // `libc::statvfs` field widths vary by platform (`u32` on macOS, `u64` on 64-bit Linux).
        #[allow(clippy::unnecessary_cast)]
        let block_size = if stat.f_frsize > 0 {
            stat.f_frsize as u64
        } else {
            stat.f_bsize as u64
        };
        #[allow(clippy::unnecessary_cast)]
        Ok((stat.f_bavail as u64).saturating_mul(block_size))
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        Ok(u64::MAX)
    }
}

/// Binary plist encoding of the string `"com.apple.backupd"`, identical to the payload
/// written by `tmutil addexclusion` and `NSURLIsExcludedFromBackupKey`.
#[cfg(target_os = "macos")]
pub(crate) const MACOS_BACKUP_EXCLUDE_XATTR: &str =
    "com.apple.metadata:com_apple_backup_excludeItem";

#[cfg(target_os = "macos")]
pub(crate) const MACOS_BACKUP_EXCLUDE_PLIST: [u8; 61] = [
    98, 112, 108, 105, 115, 116, 48, 48, 95, 16, 17, 99, 111, 109, 46, 97, 112, 112, 108, 101, 46,
    98, 97, 99, 107, 117, 112, 100, 8, 0, 0, 0, 0, 0, 0, 1, 1, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0,
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 28,
];

fn apply_backup_exclusion(path: &Path) -> Result<()> {
    #[cfg(target_os = "macos")]
    {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;

        let c_path =
            CString::new(path.as_os_str().as_bytes()).map_err(|e| Error::LocalAssetStoreIo {
                path: path.to_path_buf(),
                source: std::io::Error::new(std::io::ErrorKind::InvalidInput, e),
            })?;
        let c_attr =
            CString::new(MACOS_BACKUP_EXCLUDE_XATTR).expect("static xattr name has no NUL");
        let rc = unsafe {
            libc::setxattr(
                c_path.as_ptr(),
                c_attr.as_ptr(),
                MACOS_BACKUP_EXCLUDE_PLIST.as_ptr().cast(),
                MACOS_BACKUP_EXCLUDE_PLIST.len(),
                0,
                0,
            )
        };
        if rc != 0 {
            let err = std::io::Error::last_os_error();
            // Ignore filesystems that do not support extended attributes.
            if matches!(err.raw_os_error(), Some(code) if code == libc::ENOTSUP || code == libc::EOPNOTSUPP)
            {
                return Ok(());
            }
            return Err(Error::LocalAssetStoreIo {
                path: path.to_path_buf(),
                source: err,
            });
        }
        Ok(())
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = path;
        Ok(())
    }
}

/// Recursively measure regular file bytes inside `dir` (best-effort for reporting).
pub(crate) fn dir_size_bytes(dir: &Path) -> u64 {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    let mut total = 0u64;
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_dir() {
            total = total.saturating_add(dir_size_bytes(&path));
        } else if meta.file_type().is_file() {
            total = total.saturating_add(meta.len());
        }
    }
    total
}

#[cfg(all(test, target_os = "macos"))]
fn read_backup_exclusion_xattr(path: &Path) -> std::io::Result<Option<Vec<u8>>> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    let c_path = CString::new(path.as_os_str().as_bytes()).unwrap();
    let c_attr = CString::new(MACOS_BACKUP_EXCLUDE_XATTR).unwrap();
    let len = unsafe {
        libc::getxattr(
            c_path.as_ptr(),
            c_attr.as_ptr(),
            std::ptr::null_mut(),
            0,
            0,
            0,
        )
    };
    if len < 0 {
        let err = std::io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::ENOATTR) {
            return Ok(None);
        }
        return Err(err);
    }
    let mut buf = vec![0u8; len as usize];
    let got = unsafe {
        libc::getxattr(
            c_path.as_ptr(),
            c_attr.as_ptr(),
            buf.as_mut_ptr().cast(),
            buf.len(),
            0,
            0,
        )
    };
    if got < 0 {
        return Err(std::io::Error::last_os_error());
    }
    buf.truncate(got as usize);
    Ok(Some(buf))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_root_uses_env_var_then_home_arcform_assets() {
        let home = PathBuf::from("/Users/analyst");

        assert_eq!(
            AssetStore::resolve_root(Some(OsString::from("/custom/assets")), Some(home.clone()),),
            Some(PathBuf::from("/custom/assets")),
            "ARCFORM_ASSETS_DIR takes precedence over home"
        );
        assert_eq!(
            AssetStore::resolve_root(Some(OsString::from("")), Some(home.clone())),
            Some(home.join(".arcform").join("assets")),
            "empty ARCFORM_ASSETS_DIR falls back to ~/.arcform/assets"
        );
        assert_eq!(
            AssetStore::resolve_root(None, Some(home.clone())),
            Some(home.join(".arcform").join("assets")),
            "unset ARCFORM_ASSETS_DIR uses ~/.arcform/assets"
        );
        assert_eq!(
            AssetStore::resolve_root(None, None),
            None,
            "neither env nor home returns None"
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_root_sets_backup_exclusion_xattr() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("assets");
        let store = AssetStore::at(root.clone());
        store.ensure_root().unwrap();

        let value = read_backup_exclusion_xattr(&root)
            .unwrap()
            .expect("backup exclusion xattr must be set on macOS");
        assert_eq!(value.as_slice(), &MACOS_BACKUP_EXCLUDE_PLIST);
    }

    #[test]
    fn parse_staging_pid_handles_hyphenated_pack_ids_and_old_suffix() {
        assert_eq!(parse_staging_pid("libpostal-999999-1"), Some(999999));
        assert_eq!(parse_staging_pid("clip-vit-b32-42-0"), Some(42));
        assert_eq!(parse_staging_pid("clip-vit-b32-42-3-old"), Some(42));
        assert_eq!(parse_staging_pid("invalid"), None);
        assert_eq!(parse_staging_pid("-123-0"), None);
        assert_eq!(parse_staging_pid("pack-0-1"), None);
    }

    #[test]
    fn validate_pack_id_rejects_traversal_and_reserved_prefixes() {
        assert!(validate_pack_id("libpostal").is_ok());
        assert!(validate_pack_id("clip-vit-b32").is_ok());
        assert!(validate_pack_id("model_v1.2").is_ok());

        for bad in [
            "",
            ".index",
            "-dash",
            "_under",
            "../escape",
            "a/b",
            "a..b",
            "a\\b",
        ] {
            assert!(
                validate_pack_id(bad).is_err(),
                "expected validate_pack_id to reject {bad:?}"
            );
        }

        assert!(validate_pack_sha256("libpostal", &"a".repeat(64)).is_ok());
        assert!(validate_pack_sha256("libpostal", "not-a-sha").is_err());
        assert!(validate_pack_sha256("libpostal", &"A".repeat(64)).is_err());
    }

    #[test]
    fn free_bytes_works_before_root_is_created() {
        let dir = tempfile::tempdir().unwrap();
        let store = AssetStore::at(dir.path().join("not-yet-created").join("assets"));
        let free = store.free_bytes().unwrap();
        assert!(free > 0, "expected positive free space on temp volume");
    }

    #[test]
    fn cleanup_stale_staging_removes_dead_pid_and_keeps_live_pid() {
        let dir = tempfile::tempdir().unwrap();
        let store = AssetStore::at(dir.path().join("assets"));
        let dead_dir = store.staging_root().join("libpostal-999999-1");
        let live_dir = store
            .staging_root()
            .join(format!("libpostal-{}-2", std::process::id()));
        let unknown_dir = store.staging_root().join("unrelated");
        std::fs::create_dir_all(&dead_dir).unwrap();
        std::fs::write(dead_dir.join("partial.bin"), b"partial").unwrap();
        std::fs::create_dir_all(&live_dir).unwrap();
        std::fs::write(live_dir.join("active.bin"), b"active").unwrap();
        std::fs::create_dir_all(&unknown_dir).unwrap();

        let cleaned = store.cleanup_stale_staging().unwrap();
        assert_eq!(cleaned, 1);
        assert!(!dead_dir.exists(), "dead-PID staging dir must be removed");
        assert!(live_dir.exists(), "live-PID staging dir must be preserved");
        assert!(
            unknown_dir.exists(),
            "unrelated staging entry must be untouched"
        );
    }

    #[test]
    fn resolve_installed_respects_policy_pin_mismatch_and_absent_rolling() {
        let dir = tempfile::tempdir().unwrap();
        let store = AssetStore::at(dir.path().join("assets"));

        // Empty store returns None and remove is a no-op returning 0.
        assert!(
            store
                .resolve_installed("libpostal", None, PackPolicy::Rolling)
                .unwrap()
                .is_none()
        );
        assert_eq!(store.remove("libpostal", None).unwrap(), 0);

        // Commit a Pinned revision only (active_rolling stays None).
        let sha_a = "a".repeat(64);
        let _lock = store.lock_pack("libpostal").unwrap();
        let _ = store
            .commit_index_entry(
                "libpostal",
                IndexedRevision {
                    rev: "2026-01".to_string(),
                    pack_sha256: sha_a.clone(),
                    installed_bytes: 100,
                    installed_at: "2026-01-01T00:00:00Z".to_string(),
                    installed_via: InstalledVia::Pinned,
                },
            )
            .unwrap();
        drop(_lock);

        // Rolling resolution with no active rolling pointer returns None.
        assert!(
            store
                .resolve_installed("libpostal", None, PackPolicy::Rolling)
                .unwrap()
                .is_none()
        );
        // Pinned policy with no explicit pin returns None.
        assert!(
            store
                .resolve_installed("libpostal", None, PackPolicy::Pinned)
                .unwrap()
                .is_none()
        );
        // Pin with matching rev but wrong sha returns None.
        let wrong_pin = PackPin {
            rev: "2026-01".to_string(),
            sha256: "b".repeat(64),
        };
        assert!(
            store
                .resolve_installed("libpostal", Some(&wrong_pin), PackPolicy::Pinned)
                .unwrap()
                .is_none()
        );
        // Matching pin resolves cleanly.
        let good_pin = PackPin {
            rev: "2026-01".to_string(),
            sha256: sha_a,
        };
        let resolved = store
            .resolve_installed("libpostal", Some(&good_pin), PackPolicy::Pinned)
            .unwrap()
            .unwrap();
        assert_eq!(resolved.rev, "2026-01");
        assert_eq!(resolved.installed_via, InstalledVia::Pinned);

        // Removing an unknown rev leaves the installed pin untouched.
        assert_eq!(store.remove("libpostal", Some("nonexistent")).unwrap(), 0);
        assert!(
            store
                .resolve_installed("libpostal", Some(&good_pin), PackPolicy::Pinned)
                .unwrap()
                .is_some()
        );
    }
}
