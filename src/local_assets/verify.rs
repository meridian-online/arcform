//! Pack manifest schema, relative-path sanitisation, and integrity verification.
//!
//! Two verification levels serve two different moments in a pack's lifecycle:
//!
//! - **Fast check** ([`fast_check_pack`], used on `arc run` load): parses `pack.json`,
//!   confirms `pack_sha256` matches the expected revision, and checks every listed file
//!   under `data/` exists as a regular file with matching byte length. Avoids hashing
//!   multi-gigabyte packs on every run.
//! - **Full verify** ([`full_verify_pack`], used on `arc assets verify` and
//!   `arc run --verify-assets`): runs the fast check, re-hashes every file under `data/`,
//!   verifies each file's SHA-256 and the canonical [`compute_pack_sha256`], and confirms
//!   no unexpected extra files or symlinks sit in `data/`.

// Consumed across the store, CLI, and runner; allowed while Task 3/4 callers are not yet wired.
#![allow(dead_code)]

use std::collections::BTreeSet;
use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};
use crate::fetch_cache::hash_file;
use crate::local_assets::catalogue::{compute_pack_sha256, is_valid_sha256_hex};
use crate::local_assets::store::InstalledRevision;

/// Name of the verified pack manifest written inside `packs/<pack-id>/<pack_sha256>/`.
pub(crate) const PACK_MANIFEST_FILENAME: &str = "pack.json";

/// Subdirectory holding the unpacked payload files inside `packs/<pack-id>/<pack_sha256>/`.
pub(crate) const PACK_DATA_DIR: &str = "data";

/// One file recorded inside [`PackManifest`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct PackManifestFile {
    /// Path relative to `data/` using POSIX `/` separators.
    pub rel_path: String,
    /// Lower-case 64-character hex SHA-256 of the file's bytes.
    pub sha256: String,
    /// Byte length of the file.
    pub bytes: u64,
}

/// Verified manifest stored at `packs/<pack-id>/<pack_sha256>/pack.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct PackManifest {
    pub id: String,
    pub rev: String,
    pub pack_sha256: String,
    pub files: Vec<PackManifestFile>,
    pub installed_bytes: u64,
    pub installed_at: String,
    pub licence: String,
}

/// Validate a pack-relative file path and normalise it to a canonical POSIX string and
/// relative [`PathBuf`].
///
/// Rejects empty paths, leading slashes, Windows drive prefixes, backslashes, NUL bytes,
/// and any `..` traversal component. Leading or redundant `.` segments are stripped; a
/// path with no normal components remaining is rejected.
pub(crate) fn validate_rel_path(raw: &str) -> std::result::Result<(String, PathBuf), String> {
    if raw.is_empty() {
        return Err("empty path".to_string());
    }
    if raw.contains('\0') {
        return Err(format!("path contains NUL byte: {raw:?}"));
    }
    if raw.contains('\\') {
        return Err(format!("backslash not allowed in pack path: {raw:?}"));
    }
    if raw.starts_with('/') {
        return Err(format!("absolute path not allowed: {raw:?}"));
    }

    let mut parts: Vec<String> = Vec::new();
    let mut rel = PathBuf::new();

    for component in Path::new(raw).components() {
        match component {
            Component::CurDir => {}
            Component::Normal(seg) => {
                let Some(s) = seg.to_str() else {
                    return Err(format!("non-UTF-8 path component in {raw:?}"));
                };
                if s.is_empty() {
                    continue;
                }
                // Guard against Windows drive prefixes (e.g. `C:foo`) parsed as `Normal` on Unix.
                if parts.is_empty()
                    && s.len() >= 2
                    && s.as_bytes()[0].is_ascii_alphabetic()
                    && s.as_bytes()[1] == b':'
                {
                    return Err(format!("drive-prefixed path not allowed: {raw:?}"));
                }
                parts.push(s.to_string());
                rel.push(s);
            }
            Component::ParentDir => {
                return Err(format!("parent directory traversal not allowed: {raw:?}"));
            }
            Component::RootDir | Component::Prefix(_) => {
                return Err(format!("absolute path not allowed: {raw:?}"));
            }
        }
    }

    if parts.is_empty() {
        return Err(format!("path has no file components: {raw:?}"));
    }

    Ok((parts.join("/"), rel))
}

/// Infer the pack id from a revision directory path (`.../packs/<pack-id>/<pack_sha256>`).
pub(crate) fn pack_id_from_rev_path(rev_path: &Path) -> Option<String> {
    rev_path
        .parent()
        .and_then(|p| p.file_name())
        .and_then(|n| n.to_str())
        .map(ToString::to_string)
}

