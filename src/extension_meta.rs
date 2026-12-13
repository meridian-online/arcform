//! Pure, read-only metadata for DuckDB extensions admitted by `arcform`.
//!
//! This module carries no execution, network, or DuckDB CLI dependencies so it can be
//! re-exported on [`crate::spec`] for sibling tools (such as desktop previews) without
//! duplicating Query.Farm's pinned key fingerprints or the vetted extension allowlist.

use std::sync::OnceLock;

/// The vetted third-party extensions a Protocol may declare or install, compiled into the
/// binary from `src/vetted_extensions.json`.
const VETTED_EXTENSIONS_JSON: &str = include_str!("vetted_extensions.json");

/// The repository alias `arc` admits for Query.Farm's extension repository.
pub(crate) const QUERY_FARM_ALIAS: &str = "query_farm";

/// The URL prefix of Query.Farm's extension repository.
pub const QUERY_FARM_PREFIX: &str = "https://duckdb-extensions.query.farm";

/// Query.Farm's two RSA public keys (SPKI base64, from
/// `https://duckdb-extensions.query.farm/.well-known/duckdb-extension-repo.json`).
/// Both must be pinned with `USING PUBLIC KEY` whenever `query_farm` is registered.
pub(crate) const QUERY_FARM_PUBLIC_KEYS: [&str; 2] = [
    "MIIBIjANBgkqhkiG9w0BAQEFAAOCAQ8AMIIBCgKCAQEAwDrhV7fERQExCTYqwcpyAGEVUeWZFGuC0x4+oZquZvd0u0Y+1jNedBSAk3j8zAiwDLpab3qpB8+XHXA4Xe/MJSOop97G1u5zlwUHz3N1upkl7mRbLF9fwzc+aPTprpnI9EoQAdHXrMWRFEGeStTR/GFsc2E2uwN47KkQuU8ZVQIFrQfo8XZjam/PW4lWFkBDCeEfmBOXmx58u9/xzOMHQElJua3gbyfXqm+BDQmQ6tmo+CU0B+l19Yt9aJx5rlDT7h4ymBdx6bczEx8dOfLswI+g9G+igjdCNmNimfvajJF39soN6s+t8Q7Ai/zV7In2F0hiP+JY9yZ76DmW79mKRwIDAQAB",
    "MIIBIjANBgkqhkiG9w0BAQEFAAOCAQ8AMIIBCgKCAQEAmWRL7Nbf52fA+tthCdnEvkg3tZ3rbiGYbPp76W+sf+ys+hlIEaHKzs9Hu7l+OlDcmFQdtooFEmX836BV4cedEOQ0Y/8TuXOaGuDkpJiBfErQUn2M61kjDXw4nBXZqKeJwWK3remBUsSWdrgj3Dx654yQTzz/FthThtQWhAQ/izmkqPu4YgA58R9G0IFR7/n6UAWaIBmnvjH55fw43jOOUQtN/JsiI4Gs8pT6xUU0TzBnXB2+0AeR9jYZpnw6yFcrT+9RuDHMLAjcSXfCI+ftvCYZnZDqL9c719o58vBp6WsE/FKhxaZVjjxno1bdtEJYlKOLEtTmr3bfh5/QXrVfiQIDAQAB",
];

/// SHA-256 fingerprints (`sha256:<hex>`) of Query.Farm's pinned RSA signing keys, matching
/// the `key_fingerprints` reported by DuckDB's `duckdb_extension_repositories()`.
pub const QUERY_FARM_KEY_FINGERPRINTS: &[&str] = &[
    "sha256:b293ba6145db8f51f301618f59a720cb8c0c21e7efc6119aab43ea5c708947b5",
    "sha256:6959de1c16b783b14d4c904f69361811f737017d79ea7078729a74ec2f7f7753",
];

/// The extension repository a DuckDB extension installs from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ExtensionSource {
    /// DuckDB's official core extension repository (`FROM core`).
    Core,
    /// DuckDB's community extension registry (`FROM community`).
    Community,
    /// Query.Farm's extension repository (`FROM query_farm`), verified against pinned keys.
    QueryFarm,
}

impl ExtensionSource {
    /// The repository alias written in SQL (`core`, `community`, or `query_farm`).
    pub(crate) fn alias(self) -> &'static str {
        match self {
            ExtensionSource::Core => "core",
            ExtensionSource::Community => "community",
            ExtensionSource::QueryFarm => QUERY_FARM_ALIAS,
        }
    }

    /// The repository named in prose messages.
    pub(crate) fn description(self) -> &'static str {
        match self {
            ExtensionSource::Core => "DuckDB's core repository",
            ExtensionSource::Community => "the community registry",
            ExtensionSource::QueryFarm => "Query.Farm's repository",
        }
    }
}

