//! Machine-level local downloaded assets: compiled-in pack catalogue, atomic store,
//! verified downloader, safe archive extraction, and integrity checks.
//!
//! Kept decoupled from `clap` types so library builds and future in-process callers can
//! inspect the catalogue and asset store without pulling in the CLI parser.

pub(crate) mod catalogue;
pub(crate) mod download;
pub(crate) mod inspect;
pub(crate) mod run_plan;
pub(crate) mod store;
pub(crate) mod verify;

#[allow(unused_imports)]
pub(crate) use crate::manifest::PackPin;
#[allow(unused_imports)]
pub(crate) use catalogue::{
    ASSETS_CATALOGUE_ENV, ArchiveFormat, ExpectedFile, PackCatalogue, PackDef, PackFileSpec,
    PackPolicy, PackRevision, PackSource, compute_pack_sha256, is_valid_sha256_hex,
};
#[allow(unused_imports)]
pub(crate) use download::{DownloadEvent, error_code, pull_pack};
#[allow(unused_imports)]
pub(crate) use inspect::{
    CachedDatasetsSummary, ClearCategory, ClearReport, InstalledRevisionInspect,
    OperatorPackStatus, OperatorPackSummary, PackInspectReport, PackRevisionInfo, ProtocolPinState,
    ProtocolPinStatus, RemoveReport, RuntimeArtefactItem, RuntimeArtefactsSummary, StorageSummary,
    VerifyReport, VerifyRevisionResult, clear_category, format_bytes, inspect_pack,
    inspect_storage, packs_with_updates, parse_pack_spec, remove_pack, verify_packs,
};
#[allow(unused_imports)]
pub(crate) use store::{
    ASSETS_DIR_ENV, AssetIndex, AssetStore, IndexedRevision, InstalledRevision, InstalledVia,
    PackIndexEntry,
};
#[allow(unused_imports)]
pub(crate) use verify::{PACK_DATA_DIR, PACK_MANIFEST_FILENAME, PackManifest, PackManifestFile};