/// Read and parse `pack.json` from an installed pack directory.
pub(crate) fn read_pack_manifest(pack_dir: &Path, pack_id: &str) -> Result<PackManifest> {
    let manifest_path = pack_dir.join(PACK_MANIFEST_FILENAME);
    let raw = std::fs::read_to_string(&manifest_path).map_err(|e| Error::LocalAssetCorrupt {
        pack_id: pack_id.to_string(),
        detail: format!("cannot read {}: {e}", manifest_path.display()),
    })?;
    serde_json::from_str(&raw).map_err(|e| Error::LocalAssetCorrupt {
        pack_id: pack_id.to_string(),
        detail: format!("invalid {}: {e}", manifest_path.display()),
    })
}

/// Fast integrity check used on normal pack load: verifies `pack.json` matches the
/// expected revision metadata and every listed file under `data/` exists as a regular file
/// with the expected byte length.
pub(crate) fn fast_check_pack(rev: &InstalledRevision) -> Result<PackManifest> {
    let pack_id = pack_id_from_rev_path(&rev.path).unwrap_or_else(|| "unknown".to_string());
    let manifest = read_pack_manifest(&rev.path, &pack_id)?;

    if manifest.id != pack_id {
        return Err(Error::LocalAssetCorrupt {
            pack_id: pack_id.clone(),
            detail: format!(
                "pack.json id '{}' does not match directory pack '{}'",
                manifest.id, pack_id
            ),
        });
    }
    if manifest.rev != rev.rev {
        return Err(Error::LocalAssetCorrupt {
            pack_id,
            detail: format!(
                "pack.json rev '{}' does not match expected rev '{}'",
                manifest.rev, rev.rev
            ),
        });
    }
    if !is_valid_sha256_hex(&manifest.pack_sha256)
        || !manifest.pack_sha256.eq_ignore_ascii_case(&rev.pack_sha256)
    {
        return Err(Error::LocalAssetCorrupt {
            pack_id,
            detail: format!(
                "pack.json pack_sha256 '{}' does not match expected '{}'",
                manifest.pack_sha256, rev.pack_sha256
            ),
        });
    }
    if manifest.files.is_empty() {
        return Err(Error::LocalAssetCorrupt {
            pack_id,
            detail: "pack.json lists no files".to_string(),
        });
    }

    let data_dir = rev.data_dir();
    let dir_meta = std::fs::symlink_metadata(&data_dir).map_err(|e| Error::LocalAssetCorrupt {
        pack_id: pack_id.clone(),
        detail: format!("missing data directory {}: {e}", data_dir.display()),
    })?;
    if !dir_meta.file_type().is_dir() {
        return Err(Error::LocalAssetCorrupt {
            pack_id,
            detail: format!("{} is not a regular directory", data_dir.display()),
        });
    }

    let mut seen_paths = BTreeSet::new();
    for entry in &manifest.files {
        let (canonical, rel_path) =
            validate_rel_path(&entry.rel_path).map_err(|detail| Error::LocalAssetCorrupt {
                pack_id: pack_id.clone(),
                detail: format!("unsafe rel_path in pack.json: {detail}"),
            })?;
        if !seen_paths.insert(canonical.clone()) {
            return Err(Error::LocalAssetCorrupt {
                pack_id,
                detail: format!("duplicate file entry '{}' in pack.json", canonical),
            });
        }
        if !is_valid_sha256_hex(&entry.sha256) {
            return Err(Error::LocalAssetCorrupt {
                pack_id,
                detail: format!("invalid sha256 for '{}' in pack.json", canonical),
            });
        }
        let full = data_dir.join(&rel_path);
        let meta = std::fs::symlink_metadata(&full).map_err(|e| Error::LocalAssetCorrupt {
            pack_id: pack_id.clone(),
            detail: format!("missing file '{}': {e}", canonical),
        })?;
        if !meta.file_type().is_file() {
            return Err(Error::LocalAssetCorrupt {
                pack_id,
                detail: format!("'{}' is not a regular file", canonical),
            });
        }
        if meta.len() != entry.bytes {
            return Err(Error::LocalAssetCorrupt {
                pack_id,
                detail: format!(
                    "file '{}' has {} bytes on disk, expected {}",
                    canonical,
                    meta.len(),
                    entry.bytes
                ),
            });
        }
    }

    Ok(manifest)
}

