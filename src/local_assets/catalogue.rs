//! Compiled-in pack catalogue schema and deterministic pack digest computation.

// Consumed across the local asset store, CLI, and runner; allowed while only the
// catalogue, manifest pins, and operator hooks are wired.
#![allow(dead_code)]

use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};

/// Optional environment variable pointing to a local JSON pack catalogue file (for
/// integration tests and local fixtures). When unset or empty, [`PackCatalogue::from_env`]
/// uses [`PackCatalogue::builtin`].
pub(crate) const ASSETS_CATALOGUE_ENV: &str = "ARCFORM_ASSETS_CATALOGUE";

/// Default pinning policy for a local asset pack.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum PackPolicy {
    /// Reference packs (such as address tables or boundary data) float on the machine's
    /// active installed revision by default, and may still be explicitly pinned in `packs:`.
    Rolling,
    /// Model and embedding weights require an explicit revision pin in top-level `packs:`
    /// so outputs stay reproducible across machines.
    Pinned,
}

impl PackPolicy {
    /// Canonical lowercase name used in JSON output and run records.
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            PackPolicy::Rolling => "rolling",
            PackPolicy::Pinned => "pinned",
        }
    }
}

/// Supported archive container formats for multi-file packs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ArchiveFormat {
    TarGz,
    Zip,
}

impl ArchiveFormat {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            ArchiveFormat::TarGz => "tar.gz",
            ArchiveFormat::Zip => "zip",
        }
    }
}

/// One directly downloadable file within a [`PackSource::Files`] pack revision.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct PackFileSpec {
    /// Target path relative to the pack's `data/` directory (POSIX `/` separators).
    pub rel_path: String,
    /// Canonical upstream HTTPS URL.
    pub url: String,
    /// Expected SHA-256 of the file as 64 lower-case hex digits.
    pub sha256: String,
    /// Expected byte length of the file.
    pub download_bytes: u64,
}

/// One unpacked file expected after extracting a [`PackSource::Archive`] pack revision.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ExpectedFile {
    /// Target path relative to the pack's `data/` directory (POSIX `/` separators).
    pub rel_path: String,
    /// Expected SHA-256 of the unpacked file as 64 lower-case hex digits.
    pub sha256: String,
    /// Expected byte length of the unpacked file.
    pub bytes: u64,
}

/// How a pack revision's payload is fetched and unpacked.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum PackSource {
    /// One or more standalone files downloaded directly into `data/`.
    Files(Vec<PackFileSpec>),
    /// A single compressed archive verified before extraction and removed once unpacked.
    Archive {
        format: ArchiveFormat,
        url: String,
        sha256: String,
        download_bytes: u64,
        unpacked_bytes: u64,
        files: Vec<ExpectedFile>,
    },
}

impl PackSource {
    /// Total bytes transferred over the network to install this revision.
    pub(crate) fn download_bytes(&self) -> u64 {
        match self {
            PackSource::Files(files) => files.iter().map(|f| f.download_bytes).sum(),
            PackSource::Archive { download_bytes, .. } => *download_bytes,
        }
    }

    /// Total bytes occupied on disk after installation (excluding the discarded archive).
    pub(crate) fn unpacked_bytes(&self) -> u64 {
        match self {
            PackSource::Files(files) => files.iter().map(|f| f.download_bytes).sum(),
            PackSource::Archive { unpacked_bytes, .. } => *unpacked_bytes,
        }
    }

    /// All upstream URLs referenced by this revision.
    pub(crate) fn urls(&self) -> Vec<&str> {
        match self {
            PackSource::Files(files) => files.iter().map(|f| f.url.as_str()).collect(),
            PackSource::Archive { url, .. } => vec![url.as_str()],
        }
    }
}

/// One immutable, content-addressed revision of a pack in the catalogue.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct PackRevision {
    /// Short revision identifier (for example `"2026-01"`).
    pub rev: String,
    /// ISO-8601 release date.
    pub released_at: String,
    /// Upstream download source and expected unpacked file manifest.
    pub source: PackSource,
    /// Canonical deterministic digest computed by [`compute_pack_sha256`].
    pub pack_sha256: String,
    /// SPDX licence expression.
    pub licence: String,
    /// Upstream attribution or project URL.
    pub attribution_url: String,
}

impl PackRevision {
    pub(crate) fn download_bytes(&self) -> u64 {
        self.source.download_bytes()
    }

    pub(crate) fn unpacked_bytes(&self) -> u64 {
        self.source.unpacked_bytes()
    }
}

/// A curated pack entry in the compiled-in catalogue.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct PackDef {
    /// Stable pack slug (for example `"libpostal"` or `"clip-vit-b32"`).
    pub id: String,
    /// Plain-language display name.
    pub name: String,
    /// Short plain-language description of what the pack provides.
    pub description: String,
    /// Names of operators that consume this pack.
    pub operators: Vec<String>,
    /// Default pinning policy (`rolling` or `pinned`).
    pub policy: PackPolicy,
    /// Known revisions, ordered newest first.
    pub revisions: Vec<PackRevision>,
}

