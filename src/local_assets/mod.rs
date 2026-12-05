//! Machine-level local downloaded assets (compiled-in pack catalogue and shared types).
//!
//! Kept decoupled from `clap` types so library builds and future in-process callers can
//! inspect the catalogue without pulling in the CLI parser.

pub(crate) mod catalogue;

#[allow(unused_imports)]
pub(crate) use crate::manifest::PackPin;
#[allow(unused_imports)]
pub(crate) use catalogue::{
    ArchiveFormat, ExpectedFile, PackCatalogue, PackDef, PackFileSpec, PackPolicy, PackRevision,
    PackSource, compute_pack_sha256, is_valid_sha256_hex,
};
