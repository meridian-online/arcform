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
    /// Canonical lowercase name used in JSON output and run logs.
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

/// One unpacked file expected after extracting a [`PackArchive`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ExpectedFile {
    /// Target path relative to the pack's `data/` directory (POSIX `/` separators).
    pub rel_path: String,
    /// Expected SHA-256 of the unpacked file as 64 lower-case hex digits.
    pub sha256: String,
    /// Expected byte length of the unpacked file.
    pub bytes: u64,
}

/// One compressed archive of a pack revision, verified before extraction and removed once
/// unpacked.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct PackArchive {
    pub format: ArchiveFormat,
    /// Canonical upstream HTTPS URL.
    pub url: String,
    /// Expected SHA-256 of the archive as 64 lower-case hex digits.
    pub sha256: String,
    /// Expected byte length of the archive.
    pub download_bytes: u64,
    /// Total byte length of `files`.
    pub unpacked_bytes: u64,
    /// Every file the archive holds, and no other.
    pub files: Vec<ExpectedFile>,
}

/// How a pack revision's payload is fetched and unpacked.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum PackSource {
    /// One or more standalone files downloaded directly into `data/`.
    Files(Vec<PackFileSpec>),
    /// A single archive unpacked into `data/`.
    Archive(PackArchive),
    /// Several archives unpacked one after another into the same `data/`, for a pack its
    /// upstream publishes in parts. No two may hold the same path.
    Archives(Vec<PackArchive>),
}

impl PackSource {
    /// The archives this revision is made of, in download order; none for
    /// [`PackSource::Files`].
    pub(crate) fn archives(&self) -> &[PackArchive] {
        match self {
            PackSource::Files(_) => &[],
            PackSource::Archive(archive) => std::slice::from_ref(archive),
            PackSource::Archives(archives) => archives,
        }
    }

    /// Files on disk once this revision is installed.
    pub(crate) fn file_count(&self) -> usize {
        match self {
            PackSource::Files(files) => files.len(),
            _ => self.archives().iter().map(|a| a.files.len()).sum(),
        }
    }

    /// Total bytes transferred over the network to install this revision.
    pub(crate) fn download_bytes(&self) -> u64 {
        match self {
            PackSource::Files(files) => files.iter().map(|f| f.download_bytes).sum(),
            _ => self.archives().iter().map(|a| a.download_bytes).sum(),
        }
    }

    /// Total bytes occupied on disk after installation (excluding the discarded archive).
    pub(crate) fn unpacked_bytes(&self) -> u64 {
        match self {
            PackSource::Files(files) => files.iter().map(|f| f.download_bytes).sum(),
            _ => self.archives().iter().map(|a| a.unpacked_bytes).sum(),
        }
    }

    /// All upstream URLs referenced by this revision.
    pub(crate) fn urls(&self) -> Vec<&str> {
        match self {
            PackSource::Files(files) => files.iter().map(|f| f.url.as_str()).collect(),
            _ => self.archives().iter().map(|a| a.url.as_str()).collect(),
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
    /// Names of connection types that consume this pack (for example `["snowflake"]`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub connections: Vec<String>,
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

/// Environment variable DuckDB's `snowflake` extension reads for the ADBC driver library path.
pub(crate) const SNOWFLAKE_DRIVER_ENV: &str = "SNOWFLAKE_ADBC_DRIVER_PATH";

/// The local asset pack id and shared library file name for this host's pinned Snowflake
/// ADBC driver, or `None` on platforms with no published driver pack (such as Intel Macs).
pub(crate) fn snowflake_driver_pack_for_host() -> Option<(&'static str, &'static str)> {
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    {
        Some((
            "snowflake-driver-macos-arm64",
            "libadbc_driver_snowflake.dylib",
        ))
    }
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    {
        Some((
            "snowflake-driver-linux-amd64",
            "libadbc_driver_snowflake.so",
        ))
    }
    #[cfg(not(any(
        all(target_os = "macos", target_arch = "aarch64"),
        all(target_os = "linux", target_arch = "x86_64"),
    )))]
    {
        None
    }
}