impl PackDef {
    /// The newest compiled-in revision of this pack, if any.
    pub(crate) fn latest_revision(&self) -> Option<&PackRevision> {
        self.revisions.first()
    }

    /// Look up a specific revision by its `rev` identifier.
    pub(crate) fn find_revision(&self, rev: &str) -> Option<&PackRevision> {
        self.revisions.iter().find(|r| r.rev == rev)
    }
}

/// Compiled-in catalogue of known local asset packs.
#[derive(Debug, Clone, Default)]
pub(crate) struct PackCatalogue {
    packs: Vec<PackDef>,
}

impl PackCatalogue {
    /// Return the curated pack catalogue compiled into this binary.
    ///
    /// Pack entries are added alongside each pack-consuming operator once their upstream
    /// URLs, byte counts, and SHA-256 digests are verified.
    pub(crate) fn builtin() -> Self {
        Self { packs: Vec::new() }
    }

    /// Construct a catalogue from an explicit list of pack definitions (for tests and fixtures).
    pub(crate) fn from_defs(packs: Vec<PackDef>) -> Self {
        Self { packs }
    }

    /// Load the active pack catalogue: reads the local JSON file named by
    /// `$ARCFORM_ASSETS_CATALOGUE` when set and non-empty (for integration tests and
    /// fixtures), otherwise returns [`Self::builtin`]. Never fetches over the network.
    pub(crate) fn from_env() -> Result<Self> {
        if let Some(path) = std::env::var_os(ASSETS_CATALOGUE_ENV)
            && !path.is_empty()
        {
            return Self::from_json_file(Path::new(&path));
        }
        Ok(Self::builtin())
    }

    /// Load a pack catalogue from a local JSON file containing a `Vec<PackDef>`.
    pub(crate) fn from_json_file(path: &Path) -> Result<Self> {
        let raw = std::fs::read_to_string(path).map_err(|source| Error::LocalAssetStoreIo {
            path: path.to_path_buf(),
            source,
        })?;
        let packs: Vec<PackDef> =
            serde_json::from_str(&raw).map_err(|e| Error::LocalAssetStoreIo {
                path: path.to_path_buf(),
                source: std::io::Error::new(std::io::ErrorKind::InvalidData, e),
            })?;
        Ok(Self::from_defs(packs))
    }

    /// Look up a pack definition by its stable slug id.
    pub(crate) fn get(&self, id: &str) -> Option<&PackDef> {
        self.packs.iter().find(|p| p.id == id)
    }

    /// Return the latest compiled-in revision for `id`, if the pack exists and has one.
    pub(crate) fn latest_revision(&self, id: &str) -> Option<&PackRevision> {
        self.get(id).and_then(PackDef::latest_revision)
    }

    /// Return a specific compiled-in revision `rev` for `id`, if both exist.
    pub(crate) fn find_revision(&self, id: &str, rev: &str) -> Option<&PackRevision> {
        self.get(id).and_then(|p| p.find_revision(rev))
    }

    /// Every pack definition in catalogue order.
    pub(crate) fn all(&self) -> &[PackDef] {
        &self.packs
    }
}