/// Full content verification: runs [`fast_check_pack`], re-hashes every file under
/// `data/`, verifies each file's SHA-256 and the aggregate [`compute_pack_sha256`], and
/// confirms no extra files or symlinks exist under `data/`.
pub(crate) fn full_verify_pack(rev: &InstalledRevision) -> Result<()> {
    let manifest = fast_check_pack(rev)?;
    let pack_id = manifest.id.clone();
    let data_dir = rev.data_dir();

    let mut hashed_pairs: Vec<(String, String)> = Vec::with_capacity(manifest.files.len());
    let mut expected_paths = BTreeSet::new();

    for entry in &manifest.files {
        let (canonical, rel_path) =
            validate_rel_path(&entry.rel_path).map_err(|detail| Error::LocalAssetCorrupt {
                pack_id: pack_id.clone(),
                detail,
            })?;
        let full = data_dir.join(&rel_path);
        let actual_sha = hash_file(&full).map_err(|e| Error::LocalAssetCorrupt {
            pack_id: pack_id.clone(),
            detail: format!("cannot hash '{}': {e}", canonical),
        })?;
        if !actual_sha.eq_ignore_ascii_case(&entry.sha256) {
            return Err(Error::LocalAssetCorrupt {
                pack_id,
                detail: format!(
                    "SHA-256 mismatch for '{}': expected {}, got {}",
                    canonical, entry.sha256, actual_sha
                ),
            });
        }
        expected_paths.insert(canonical.clone());
        hashed_pairs.push((canonical, actual_sha));
    }

    let computed = compute_pack_sha256(&hashed_pairs);
    if !computed.eq_ignore_ascii_case(&rev.pack_sha256) {
        return Err(Error::LocalAssetCorrupt {
            pack_id,
            detail: format!(
                "computed pack_sha256 {} does not match expected {}",
                computed, rev.pack_sha256
            ),
        });
    }

    // Confirm no unexpected extra files or symlinks exist inside `data/`.
    let mut on_disk = BTreeSet::new();
    collect_data_files(&data_dir, &data_dir, &pack_id, &mut on_disk)?;
    if let Some(extra) = on_disk.difference(&expected_paths).next() {
        return Err(Error::LocalAssetCorrupt {
            pack_id,
            detail: format!("unexpected extra file '{}' inside data/", extra),
        });
    }

    Ok(())
}

fn collect_data_files(
    root: &Path,
    dir: &Path,
    pack_id: &str,
    out: &mut BTreeSet<String>,
) -> Result<()> {
    let entries = std::fs::read_dir(dir).map_err(|e| Error::LocalAssetCorrupt {
        pack_id: pack_id.to_string(),
        detail: format!("cannot list {}: {e}", dir.display()),
    })?;
    for entry in entries {
        let entry = entry.map_err(|e| Error::LocalAssetCorrupt {
            pack_id: pack_id.to_string(),
            detail: format!("cannot read directory entry in {}: {e}", dir.display()),
        })?;
        let path = entry.path();
        let meta = std::fs::symlink_metadata(&path).map_err(|e| Error::LocalAssetCorrupt {
            pack_id: pack_id.to_string(),
            detail: format!("cannot stat {}: {e}", path.display()),
        })?;
        let ft = meta.file_type();
        if ft.is_symlink() {
            return Err(Error::LocalAssetCorrupt {
                pack_id: pack_id.to_string(),
                detail: format!("unexpected symlink inside data/: {}", path.display()),
            });
        }
        if ft.is_dir() {
            collect_data_files(root, &path, pack_id, out)?;
        } else if ft.is_file() {
            let rel = path
                .strip_prefix(root)
                .map_err(|e| Error::LocalAssetCorrupt {
                    pack_id: pack_id.to_string(),
                    detail: format!("failed to strip data root prefix: {e}"),
                })?;
            let rel_str = rel
                .components()
                .map(|c| c.as_os_str().to_string_lossy().into_owned())
                .collect::<Vec<_>>()
                .join("/");
            out.insert(rel_str);
        } else {
            return Err(Error::LocalAssetCorrupt {
                pack_id: pack_id.to_string(),
                detail: format!("unexpected special file inside data/: {}", path.display()),
            });
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_rel_path_accepts_normal_paths_and_rejects_escapes() {
        assert_eq!(
            validate_rel_path("model.onnx").unwrap(),
            ("model.onnx".to_string(), PathBuf::from("model.onnx"))
        );
        assert_eq!(
            validate_rel_path("./sub/dir/vocab.txt").unwrap(),
            (
                "sub/dir/vocab.txt".to_string(),
                PathBuf::from("sub/dir/vocab.txt")
            )
        );

        for bad in [
            "",
            ".",
            "./",
            "../outside.txt",
            "a/../../outside.txt",
            "a/../b.txt",
            "/tmp/abs.txt",
            "a\\b.txt",
            "C:windows.txt",
            "bad\0name.txt",
        ] {
            assert!(
                validate_rel_path(bad).is_err(),
                "expected validate_rel_path to reject {bad:?}"
            );
        }
    }
}