impl PackCatalogue {
    /// Return the curated pack catalogue compiled into this binary.
    ///
    /// A pack entry is added alongside the operator that consumes it, once its upstream
    /// URLs, byte counts and SHA-256 digests are verified.
    pub(crate) fn builtin() -> Self {
        Self {
            packs: vec![
                libpostal(),
                clip_vit_b32(),
                snowflake_driver_macos_arm64(),
                snowflake_driver_linux_amd64(),
            ],
        }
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

/// libpostal's parser model and dictionaries, as its version 1.0.0 release publishes them:
/// one archive of the tables that normalise text and one of the parser's model. Its third
/// archive, the language classifier, is left out because parsing an address does not use it.
fn libpostal() -> PackDef {
    let archive =
        |name: &str, sha256: &str, download_bytes, files: &[(&str, u64, &str)]| PackArchive {
            format: ArchiveFormat::TarGz,
            url: format!("https://github.com/openvenues/libpostal/releases/download/v1.0.0/{name}"),
            sha256: sha256.to_string(),
            download_bytes,
            unpacked_bytes: files.iter().map(|(_, bytes, _)| bytes).sum(),
            files: files
                .iter()
                .map(|(rel_path, bytes, sha256)| ExpectedFile {
                    rel_path: rel_path.to_string(),
                    sha256: sha256.to_string(),
                    bytes: *bytes,
                })
                .collect(),
        };
    PackDef {
        id: "libpostal".to_string(),
        name: "International addresses (libpostal)".to_string(),
        description: "The model libpostal reads addresses from any country with, trained on \
                      OpenStreetMap and OpenAddresses data"
            .to_string(),
        operators: vec!["parse_international_address".to_string()],
        connections: Vec::new(),
        policy: PackPolicy::Rolling,
        revisions: vec![PackRevision {
            rev: "1.0.0".to_string(),
            released_at: "2017-04-07".to_string(),
            source: PackSource::Archives(vec![
                archive(
                    "libpostal_data.tar.gz",
                    "d2ec50587bf3a7e46e18e5dcde32419134266f90774e3956f2c2f90d818ff9a1",
                    10_190_140,
                    &[
                        (
                            "address_expansions/address_dictionary.dat",
                            8_737_530,
                            "9fbf8779942bcc84841ac948ebd0c910b37edc7ff812125f09b6c39018747b1d",
                        ),
                        (
                            "numex/numex.dat",
                            396_966,
                            "269630109fac796ab576b7fb29a36f3279c0c194e46a9abe91684653bf082a38",
                        ),
                        (
                            "transliteration/transliteration.dat",
                            19_570_085,
                            "db75453e1d8a24302be0831304f9bb4792d41ea4e5a5e645c3839ee04763e64c",
                        ),
                    ],
                ),
                archive(
                    "parser.tar.gz",
                    "7194e9b0095f71aecb861269f675e50703e73e352a0b9d41c60f8d8ef5a03624",
                    752_483_239,
                    &[
                        (
                            "address_parser/address_parser_crf.dat",
                            1_014_429_504,
                            "e44b308e9e1942efe8ad8226929e29ca49e9ea2900ed36625c601c53509ba5c1",
                        ),
                        (
                            "address_parser/address_parser_phrases.dat",
                            137_484_586,
                            "739643ea06d8c492ba57bd51ba1dc1243853e7f8c6130e3a7bd30150221119e6",
                        ),
                        (
                            "address_parser/address_parser_postal_codes.dat",
                            621_588_636,
                            "7c5b20c541c16758cc73c41025f2327be525831dff272a6b4c3aeb901e481b1b",
                        ),
                        (
                            "address_parser/address_parser_vocab.trie",
                            99_219_597,
                            "962a985f29530440035bd379826f38e35f0f0fc718926444658d89bbd70829b1",
                        ),
                    ],
                ),
            ]),
            pack_sha256: "bf83737e1f79f5c5029935889f816abf1eb4184531ed89156ab26de20ef9ea73"
                .to_string(),
            licence: "MIT".to_string(),
            attribution_url: "https://github.com/openvenues/libpostal".to_string(),
        }],
    }
}

/// The Arrow ADBC Snowflake driver v1.17.0 for macOS Apple silicon (`osx_arm64`), loaded
/// by DuckDB's `snowflake` extension through `SNOWFLAKE_ADBC_DRIVER_PATH`.
fn snowflake_driver_macos_arm64() -> PackDef {
    let files = vec![
        ExpectedFile {
            rel_path: "libadbc_driver_snowflake.dylib".to_string(),
            sha256: "9c0a91cc3a613390615c26ba2db02f6984511192064d978a7c61ab2d88fb306d".to_string(),
            bytes: 54_237_874,
        },
        ExpectedFile {
            rel_path: "MANIFEST".to_string(),
            sha256: "8e6fd0c74a83e96539fd826ac866b2751e6a4bbc43da9dfdd92986e8092db2e1".to_string(),
            bytes: 891,
        },
        ExpectedFile {
            rel_path: "LICENSE".to_string(),
            sha256: "c6ae61d6677d940366f01e3c63d58788c5ca780c09afc47f4ae376633e8059a8".to_string(),
            bytes: 261_708,
        },
        ExpectedFile {
            rel_path: "NOTICE".to_string(),
            sha256: "4fce137769358fdd0fb98a6b099051653ede8cad4c232aa35a6bab226bcb3b2e".to_string(),
            bytes: 170,
        },
    ];
    PackDef {
        id: "snowflake-driver-macos-arm64".to_string(),
        name: "Snowflake ADBC driver (macOS Apple silicon)".to_string(),
        description: "The Arrow ADBC Snowflake driver used by DuckDB's snowflake extension on \
                      macOS Apple silicon"
            .to_string(),
        operators: Vec::new(),
        connections: vec!["snowflake".to_string()],
        policy: PackPolicy::Rolling,
        revisions: vec![PackRevision {
            rev: "1.17.0".to_string(),
            released_at: "2026-04-23".to_string(),
            source: PackSource::Archive(PackArchive {
                format: ArchiveFormat::TarGz,
                url: "https://github.com/adbc-drivers/snowflake/releases/download/go/v1.17.0/snowflake_macos_arm64_v1.17.0.tar.gz".to_string(),
                sha256: "5063a82518e65a5f22d58a2ccce2554c860c5cab816f7e41c03d0e14e5183d9b".to_string(),
                download_bytes: 15_360_832,
                unpacked_bytes: files.iter().map(|f| f.bytes).sum(),
                files,
            }),
            pack_sha256: "fa3b344c301fba35284055d7213085045eb1688bd8d408016b8aa924a403de32"
                .to_string(),
            licence: "Apache-2.0".to_string(),
            attribution_url: "https://github.com/adbc-drivers/snowflake".to_string(),
        }],
    }
}

/// The Arrow ADBC Snowflake driver v1.17.0 for Linux x86_64 (`linux_amd64`), loaded by
/// DuckDB's `snowflake` extension through `SNOWFLAKE_ADBC_DRIVER_PATH`.
fn snowflake_driver_linux_amd64() -> PackDef {
    let files = vec![
        ExpectedFile {
            rel_path: "libadbc_driver_snowflake.so".to_string(),
            sha256: "63cb6d66a8a601a9ac95b1b386e68e59665817c74ea8a5d8a922f0ab419fd6e6".to_string(),
            bytes: 66_128_112,
        },
        ExpectedFile {
            rel_path: "MANIFEST".to_string(),
            sha256: "eb0abf3051edf7d4dcf453b2a03c388f5a1c18db1e6aa8e1050bec5755f7df81".to_string(),
            bytes: 888,
        },
        ExpectedFile {
            rel_path: "LICENSE".to_string(),
            sha256: "c6ae61d6677d940366f01e3c63d58788c5ca780c09afc47f4ae376633e8059a8".to_string(),
            bytes: 261_708,
        },
        ExpectedFile {
            rel_path: "NOTICE".to_string(),
            sha256: "4fce137769358fdd0fb98a6b099051653ede8cad4c232aa35a6bab226bcb3b2e".to_string(),
            bytes: 170,
        },
    ];
    PackDef {
        id: "snowflake-driver-linux-amd64".to_string(),
        name: "Snowflake ADBC driver (Linux x86_64)".to_string(),
        description: "The Arrow ADBC Snowflake driver used by DuckDB's snowflake extension on \
                      Linux x86_64"
            .to_string(),
        operators: Vec::new(),
        connections: vec!["snowflake".to_string()],
        policy: PackPolicy::Rolling,
        revisions: vec![PackRevision {
            rev: "1.17.0".to_string(),
            released_at: "2026-04-23".to_string(),
            source: PackSource::Archive(PackArchive {
                format: ArchiveFormat::TarGz,
                url: "https://github.com/adbc-drivers/snowflake/releases/download/go/v1.17.0/snowflake_linux_amd64_v1.17.0.tar.gz".to_string(),
                sha256: "3c4572af00bea4b9e3b9cf6146ccb5b42d77103dc896401a4d5971d1c6a71ec7".to_string(),
                download_bytes: 18_171_846,
                unpacked_bytes: files.iter().map(|f| f.bytes).sum(),
                files,
            }),
            pack_sha256: "451650e22d9ff24f6608983412540c87b666adfe59e4accd3eedfc9ae934a968"
                .to_string(),
            licence: "Apache-2.0".to_string(),
            attribution_url: "https://github.com/adbc-drivers/snowflake".to_string(),
        }],
    }
}

/// The image encoder of CLIP ViT-B/32 as one ONNX file, from the commit that published it.
/// Pinned, because vectors from two models cannot be compared.
fn clip_vit_b32() -> PackDef {
    PackDef {
        id: "clip-vit-b32".to_string(),
        name: "CLIP ViT-B/32 image encoder".to_string(),
        description: "The model that turns an image into a vector of 512 numbers"
            .to_string(),
        operators: vec!["image_embed".to_string()],
        connections: Vec::new(),
        policy: PackPolicy::Pinned,
        revisions: vec![PackRevision {
            rev: "2024-10".to_string(),
            released_at: "2024-10-16".to_string(),
            source: PackSource::Files(vec![PackFileSpec {
                rel_path: "model.onnx".to_string(),
                url: "https://huggingface.co/Qdrant/clip-ViT-B-32-vision/resolve/e0c24ed0fa57fa3e4f97f30de74c51d944036ace/model.onnx"
                    .to_string(),
                sha256: "c68d3d9a200ddd2a8c8a5510b576d4c94d1ae383bf8b36dd8c084f94e1fb4d63"
                    .to_string(),
                download_bytes: 351_686_194,
            }]),
            pack_sha256: "bd47c04fd099228725cc6de90e40f0a1a9e574cd1917f98eb6181eb19fa1ae02"
                .to_string(),
            licence: "MIT".to_string(),
            attribution_url: "https://huggingface.co/Qdrant/clip-ViT-B-32-vision".to_string(),
        }],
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
            source: PackSource::Archive(PackArchive {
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
            }),
            pack_sha256: compute_pack_sha256(&[("model.onnx".to_string(), "1".repeat(64))]),
            licence: "MIT".to_string(),
            attribution_url: "https://example.invalid/clip".to_string(),
        };
        let catalogue = PackCatalogue::from_defs(vec![PackDef {
            id: "clip-vit-b32".to_string(),
            name: "CLIP ViT-B/32".to_string(),
            description: "Text and image embeddings".to_string(),
            operators: vec!["model.text.embed".to_string()],
            connections: Vec::new(),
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

    /// Check every invariant required of entries in the built-in pack catalogue:
    /// unique valid slug IDs, non-empty metadata and operator lists, valid ISO-8601
    /// `released_at` dates ordered newest first, unique revision tags, valid HTTPS URLs,
    /// valid 64-hex digests matching `compute_pack_sha256`, canonical relative file paths,
    /// consistent archive byte totals, and policy consistency.
    fn validate_catalogue_invariants(packs: &[PackDef]) -> std::result::Result<(), String> {
        use std::collections::HashSet;

        let mut seen_ids = HashSet::new();
        for pack in packs {
            if let Err(err) = crate::local_assets::store::validate_pack_id(&pack.id) {
                return Err(format!("invalid pack id '{}': {err}", pack.id));
            }
            if !seen_ids.insert(pack.id.as_str()) {
                return Err(format!("duplicate pack id '{}'", pack.id));
            }
            if pack.name.trim().is_empty() || pack.name != pack.name.trim() {
                return Err(format!(
                    "pack '{}' must have a non-empty trimmed name",
                    pack.id
                ));
            }
            if pack.description.trim().is_empty() {
                return Err(format!(
                    "pack '{}' must have a non-empty description",
                    pack.id
                ));
            }
            if pack.operators.is_empty() && pack.connections.is_empty() {
                return Err(format!(
                    "pack '{}' must list at least one consuming operator or connection",
                    pack.id
                ));
            }
            let mut seen_ops = HashSet::new();
            for op in &pack.operators {
                if op.trim().is_empty() || op != op.trim() {
                    return Err(format!(
                        "pack '{}' has an empty or untrimmed operator name '{op}'",
                        pack.id
                    ));
                }
                if !seen_ops.insert(op.as_str()) {
                    return Err(format!(
                        "pack '{}' lists duplicate operator '{op}'",
                        pack.id
                    ));
                }
            }

            // Policy serialisation and string form stay aligned.
            let expected_policy_str = match pack.policy {
                PackPolicy::Rolling => "rolling",
                PackPolicy::Pinned => "pinned",
            };
            if pack.policy.as_str() != expected_policy_str {
                return Err(format!(
                    "pack '{}' policy string mismatch: '{}'",
                    pack.id,
                    pack.policy.as_str()
                ));
            }

            if pack.revisions.is_empty() {
                return Err(format!(
                    "pack '{}' must have at least one revision",
                    pack.id
                ));
            }

            let mut seen_revs = HashSet::new();
            let mut prev_released_at: Option<&str> = None;
            for rev in &pack.revisions {
                if rev.rev.is_empty()
                    || rev.rev != rev.rev.trim()
                    || rev.rev.contains('@')
                    || rev.rev.chars().any(char::is_whitespace)
                {
                    return Err(format!(
                        "pack '{}' has invalid revision tag '{}'",
                        pack.id, rev.rev
                    ));
                }
                if !seen_revs.insert(rev.rev.as_str()) {
                    return Err(format!(
                        "pack '{}' has duplicate revision '{}'",
                        pack.id, rev.rev
                    ));
                }
                if !is_valid_iso8601_date(&rev.released_at) {
                    return Err(format!(
                        "pack '{}' rev '{}' has invalid ISO-8601 released_at '{}'",
                        pack.id, rev.rev, rev.released_at
                    ));
                }
                if let Some(prev) = prev_released_at
                    && prev < rev.released_at.as_str()
                {
                    return Err(format!(
                        "pack '{}' revisions must be ordered newest first ('{}' precedes '{}')",
                        pack.id, prev, rev.released_at
                    ));
                }
                prev_released_at = Some(rev.released_at.as_str());

                if rev.licence.trim().is_empty() {
                    return Err(format!(
                        "pack '{}' rev '{}' must have a non-empty licence",
                        pack.id, rev.rev
                    ));
                }
                if !is_valid_https_url(&rev.attribution_url) {
                    return Err(format!(
                        "pack '{}' rev '{}' attribution_url must be a valid https URL: '{}'",
                        pack.id, rev.rev, rev.attribution_url
                    ));
                }
                if !is_valid_sha256_hex(&rev.pack_sha256) {
                    return Err(format!(
                        "pack '{}' rev '{}' has invalid pack_sha256 '{}'",
                        pack.id, rev.rev, rev.pack_sha256
                    ));
                }

                let file_pairs = validate_source_invariants(&pack.id, rev)?;
                let computed = compute_pack_sha256(&file_pairs);
                if computed != rev.pack_sha256 {
                    return Err(format!(
                        "pack '{}' rev '{}' pack_sha256 '{}' does not match computed digest '{}'",
                        pack.id, rev.rev, rev.pack_sha256, computed
                    ));
                }
                if rev.download_bytes() == 0 {
                    return Err(format!(
                        "pack '{}' rev '{}' must have non-zero download_bytes",
                        pack.id, rev.rev
                    ));
                }
                if rev.unpacked_bytes() == 0 {
                    return Err(format!(
                        "pack '{}' rev '{}' must have non-zero unpacked_bytes",
                        pack.id, rev.rev
                    ));
                }
            }
        }
        Ok(())
    }

    fn validate_source_invariants(
        pack_id: &str,
        rev: &PackRevision,
    ) -> std::result::Result<Vec<(String, String)>, String> {
        use std::collections::HashSet;

        let mut seen_paths = HashSet::new();
        let mut pairs = Vec::new();
        match &rev.source {
            PackSource::Files(files) => {
                if files.is_empty() {
                    return Err(format!(
                        "pack '{pack_id}' rev '{}' Files source must list at least one file",
                        rev.rev
                    ));
                }
                for f in files {
                    let (canonical, _) = crate::local_assets::verify::validate_rel_path(
                        &f.rel_path,
                    )
                    .map_err(|e| {
                        format!(
                            "pack '{pack_id}' rev '{}' invalid rel_path '{}': {e}",
                            rev.rev, f.rel_path
                        )
                    })?;
                    if canonical != f.rel_path {
                        return Err(format!(
                            "pack '{pack_id}' rev '{}' rel_path '{}' is not canonical (expected '{canonical}')",
                            rev.rev, f.rel_path
                        ));
                    }
                    if !seen_paths.insert(f.rel_path.as_str()) {
                        return Err(format!(
                            "pack '{pack_id}' rev '{}' lists duplicate rel_path '{}'",
                            rev.rev, f.rel_path
                        ));
                    }
                    if !is_valid_https_url(&f.url) {
                        return Err(format!(
                            "pack '{pack_id}' rev '{}' file '{}' url must be a valid https URL: '{}'",
                            rev.rev, f.rel_path, f.url
                        ));
                    }
                    if !is_valid_sha256_hex(&f.sha256) {
                        return Err(format!(
                            "pack '{pack_id}' rev '{}' file '{}' has invalid sha256 '{}'",
                            rev.rev, f.rel_path, f.sha256
                        ));
                    }
                    if f.download_bytes == 0 {
                        return Err(format!(
                            "pack '{pack_id}' rev '{}' file '{}' must have non-zero download_bytes",
                            rev.rev, f.rel_path
                        ));
                    }
                    pairs.push((f.rel_path.clone(), f.sha256.clone()));
                }
            }
            source => {
                if source.archives().is_empty() {
                    return Err(format!(
                        "pack '{pack_id}' rev '{}' Archives source must list at least one archive",
                        rev.rev
                    ));
                }
            }
        }
        for PackArchive {
            format: _,
            url,
            sha256,
            download_bytes,
            unpacked_bytes,
            files,
        } in rev.source.archives()
        {
            if !is_valid_https_url(url) {
                return Err(format!(
                    "pack '{pack_id}' rev '{}' archive url must be a valid https URL: '{url}'",
                    rev.rev
                ));
            }
            if !is_valid_sha256_hex(sha256) {
                return Err(format!(
                    "pack '{pack_id}' rev '{}' archive has invalid sha256 '{sha256}'",
                    rev.rev
                ));
            }
            if *download_bytes == 0 {
                return Err(format!(
                    "pack '{pack_id}' rev '{}' archive must have non-zero download_bytes",
                    rev.rev
                ));
            }
            if *unpacked_bytes == 0 {
                return Err(format!(
                    "pack '{pack_id}' rev '{}' archive must have non-zero unpacked_bytes",
                    rev.rev
                ));
            }
            if files.is_empty() {
                return Err(format!(
                    "pack '{pack_id}' rev '{}' archive must list at least one expected file",
                    rev.rev
                ));
            }
            let mut sum_bytes: u64 = 0;
            for f in files {
                let (canonical, _) = crate::local_assets::verify::validate_rel_path(&f.rel_path)
                    .map_err(|e| {
                        format!(
                            "pack '{pack_id}' rev '{}' invalid expected rel_path '{}': {e}",
                            rev.rev, f.rel_path
                        )
                    })?;
                if canonical != f.rel_path {
                    return Err(format!(
                        "pack '{pack_id}' rev '{}' expected rel_path '{}' is not canonical (expected '{canonical}')",
                        rev.rev, f.rel_path
                    ));
                }
                if !seen_paths.insert(f.rel_path.as_str()) {
                    return Err(format!(
                        "pack '{pack_id}' rev '{}' lists duplicate expected rel_path '{}'",
                        rev.rev, f.rel_path
                    ));
                }
                if !is_valid_sha256_hex(&f.sha256) {
                    return Err(format!(
                        "pack '{pack_id}' rev '{}' expected file '{}' has invalid sha256 '{}'",
                        rev.rev, f.rel_path, f.sha256
                    ));
                }
                sum_bytes = sum_bytes.checked_add(f.bytes).ok_or_else(|| {
                    format!(
                        "pack '{pack_id}' rev '{}' expected file byte sum overflows u64",
                        rev.rev
                    )
                })?;
                pairs.push((f.rel_path.clone(), f.sha256.clone()));
            }
            if sum_bytes != *unpacked_bytes {
                return Err(format!(
                    "pack '{pack_id}' rev '{}' unpacked_bytes ({unpacked_bytes}) does not equal sum of expected file bytes ({sum_bytes})",
                    rev.rev
                ));
            }
        }
        Ok(pairs)
    }

    fn is_valid_https_url(url: &str) -> bool {
        let Some(rest) = url.strip_prefix("https://") else {
            return false;
        };
        if rest.is_empty() || url.chars().any(char::is_whitespace) {
            return false;
        }
        let host = rest.split(['/', '?', '#']).next().unwrap_or("");
        !host.is_empty() && !host.starts_with('.') && !host.ends_with('.')
    }

    fn is_valid_iso8601_date(s: &str) -> bool {
        let b = s.as_bytes();
        if b.len() != 10 || b[4] != b'-' || b[7] != b'-' {
            return false;
        }
        let Ok(year) = s[0..4].parse::<u32>() else {
            return false;
        };
        let Ok(month) = s[5..7].parse::<u32>() else {
            return false;
        };
        let Ok(day) = s[8..10].parse::<u32>() else {
            return false;
        };
        if year == 0 || !(1..=12).contains(&month) || day == 0 {
            return false;
        }
        let leap =
            (year.is_multiple_of(4) && !year.is_multiple_of(100)) || year.is_multiple_of(400);
        let max_day = match month {
            1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
            4 | 6 | 9 | 11 => 30,
            2 if leap => 29,
            2 => 28,
            _ => return false,
        };
        day <= max_day
    }

    fn sample_valid_packs() -> Vec<PackDef> {
        let h1 = "1".repeat(64);
        let h2 = "2".repeat(64);
        let h3 = "3".repeat(64);
        let h_arch = "a".repeat(64);
        vec![
            PackDef {
                id: "clip-vit-b32".to_string(),
                name: "CLIP ViT-B/32".to_string(),
                description: "Text and image embeddings".to_string(),
                operators: vec!["model.text.embed".to_string()],
                connections: Vec::new(),
                policy: PackPolicy::Pinned,
                revisions: vec![
                    PackRevision {
                        rev: "2026-02".to_string(),
                        released_at: "2026-02-15".to_string(),
                        source: PackSource::Files(vec![PackFileSpec {
                            rel_path: "model.onnx".to_string(),
                            url: "https://example.invalid/clip/2026-02/model.onnx".to_string(),
                            sha256: h2.clone(),
                            download_bytes: 2_048,
                        }]),
                        pack_sha256: compute_pack_sha256(&[("model.onnx".to_string(), h2)]),
                        licence: "MIT".to_string(),
                        attribution_url: "https://example.invalid/clip".to_string(),
                    },
                    PackRevision {
                        rev: "2026-01".to_string(),
                        released_at: "2026-01-10".to_string(),
                        source: PackSource::Files(vec![PackFileSpec {
                            rel_path: "model.onnx".to_string(),
                            url: "https://example.invalid/clip/2026-01/model.onnx".to_string(),
                            sha256: h1.clone(),
                            download_bytes: 1_024,
                        }]),
                        pack_sha256: compute_pack_sha256(&[("model.onnx".to_string(), h1)]),
                        licence: "MIT".to_string(),
                        attribution_url: "https://example.invalid/clip".to_string(),
                    },
                ],
            },
            PackDef {
                id: "libpostal".to_string(),
                name: "International addresses (libpostal)".to_string(),
                description: "Address parsing and normalisation data tables".to_string(),
                operators: vec!["address.parse".to_string()],
                connections: Vec::new(),
                policy: PackPolicy::Rolling,
                revisions: vec![PackRevision {
                    rev: "2026-01".to_string(),
                    released_at: "2026-01-20".to_string(),
                    source: PackSource::Archive(PackArchive {
                        format: ArchiveFormat::TarGz,
                        url: "https://example.invalid/libpostal/2026-01.tar.gz".to_string(),
                        sha256: h_arch,
                        download_bytes: 1_000,
                        unpacked_bytes: 4_096,
                        files: vec![ExpectedFile {
                            rel_path: "address_parser/model.dat".to_string(),
                            sha256: h3.clone(),
                            bytes: 4_096,
                        }],
                    }),
                    pack_sha256: compute_pack_sha256(&[(
                        "address_parser/model.dat".to_string(),
                        h3,
                    )]),
                    licence: "MIT".to_string(),
                    attribution_url: "https://example.invalid/libpostal".to_string(),
                }],
            },
        ]
    }

    /// Holds each entry of [`PackCatalogue::builtin`] to the invariants, and to naming only
    /// operators that ask for it. The checker itself is exercised by
    /// `catalogue_invariant_checker_accepts_valid_rolling_and_pinned_packs` and
    /// `catalogue_invariant_checker_rejects_each_violation`.
    #[test]
    fn builtin_catalogue_entries_satisfy_invariants() {
        let catalogue = PackCatalogue::builtin();
        assert!(!catalogue.all().is_empty());
        if let Err(err) = validate_catalogue_invariants(catalogue.all()) {
            panic!("built-in pack catalogue violated an invariant: {err}");
        }
        for pack in catalogue.all() {
            for op in &pack.operators {
                let op = crate::operator::resolve(&format!("{op}@1"))
                    .unwrap_or_else(|e| panic!("{}: {e}", pack.id));
                let asked = op
                    .required_packs(&serde_yaml::Value::Null)
                    .unwrap_or_else(|e| panic!("{}: {e}", pack.id));
                assert!(asked.iter().any(|r| r.pack_id == pack.id), "{}", pack.id);
            }
        }
    }

    #[test]
    fn catalogue_invariant_checker_accepts_valid_rolling_and_pinned_packs() {
        let packs = sample_valid_packs();
        validate_catalogue_invariants(&packs).expect("sample catalogue must pass every invariant");

        // A pack in one archive reads the same whether or not it is written as a list.
        let mut listed = packs.clone();
        let source = &mut listed[1].revisions[0].source;
        *source = PackSource::Archives(source.archives().to_vec());
        validate_catalogue_invariants(&listed).expect("a list of one archive must pass");
        assert_eq!(listed[1].revisions[0].source.file_count(), 1);

        // Verify JSON round-trip preserves policy values ("pinned" / "rolling") and invariants.
        let json = serde_json::to_string(&packs).expect("serialise catalogue");
        let parsed: Vec<PackDef> = serde_json::from_str(&json).expect("deserialise catalogue");
        assert_eq!(parsed[0].policy, PackPolicy::Pinned);
        assert_eq!(parsed[0].policy.as_str(), "pinned");
        assert_eq!(parsed[1].policy, PackPolicy::Rolling);
        assert_eq!(parsed[1].policy.as_str(), "rolling");
        validate_catalogue_invariants(&parsed).expect("round-tripped catalogue must pass");
    }

    #[test]
    fn catalogue_invariant_checker_rejects_each_violation() {
        // Duplicate pack id.
        let mut dup_id = sample_valid_packs();
        dup_id[1].id = dup_id[0].id.clone();
        assert!(
            validate_catalogue_invariants(&dup_id)
                .unwrap_err()
                .contains("duplicate pack id")
        );

        // Invalid pack id slug.
        let mut bad_id = sample_valid_packs();
        bad_id[0].id = "../escape".to_string();
        assert!(
            validate_catalogue_invariants(&bad_id)
                .unwrap_err()
                .contains("invalid pack id")
        );

        // Empty name, description, operators, or duplicate operator.
        let mut empty_name = sample_valid_packs();
        empty_name[0].name = "   ".to_string();
        assert!(
            validate_catalogue_invariants(&empty_name)
                .unwrap_err()
                .contains("non-empty trimmed name")
        );

        let mut empty_desc = sample_valid_packs();
        empty_desc[0].description.clear();
        assert!(
            validate_catalogue_invariants(&empty_desc)
                .unwrap_err()
                .contains("non-empty description")
        );

        let mut empty_ops = sample_valid_packs();
        empty_ops[0].operators.clear();
        assert!(
            validate_catalogue_invariants(&empty_ops)
                .unwrap_err()
                .contains("at least one consuming operator")
        );

        let mut dup_ops = sample_valid_packs();
        dup_ops[0].operators.push("model.text.embed".to_string());
        assert!(
            validate_catalogue_invariants(&dup_ops)
                .unwrap_err()
                .contains("duplicate operator")
        );

        // Empty revisions, duplicate revision tag, invalid revision tag containing '@'.
        let mut no_revs = sample_valid_packs();
        no_revs[0].revisions.clear();
        assert!(
            validate_catalogue_invariants(&no_revs)
                .unwrap_err()
                .contains("at least one revision")
        );

        let mut dup_rev = sample_valid_packs();
        dup_rev[0].revisions[1].rev = dup_rev[0].revisions[0].rev.clone();
        assert!(
            validate_catalogue_invariants(&dup_rev)
                .unwrap_err()
                .contains("duplicate revision")
        );

        let mut at_rev = sample_valid_packs();
        at_rev[0].revisions[0].rev = "2026@02".to_string();
        assert!(
            validate_catalogue_invariants(&at_rev)
                .unwrap_err()
                .contains("invalid revision tag")
        );

        // Out-of-order revisions (older before newer) and malformed released_at.
        let mut reversed = sample_valid_packs();
        reversed[0].revisions.reverse();
        assert!(
            validate_catalogue_invariants(&reversed)
                .unwrap_err()
                .contains("ordered newest first")
        );

        let mut bad_date = sample_valid_packs();
        bad_date[0].revisions[0].released_at = "2026-02-30".to_string();
        assert!(
            validate_catalogue_invariants(&bad_date)
                .unwrap_err()
                .contains("invalid ISO-8601 released_at")
        );

        // Empty licence and non-HTTPS attribution URL.
        let mut empty_lic = sample_valid_packs();
        empty_lic[0].revisions[0].licence = " ".to_string();
        assert!(
            validate_catalogue_invariants(&empty_lic)
                .unwrap_err()
                .contains("non-empty licence")
        );

        let mut http_attr = sample_valid_packs();
        http_attr[0].revisions[0].attribution_url = "http://example.invalid/clip".to_string();
        assert!(
            validate_catalogue_invariants(&http_attr)
                .unwrap_err()
                .contains("attribution_url must be a valid https URL")
        );

        // Bad pack_sha256 format and mismatched pack_sha256 against files.
        let mut bad_sha = sample_valid_packs();
        bad_sha[0].revisions[0].pack_sha256 = "not-hex".to_string();
        assert!(
            validate_catalogue_invariants(&bad_sha)
                .unwrap_err()
                .contains("invalid pack_sha256")
        );

        let mut wrong_sha = sample_valid_packs();
        wrong_sha[0].revisions[0].pack_sha256 = "f".repeat(64);
        assert!(
            validate_catalogue_invariants(&wrong_sha)
                .unwrap_err()
                .contains("does not match computed digest")
        );

        // Non-HTTPS file URL, non-canonical rel_path, and zero download_bytes.
        let mut http_file = sample_valid_packs();
        if let PackSource::Files(ref mut files) = http_file[0].revisions[0].source {
            files[0].url = "http://example.invalid/model.onnx".to_string();
        }
        assert!(
            validate_catalogue_invariants(&http_file)
                .unwrap_err()
                .contains("valid https URL")
        );

        let mut traversal_path = sample_valid_packs();
        if let PackSource::Files(ref mut files) = traversal_path[0].revisions[0].source {
            files[0].rel_path = "../model.onnx".to_string();
        }
        assert!(
            validate_catalogue_invariants(&traversal_path)
                .unwrap_err()
                .contains("invalid rel_path")
        );

        let mut non_canonical_path = sample_valid_packs();
        if let PackSource::Files(ref mut files) = non_canonical_path[0].revisions[0].source {
            files[0].rel_path = "./model.onnx".to_string();
        }
        assert!(
            validate_catalogue_invariants(&non_canonical_path)
                .unwrap_err()
                .contains("is not canonical")
        );

        let mut zero_bytes = sample_valid_packs();
        if let PackSource::Files(ref mut files) = zero_bytes[0].revisions[0].source {
            files[0].download_bytes = 0;
        }
        assert!(
            validate_catalogue_invariants(&zero_bytes)
                .unwrap_err()
                .contains("non-zero download_bytes")
        );

        // Archive invariants: bad archive sha256, non-HTTPS archive URL, and unpacked_bytes mismatch.
        let mut bad_arch_sha = sample_valid_packs();
        if let PackSource::Archive(archive) = &mut bad_arch_sha[1].revisions[0].source {
            archive.sha256 = "ABCDEF".to_string();
        }
        assert!(
            validate_catalogue_invariants(&bad_arch_sha)
                .unwrap_err()
                .contains("archive has invalid sha256")
        );

        let mut http_arch = sample_valid_packs();
        if let PackSource::Archive(archive) = &mut http_arch[1].revisions[0].source {
            archive.url = "https://".to_string();
        }
        assert!(
            validate_catalogue_invariants(&http_arch)
                .unwrap_err()
                .contains("archive url must be a valid https URL")
        );

        let mut bad_unpacked = sample_valid_packs();
        if let PackSource::Archive(archive) = &mut bad_unpacked[1].revisions[0].source {
            archive.unpacked_bytes = 9_999;
        }
        assert!(
            validate_catalogue_invariants(&bad_unpacked)
                .unwrap_err()
                .contains("does not equal sum of expected file bytes")
        );

        // Several archives: at least one, and no path in two of them.
        let mut no_archives = sample_valid_packs();
        no_archives[1].revisions[0].source = PackSource::Archives(Vec::new());
        assert!(
            validate_catalogue_invariants(&no_archives)
                .unwrap_err()
                .contains("at least one archive")
        );
        let mut same_path = sample_valid_packs();
        let one = same_path[1].revisions[0].source.archives()[0].clone();
        same_path[1].revisions[0].source = PackSource::Archives(vec![one.clone(), one]);
        assert!(
            validate_catalogue_invariants(&same_path)
                .unwrap_err()
                .contains("duplicate expected rel_path")
        );
    }
}