/// Return true if `s` is 64 lower-case ASCII hexadecimal characters.
pub(crate) fn is_valid_sha256_hex(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Compute the canonical `pack_sha256` digest over a pack's unpacked `(rel_path, file_sha256)`
/// pairs.
///
/// Pairs are sorted lexicographically so the digest is independent of filesystem or slice
/// iteration order, then hashed over `"{rel_path}\0{file_sha256}\n"` lines using
/// [`crate::state::content_hash`]. Changing any file's relative path or digest changes the
/// resulting pack digest.
pub(crate) fn compute_pack_sha256(files: &[(String, String)]) -> String {
    let mut sorted: Vec<(&str, &str)> = files
        .iter()
        .map(|(path, sha)| (path.as_str(), sha.as_str()))
        .collect();
    sorted.sort_unstable();

    let capacity: usize = sorted.iter().map(|(p, h)| p.len() + h.len() + 2).sum();
    let mut buf = Vec::with_capacity(capacity);
    for (rel_path, file_sha256) in sorted {
        buf.extend_from_slice(rel_path.as_bytes());
        buf.push(0);
        buf.extend_from_slice(file_sha256.as_bytes());
        buf.push(b'\n');
    }
    crate::state::content_hash(&buf)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compute_pack_sha256_is_order_independent_and_path_sensitive() {
        let h_a = "a".repeat(64);
        let h_b = "b".repeat(64);

        let first = compute_pack_sha256(&[
            ("b/weights.bin".to_string(), h_b.clone()),
            ("a/vocab.txt".to_string(), h_a.clone()),
        ]);
        let second = compute_pack_sha256(&[
            ("a/vocab.txt".to_string(), h_a.clone()),
            ("b/weights.bin".to_string(), h_b.clone()),
        ]);
        assert_eq!(first, second, "digest must not depend on input slice order");
        assert_eq!(first.len(), 64);

        let canonical = format!("a/vocab.txt\0{h_a}\nb/weights.bin\0{h_b}\n");
        assert_eq!(first, crate::state::content_hash(canonical.as_bytes()));

        let moved_path = compute_pack_sha256(&[
            ("moved/vocab.txt".to_string(), h_a.clone()),
            ("b/weights.bin".to_string(), h_b.clone()),
        ]);
        assert_ne!(
            first, moved_path,
            "digest must change when a relative path changes"
        );

        let changed_hash = compute_pack_sha256(&[
            ("a/vocab.txt".to_string(), "c".repeat(64)),
            ("b/weights.bin".to_string(), h_b),
        ]);
        assert_ne!(
            first, changed_hash,
            "digest must change when a file hash changes"
        );
    }

    #[test]
    fn pack_catalogue_lookup_latest_and_find_revision() {
        let rev_new = PackRevision {
            rev: "2026-02".to_string(),
            released_at: "2026-02-01".to_string(),
            source: PackSource::Files(vec![PackFileSpec {
                rel_path: "model.onnx".to_string(),
                url: "https://example.invalid/model-v2.onnx".to_string(),
                sha256: "2".repeat(64),
                download_bytes: 1_024,
            }]),
            pack_sha256: compute_pack_sha256(&[("model.onnx".to_string(), "2".repeat(64))]),
            licence: "MIT".to_string(),
            attribution_url: "https://example.invalid/clip".to_string(),
        };
        let rev_old = PackRevision {
            rev: "2026-01".to_string(),
            released_at: "2026-01-01".to_string(),
            source: PackSource::Archive {
                format: ArchiveFormat::TarGz,
                url: "https://example.invalid/model-v1.tar.gz".to_string(),
                sha256: "1".repeat(64),
                download_bytes: 512,
                unpacked_bytes: 2_048,
                files: vec![ExpectedFile {
                    rel_path: "model.onnx".to_string(),
                    sha256: "1".repeat(64),
                    bytes: 2_048,
                }],
            },
            pack_sha256: compute_pack_sha256(&[("model.onnx".to_string(), "1".repeat(64))]),
            licence: "MIT".to_string(),
            attribution_url: "https://example.invalid/clip".to_string(),
        };
        let catalogue = PackCatalogue::from_defs(vec![PackDef {
            id: "clip-vit-b32".to_string(),
            name: "CLIP ViT-B/32".to_string(),
            description: "Text and image embeddings".to_string(),
            operators: vec!["model.text.embed".to_string()],
            policy: PackPolicy::Pinned,
            revisions: vec![rev_new.clone(), rev_old.clone()],
        }]);

        assert_eq!(catalogue.all().len(), 1);
        assert_eq!(
            catalogue.get("clip-vit-b32").map(|p| p.policy),
            Some(PackPolicy::Pinned)
        );
        assert!(catalogue.get("missing").is_none());
        assert_eq!(
            catalogue
                .latest_revision("clip-vit-b32")
                .map(|r| r.rev.as_str()),
            Some("2026-02")
        );
        assert_eq!(
            catalogue
                .find_revision("clip-vit-b32", "2026-01")
                .map(|r| r.source.unpacked_bytes()),
            Some(2_048)
        );
        assert_eq!(rev_new.download_bytes(), 1_024);
        assert_eq!(rev_new.unpacked_bytes(), 1_024);
        assert_eq!(rev_old.download_bytes(), 512);
        assert_eq!(rev_old.unpacked_bytes(), 2_048);
        assert!(catalogue.find_revision("clip-vit-b32", "unknown").is_none());
    }

    #[test]
    fn builtin_catalogue_entries_satisfy_invariants() {
        let catalogue = PackCatalogue::builtin();
        let mut seen_ids = std::collections::HashSet::new();
        for pack in catalogue.all() {
            assert!(
                seen_ids.insert(pack.id.as_str()),
                "duplicate pack id '{}'",
                pack.id
            );
            assert!(!pack.id.is_empty());
            assert!(!pack.name.trim().is_empty());
            assert!(!pack.description.trim().is_empty());
            assert!(
                !pack.revisions.is_empty(),
                "pack '{}' must have at least one revision",
                pack.id
            );
            for rev in &pack.revisions {
                assert!(!rev.rev.trim().is_empty());
                assert!(!rev.licence.trim().is_empty());
                assert!(
                    is_valid_sha256_hex(&rev.pack_sha256),
                    "pack '{}' rev '{}' has invalid pack_sha256",
                    pack.id,
                    rev.rev
                );
                assert!(rev.download_bytes() > 0);
                assert!(rev.unpacked_bytes() > 0);
                for url in rev.source.urls() {
                    assert!(
                        url.starts_with("https://"),
                        "pack '{}' rev '{}' url must use https: {url}",
                        pack.id,
                        rev.rev
                    );
                }
            }
        }
    }
}