/// Read-only metadata for one vetted third-party DuckDB extension.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VettedExtensionInfo {
    /// Plain lowercase extension name (for example `"webbed"` or `"textplot"`).
    pub name: &'static str,
    /// The repository this extension installs from (`Community` or `QueryFarm`).
    pub source: ExtensionSource,
    /// The DuckDB versions this extension's build was probed and proven on (for example `"v2.0.1"`).
    pub duckdb_versions: &'static [&'static str],
}

#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
enum VettedSourceRaw {
    Community,
    QueryFarm,
}

#[derive(Debug, serde::Deserialize)]
struct VettedExtensionRaw {
    name: String,
    source: VettedSourceRaw,
    duckdb_versions: Vec<String>,
}

#[derive(Debug, serde::Deserialize)]
struct VettedListRaw {
    extensions: Vec<VettedExtensionRaw>,
}

/// The vetted third-party DuckDB extensions `arc` admits, loaded once from the list
/// compiled into the binary.
pub fn vetted_extensions() -> &'static [VettedExtensionInfo] {
    static LIST: OnceLock<Vec<VettedExtensionInfo>> = OnceLock::new();
    LIST.get_or_init(|| {
        let raw: VettedListRaw = serde_json::from_str(VETTED_EXTENSIONS_JSON)
            .expect("src/vetted_extensions.json is a valid vetted list");
        raw.extensions
            .into_iter()
            .map(|entry| {
                let name: &'static str = Box::leak(entry.name.into_boxed_str());
                let source = match entry.source {
                    VettedSourceRaw::Community => ExtensionSource::Community,
                    VettedSourceRaw::QueryFarm => ExtensionSource::QueryFarm,
                };
                let versions: Vec<&'static str> = entry
                    .duckdb_versions
                    .into_iter()
                    .map(|v| -> &'static str { Box::leak(v.into_boxed_str()) })
                    .collect();
                let duckdb_versions: &'static [&'static str] =
                    Box::leak(versions.into_boxed_slice());
                VettedExtensionInfo {
                    name,
                    source,
                    duckdb_versions,
                }
            })
            .collect()
    })
}

/// Look up a vetted third-party extension by name.
pub(crate) fn vetted_entry(name: &str) -> Option<&'static VettedExtensionInfo> {
    vetted_extensions().iter().find(|entry| entry.name == name)
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::Engine as _;
    use sha2::{Digest, Sha256};

    #[test]
    fn query_farm_key_fingerprints_match_pinned_public_keys() {
        assert_eq!(
            QUERY_FARM_PUBLIC_KEYS.len(),
            QUERY_FARM_KEY_FINGERPRINTS.len()
        );
        for (key, expected) in QUERY_FARM_PUBLIC_KEYS
            .iter()
            .zip(QUERY_FARM_KEY_FINGERPRINTS.iter())
        {
            let der = base64::engine::general_purpose::STANDARD
                .decode(key)
                .expect("pinned Query.Farm public key is valid base64");
            let digest = Sha256::digest(&der);
            let mut hex = String::with_capacity(64);
            for byte in digest {
                hex.push_str(&format!("{byte:02x}"));
            }
            assert_eq!(format!("sha256:{hex}"), *expected);
        }
    }

    #[test]
    fn vetted_extensions_exposes_community_and_query_farm_entries() {
        let list = vetted_extensions();
        assert!(!list.is_empty());
        assert!(list.iter().all(|e| e.source != ExtensionSource::Core));
        assert!(list.iter().all(|e| !e.duckdb_versions.is_empty()));

        let webbed = vetted_entry("webbed").expect("webbed is vetted");
        assert_eq!(webbed.source, ExtensionSource::Community);
        let textplot = vetted_entry("textplot").expect("textplot is vetted");
        assert_eq!(textplot.source, ExtensionSource::QueryFarm);
        assert!(vetted_entry("anofox_forecast").is_none());
    }

    #[test]
    fn extension_source_aliases_and_descriptions() {
        assert_eq!(ExtensionSource::Core.alias(), "core");
        assert_eq!(
            ExtensionSource::Core.description(),
            "DuckDB's core repository"
        );
        assert_eq!(ExtensionSource::Community.alias(), "community");
        assert_eq!(
            ExtensionSource::Community.description(),
            "the community registry"
        );
        assert_eq!(ExtensionSource::QueryFarm.alias(), "query_farm");
        assert_eq!(
            ExtensionSource::QueryFarm.description(),
            "Query.Farm's repository"
        );
    }
}
