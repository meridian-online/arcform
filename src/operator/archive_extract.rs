//! archive_extract (ingress) — pull named / pattern-matched members out of a `.zip`
//! into `dest` as first-class produced assets. The extraction half of the N-CEN
//! pull: each quarter's `ncen_YYYYqN.zip` yields REGISTRANT.tsv and
//! FUND_REPORTED_INFO.tsv (the CIK↔LEI / SERIES_ID↔LEI carriers).
//!
//! Three properties `command: unzip` doesn't give cleanly:
//!   • zip-slip guard — a member named `../…` or an absolute path is rejected, so a
//!     hostile archive can't write outside `dest`.
//!   • atomic per-file write — each member lands via a sibling `.part` + rename, so a
//!     killed run never leaves a half-written TSV that looks complete.
//!   • case-preserving on disk, case-folded in the graph — the file keeps its real
//!     name (`REGISTRANT.tsv`, referenced verbatim by downstream SQL) while the
//!     AssetGraph node name is lowercased, matching every other operator.
//!
//! zip dep: default-features OFF + `deflate-flate2` ONLY. The N-CEN zips are DEFLATE-
//! compressed, and plain `deflate` is a zip base meta-feature with no inflate backend
//! (→ runtime failure); `deflate-flate2` wires flate2 (already an arcform dep).
//! Dropping defaults avoids pulling the bzip2/zstd/aes C backends.

use std::path::{Path, PathBuf};

use serde::Deserialize;
use serde_yaml::Value;

use crate::engine::StepOutput;
use crate::error::{Error, Result};

use super::{OpAssets, OpContext, Operator, archive_stream, fetch_failed};

pub(super) struct ArchiveExtract;

#[derive(Deserialize)]
#[cfg_attr(test, derive(Debug))]
#[serde(deny_unknown_fields)]
pub(super) struct ArchiveExtractConfig {
    /// Source archive, relative to the manifest dir (a `reads` asset).
    archive: String,
    /// Explicit member names to extract (exact match on the zip-internal name).
    #[serde(default)]
    members: Vec<String>,
    /// Regex tested (unanchored) against each member name; matches are extracted.
    #[serde(default)]
    pattern: Option<String>,
    /// Destination directory, relative to the manifest dir. Members are written under
    /// it preserving their real-case relative path.
    dest: String,
    /// Optional JSON file path, relative to the manifest dir, recording each extracted
    /// member's zip-recorded date as `[{"member": "<name>", "date": "YYYY-MM-DD"}]`.
    #[serde(default)]
    dates: Option<String>,
    /// Whether to delete the files under `dest` the archive does not hold, once every
    /// selected member is extracted.
    #[serde(default)]
    remove_stale: bool,
}

impl ArchiveExtractConfig {
    pub(super) fn parse(with: &Value) -> Result<Self> {
        let cfg: Self = serde_yaml::from_value(with.clone()).map_err(|e| {
            Error::ManifestValidation(format!("archive_extract: invalid `with:` config: {}", e))
        })?;
        if cfg.members.is_empty() && cfg.pattern.is_none() {
            return Err(Error::ManifestValidation(
                "archive_extract: specify at least one of `members` or `pattern`".to_string(),
            ));
        }
        if let Some(dates) = &cfg.dates
            && (dates.trim().is_empty() || dates.ends_with('/') || dates.ends_with('\\'))
        {
            return Err(Error::ManifestValidation(
                "archive_extract: `dates` must be a non-empty file path".to_string(),
            ));
        }
        Ok(cfg)
    }

    /// Compile `pattern` (if any), mapping a bad regex to a load-time validation error.
    fn compiled_pattern(&self) -> Result<Option<regex::Regex>> {
        match &self.pattern {
            None => Ok(None),
            Some(p) => regex::Regex::new(p).map(Some).map_err(|e| {
                Error::ManifestValidation(format!(
                    "archive_extract: invalid `pattern` regex '{}': {}",
                    p, e
                ))
            }),
        }
    }
    /// What `run` extracts, from where to where, resolved against the Protocol's
    /// directory.
    pub(super) fn extraction(&self, dir: &Path) -> Result<Extraction> {
        Ok(Extraction {
            archive: dir.join(&self.archive),
            dest: dir.join(&self.dest),
            members: self.members.clone(),
            pattern: self.compiled_pattern()?,
            dates: self.dates.as_deref().map(|d| dir.join(d)),
            remove_stale: self.remove_stale,
        })
    }
}

/// What an `archive_extract` step extracts with [`extract_members`], and whether it then
/// clears `dest` with [`remove_stale_files`].
pub(super) struct Extraction {
    pub(super) archive: PathBuf,
    pub(super) dest: PathBuf,
    pub(super) members: Vec<String>,
    pub(super) pattern: Option<regex::Regex>,
    pub(super) dates: Option<PathBuf>,
    pub(super) remove_stale: bool,
}

/// Whether a zip member is selected: an exact name in `members`, or a `pattern` hit.
pub(super) fn member_selected(
    name: &str,
    members: &[String],
    pattern: Option<&regex::Regex>,
) -> bool {
    members.iter().any(|m| m == name) || pattern.map(|re| re.is_match(name)).unwrap_or(false)
}

/// Resolve a zip member name to a SAFE relative path (case preserved). Returns `None`
/// for a zip-slip attempt — an absolute path, a Windows drive, or any `..` component —
/// so nothing can be written outside `dest`.
pub(super) fn safe_relative(name: &str) -> Option<PathBuf> {
    if name.starts_with('/') || name.starts_with('\\') {
        return None;
    }
    let b = name.as_bytes();
    if b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':' {
        return None; // Windows drive-absolute (C:\…)
    }
    let mut rel = PathBuf::new();
    for comp in name.split(['/', '\\']) {
        match comp {
            "" | "." => continue,
            ".." => return None,
            c => rel.push(c),
        }
    }
    if rel.as_os_str().is_empty() {
        return None;
    }
    Some(rel)
}

/// One row written into the `dates` JSON file: the zip member's name and the local
/// date (`YYYY-MM-DD`, no time zone) its central-directory entry records.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub(super) struct ExtractedMemberDate {
    pub(super) member: String,
    pub(super) date: String,
}

/// IEEE 802.3 CRC-32, used to verify Info-ZIP Unicode Path (`0x7075`) extra fields
/// when scanning central directory entries directly.
fn ieee_crc32(bytes: &[u8]) -> u32 {
    let mut crc = 0xffff_ffffu32;
    for &b in bytes {
        crc ^= b as u32;
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xedb8_8320 & mask);
        }
    }
    !crc
}

/// Decode a CP437 byte sequence (used for a zip central-directory name that is not
/// valid UTF-8 and has no CRC-matching Unicode Path extra field, whatever the UTF-8
/// flag says).
fn decode_cp437(bytes: &[u8]) -> String {
    #[rustfmt::skip]
    const UPPER: [char; 128] = [
        'Ç', 'ü', 'é', 'â', 'ä', 'à', 'å', 'ç', 'ê', 'ë', 'è', 'ï', 'î', 'ì', 'Ä', 'Å',
        'É', 'æ', 'Æ', 'ô', 'ö', 'ò', 'û', 'ù', 'ÿ', 'Ö', 'Ü', '¢', '£', '¥', '₧', 'ƒ',
        'á', 'í', 'ó', 'ú', 'ñ', 'Ñ', 'ª', 'º', '¿', '⌐', '¬', '½', '¼', '¡', '«', '»',
        '░', '▒', '▓', '│', '┤', '╡', '╢', '╖', '╕', '╣', '║', '╗', '╝', '╜', '╛', '┐',
        '└', '┴', '┬', '├', '─', '┼', '╞', '╟', '╚', '╔', '╩', '╦', '╠', '═', '╬', '╧',
        '╨', '╤', '╥', '╙', '╘', '╒', '╓', '╫', '╪', '┘', '┌', '█', '▄', '▌', '▐', '▀',
        'α', 'ß', 'Γ', 'π', 'Σ', 'σ', 'µ', 'τ', 'Φ', 'Θ', 'Ω', 'δ', '∞', 'φ', 'ε', '∩',
        '≡', '±', '≥', '≤', '⌠', '⌡', '÷', '≈', '°', '∙', '·', '√', 'ⁿ', '²', '■', '\u{00a0}',
    ];
    bytes
        .iter()
        .map(|&b| {
            if b < 0x80 {
                b as char
            } else {
                UPPER[(b - 0x80) as usize]
            }
        })
        .collect()
}

/// Look up an Info-ZIP Unicode Path extra field (`0x7075`) matching `name_raw`'s CRC-32.
fn unicode_path_from_extra(extra: &[u8], name_raw: &[u8]) -> Option<String> {
    let mut pos = 0;
    while pos + 4 <= extra.len() {
        let id = u16::from_le_bytes([extra[pos], extra[pos + 1]]);
        let len = u16::from_le_bytes([extra[pos + 2], extra[pos + 3]]) as usize;
        pos += 4;
        if pos + len > extra.len() {
            break;
        }
        let data = &extra[pos..pos + len];
        pos += len;
        if id == 0x7075 && data.len() >= 5 && data[0] == 1 {
            let expected_crc = u32::from_le_bytes([data[1], data[2], data[3], data[4]]);
            if expected_crc == ieee_crc32(name_raw)
                && let Ok(s) = std::str::from_utf8(&data[5..])
            {
                return Some(s.to_string());
            }
        }
    }
    None
}

/// Walk the zip's central directory from `cd_start` and return every non-directory
/// entry's name in archive order, preserving duplicates.
///
/// `zip::ZipArchive` indexes entries into a map keyed by name, silently collapsing
/// duplicate central-directory entries to the last one. Scanning the central directory
/// records directly lets `archive_extract` detect and refuse a selected member that
/// appears more than once before extracting or writing anything.
fn read_central_directory_file_names<R: std::io::Read + std::io::Seek>(
    reader: &mut R,
    cd_start: u64,
) -> Result<Vec<String>> {
    use std::io::SeekFrom;
    const CD_MAGIC: [u8; 4] = [0x50, 0x4b, 0x01, 0x02];

    reader
        .seek(SeekFrom::Start(cd_start))
        .map_err(|e| fetch_failed(format!("archive_extract: seek central directory: {}", e)))?;

    let mut names = Vec::new();
    let mut sig = [0u8; 4];
    loop {
        if let Err(e) = reader.read_exact(&mut sig) {
            if e.kind() == std::io::ErrorKind::UnexpectedEof {
                break;
            }
            return Err(fetch_failed(format!(
                "archive_extract: read central directory: {}",
                e
            )));
        }
        if sig != CD_MAGIC {
            break;
        }
        let mut rest = [0u8; 42];
        reader
            .read_exact(&mut rest)
            .map_err(|e| fetch_failed(format!("archive_extract: read central header: {}", e)))?;
        // Offsets relative to the 46-byte header, shifted by 4 bytes for `sig`.
        let name_len = u16::from_le_bytes([rest[24], rest[25]]) as usize;
        let extra_len = u16::from_le_bytes([rest[26], rest[27]]) as usize;
        let comment_len = u16::from_le_bytes([rest[28], rest[29]]) as usize;

        let mut name_raw = vec![0u8; name_len];
        reader.read_exact(&mut name_raw).map_err(|e| {
            fetch_failed(format!("archive_extract: read central header name: {}", e))
        })?;
        let mut extra_raw = vec![0u8; extra_len];
        reader.read_exact(&mut extra_raw).map_err(|e| {
            fetch_failed(format!("archive_extract: read central header extra: {}", e))
        })?;
        if comment_len > 0 {
            reader
                .seek(SeekFrom::Current(comment_len as i64))
                .map_err(|e| {
                    fetch_failed(format!(
                        "archive_extract: skip central header comment: {}",
                        e
                    ))
                })?;
        }

        // Decode the name the way `zip::ZipFile::name` does, so this count and the
        // extraction pass below select the same members: a CRC-matching Info-ZIP Unicode
        // Path field wins, then the raw name when it is valid UTF-8 (whatever the
        // UTF-8 flag says), then CP437.
        let name = unicode_path_from_extra(&extra_raw, &name_raw).unwrap_or_else(|| {
            match std::str::from_utf8(&name_raw) {
                Ok(utf8) => utf8.to_string(),
                Err(_) => decode_cp437(&name_raw),
            }
        });
        if name.ends_with('/') || name.ends_with('\\') {
            continue;
        }
        names.push(name);
    }
    Ok(names)
}

/// Validate the zip in `reader` and return the name of every file it holds, duplicates
/// included, with the reader to use again.
fn archive_file_names<R: std::io::Read + std::io::Seek>(reader: R) -> Result<(Vec<String>, R)> {
    let archive = zip::ZipArchive::new(reader)
        .map_err(|e| fetch_failed(format!("archive_extract: open zip: {}", e)))?;
    let cd_start = archive.central_directory_start();
    let mut reader = archive.into_inner();
    let names = read_central_directory_file_names(&mut reader, cd_start)?;
    Ok((names, reader))
}

/// Refuse a `remove_stale` step that could delete something other than an earlier
/// extraction: `dest` must resolve, symbolic links followed, to a directory below the
/// Protocol's own that holds neither the archive, the database nor arc's run records.
/// Called before anything is written.
fn check_dest_can_be_cleared(plan: &Extraction, ctx: &OpContext) -> Result<()> {
    let refuse = |why: String| {
        fetch_failed(format!(
            "archive_extract: `remove_stale` cannot clear `dest` {}: {}",
            plan.dest.display(),
            why
        ))
    };
    let root = std::fs::canonicalize(ctx.dir)
        .map_err(|e| refuse(format!("resolve the protocol directory: {}", e)))?;
    let dest = crate::subflow::canonicalize_inside(&root, &plan.dest)
        .map_err(|e| refuse(e.to_string()))?;
    if dest == root {
        return Err(refuse("it is the protocol directory".to_string()));
    }
    let resolve = |p: &Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    let records = resolve(&root.join("build").join(".arcform"));
    if records.starts_with(&dest) || dest.starts_with(&records) {
        return Err(refuse("arc keeps its run records there".to_string()));
    }
    for (what, path) in [("archive", &*plan.archive), ("database", ctx.db_path)] {
        if resolve(path).starts_with(&dest) {
            return Err(refuse(format!("it holds the {} {}", what, path.display())));
        }
    }
    if dest.is_dir()
        && let Some(own) = crate::protocol_files::ProtectedTargets::scan(ctx.dir).check_dir(&dest)
    {
        return Err(Error::ManifestValidation(format!(
            "archive_extract: `remove_stale` cannot clear `dest` {}: it holds a Protocol's {own}, \
             and the step does not remove a spec or a version log",
            plan.dest.display()
        )));
    }
    Ok(())
}

/// Delete every file under `dest` that is neither a file the archive holds (`held`, its
/// member names) nor `dates`, and each subdirectory that leaves empty. Returns how many
/// files went. A symbolic link is neither followed nor deleted: extraction never makes one.
fn remove_stale_files(dest: &Path, held: &[String], dates: Option<&Path>) -> Result<usize> {
    let root = std::fs::canonicalize(dest).map_err(|e| {
        fetch_failed(format!(
            "archive_extract: resolve {}: {}",
            dest.display(),
            e
        ))
    })?;
    // A case-insensitive filesystem can keep an earlier spelling of a member's name when
    // the new one is renamed over it, so each file is kept under the name on disk too.
    let mut keep = std::collections::BTreeSet::new();
    let paths = held
        .iter()
        .filter_map(|name| safe_relative(name))
        .map(|rel| root.join(rel))
        .chain(dates.map(Path::to_path_buf));
    for path in paths {
        if let Ok(on_disk) = std::fs::canonicalize(&path) {
            keep.insert(on_disk);
        }
        keep.insert(path);
    }
    remove_files_except(&root, &keep)
}

/// The walk behind [`remove_stale_files`], over one directory.
fn remove_files_except(dir: &Path, keep: &std::collections::BTreeSet<PathBuf>) -> Result<usize> {
    let failed = |what: &str, path: &Path, e: std::io::Error| {
        fetch_failed(format!(
            "archive_extract: {} {}: {}",
            what,
            path.display(),
            e
        ))
    };
    let entries = std::fs::read_dir(dir)
        .and_then(|entries| entries.collect::<std::io::Result<Vec<_>>>())
        .map_err(|e| failed("list", dir, e))?;
    let mut removed = 0;
    for entry in entries {
        let path = entry.path();
        let kind = entry.file_type().map_err(|e| failed("read", &path, e))?;
        if kind.is_dir() {
            let below = remove_files_except(&path, keep)?;
            let emptied = below > 0
                && std::fs::read_dir(&path)
                    .map_err(|e| failed("list", &path, e))?
                    .next()
                    .is_none();
            if emptied {
                std::fs::remove_dir(&path).map_err(|e| failed("remove", &path, e))?;
            }
            removed += below;
        } else if kind.is_file() && !keep.contains(&path) {
            std::fs::remove_file(&path).map_err(|e| failed("remove", &path, e))?;
            removed += 1;
        }
    }
    Ok(removed)
}

/// Begin putting one extracted member on disk, before it is renamed into place.
/// [`finish_member_sync`] completes the work for every member at once.
///
/// `File::sync_all` is a full flush of the drive's own cache on macOS (`F_FULLFSYNC`),
/// at about 4 ms a file, which took hours over a million members. A plain `fsync` there
/// hands the file to the drive without that flush. Linux needs nothing for each file,
/// because `syncfs` waits for them all at the end. Elsewhere each file is synced in full.
///
/// Best-effort, as some filesystems refuse to sync.
fn start_member_sync(file: &std::fs::File) {
    #[cfg(target_os = "macos")]
    {
        use std::os::fd::AsRawFd;
        // SAFETY: `file` is open for the whole call.
        let _ = unsafe { libc::fsync(file.as_raw_fd()) };
    }
    #[cfg(target_os = "linux")]
    let _ = file;
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    let _ = file.sync_all();
}

/// Put every extracted member, and the names they were renamed to, on disk before the
/// step is recorded as done. `dirs` is every directory written to. Returns how many
/// filesystems took a full sync, which is always 0 where each file was synced in full.
///
/// A crash before this returns can leave a member incomplete under its own name. The
/// step was not recorded as done, and arc hashes what a step wrote before it skips one,
/// so the next run extracts again.
pub(super) fn finish_member_sync(dirs: &std::collections::BTreeSet<PathBuf>) -> usize {
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    {
        use std::os::unix::fs::MetadataExt;
        // One full sync for each filesystem: a linked subdirectory can be on another.
        let mut filesystems = std::collections::BTreeMap::new();
        for dir in dirs {
            if let Ok(dir) = std::fs::File::open(dir)
                && let Ok(meta) = dir.metadata()
            {
                start_member_sync(&dir);
                filesystems.insert(meta.dev(), dir);
            }
        }
        filesystems.values().filter(|dir| sync_drive(dir)).count()
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = dirs;
        0
    }
}

/// Flush the drive's own cache, which covers every file already handed to that drive.
#[cfg(target_os = "macos")]
fn sync_drive(dir: &std::fs::File) -> bool {
    dir.sync_all().is_ok()
}

/// Write out everything waiting on the filesystem `dir` is on.
#[cfg(target_os = "linux")]
fn sync_drive(dir: &std::fs::File) -> bool {
    use std::os::fd::AsRawFd;
    // SAFETY: `dir` is open for the whole call.
    unsafe { libc::syncfs(dir.as_raw_fd()) == 0 }
}

/// Refuse an extracted archive member whose destination would write over a spec or
/// version log of the Protocol or of one nested in it, or a file one links to.
pub(super) fn refuse_protected_member(
    protected: &crate::protocol_files::ProtectedTargets,
    dest: &Path,
    rel: &Path,
    name: &str,
) -> Result<()> {
    if let Some(own) = protected.check(&dest.join(rel)) {
        return Err(Error::ManifestValidation(format!(
            "archive_extract: member '{name}' would write to a Protocol's {own}, and the step \
             does not write over a spec or a version log"
        )));
    }
    Ok(())
}

/// Extract the selected members of a zip `reader` into `dest`: case-preserving on
/// disk, zip-slip guarded, atomic per-file write, with one full sync to disk after the
/// last member. When `dates_out` is set, also writes each extracted member's
/// zip-recorded local date (`YYYY-MM-DD`, no time zone) as a JSON array of
/// `{"member", "date"}` objects sorted by `member`.
///
/// Validates all selected members before creating or writing any output: every explicit
/// entry in `members` must appear in the archive exactly once, no selected member may
/// appear more than once, and when `dates_out` is set every selected member must carry
/// a valid date in the archive. Returns the written member paths. Factored out of `run`
/// so extraction is unit-testable against an in-memory zip.
#[cfg(test)]
pub(super) fn extract_members<R: std::io::Read + std::io::Seek>(
    reader: R,
    dest: &Path,
    members: &[String],
    pattern: Option<&regex::Regex>,
    dates_out: Option<&Path>,
) -> Result<Vec<PathBuf>> {
    extract_members_in(dest, reader, dest, members, pattern, dates_out, |dirs| {
        finish_member_sync(dirs);
    })
}

/// [`extract_members`], with `finish` called once every member is in place, on every
/// directory written to, `dest` included.
#[cfg(test)]
pub(super) fn extract_members_then<R: std::io::Read + std::io::Seek>(
    reader: R,
    dest: &Path,
    members: &[String],
    pattern: Option<&regex::Regex>,
    dates_out: Option<&Path>,
    finish: impl FnOnce(&std::collections::BTreeSet<PathBuf>),
) -> Result<Vec<PathBuf>> {
    extract_members_in(dest, reader, dest, members, pattern, dates_out, finish)
}

/// Extract the selected members of a zip `reader` into `dest`, checking every member's
/// destination against specs and version logs under `protocol_dir` before creating
/// anything.
fn extract_members_in<R: std::io::Read + std::io::Seek>(
    protocol_dir: &Path,
    reader: R,
    dest: &Path,
    members: &[String],
    pattern: Option<&regex::Regex>,
    dates_out: Option<&Path>,
    finish: impl FnOnce(&std::collections::BTreeSet<PathBuf>),
) -> Result<Vec<PathBuf>> {
    use std::collections::{BTreeMap, BTreeSet};

    // First validate the zip and read every central-directory file name (preserving
    // duplicates, which `zip::ZipArchive` collapses into an IndexMap).
    let (cd_names, reader) = archive_file_names(reader)?;

    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    for name in &cd_names {
        if member_selected(name, members, pattern) {
            *counts.entry(name.clone()).or_insert(0) += 1;
        }
    }
    for m in members {
        let count = counts.get(m).copied().unwrap_or(0);
        if count != 1 {
            return Err(fetch_failed(format!(
                "archive_extract: archive holds {} members named '{}'; expected 1",
                count, m
            )));
        }
    }
    for (name, count) in &counts {
        if *count > 1 {
            return Err(fetch_failed(format!(
                "archive_extract: archive holds {} members named '{}'; expected 1",
                count, name
            )));
        }
    }

    // Re-open the archive (every selected name is now known to be unique) and
    // pre-validate paths and recorded dates before touching the filesystem.
    let mut archive = zip::ZipArchive::new(reader)
        .map_err(|e| fetch_failed(format!("archive_extract: open zip: {}", e)))?;

    struct PlannedMember {
        index: usize,
        name: String,
        rel: PathBuf,
        date: Option<String>,
    }

    let protected = crate::protocol_files::ProtectedTargets::scan(protocol_dir);
    let mut plan: Vec<PlannedMember> = Vec::new();
    let mut seen_rel: BTreeSet<PathBuf> = BTreeSet::new();
    for i in 0..archive.len() {
        let entry = archive
            .by_index_raw(i)
            .map_err(|e| fetch_failed(format!("archive_extract: read entry {}: {}", i, e)))?;
        if entry.is_dir() {
            continue;
        }
        let name = entry
            .name()
            .map_err(|e| fetch_failed(format!("archive_extract: entry {} name: {}", i, e)))?
            .into_owned();
        if !member_selected(&name, members, pattern) {
            continue;
        }
        let rel = safe_relative(&name).ok_or_else(|| {
            fetch_failed(format!(
                "archive_extract: unsafe member path '{}' (zip-slip rejected)",
                name
            ))
        })?;
        refuse_protected_member(&protected, dest, &rel, &name)?;
        if !seen_rel.insert(rel.clone()) {
            return Err(fetch_failed(format!(
                "archive_extract: multiple selected members resolve to '{}'",
                rel.display()
            )));
        }
        if let Some(dp) = dates_out
            && dest.join(&rel) == dp
        {
            return Err(fetch_failed(format!(
                "archive_extract: dates path '{}' collides with extracted member '{}'",
                dp.display(),
                name
            )));
        }
        let date = if dates_out.is_some() {
            let dt = entry.last_modified().ok_or_else(|| {
                fetch_failed(format!(
                    "archive_extract: member '{}' carries no valid date in the archive",
                    name
                ))
            })?;
            Some(format!(
                "{:04}-{:02}-{:02}",
                dt.year(),
                dt.month(),
                dt.day()
            ))
        } else {
            None
        };
        plan.push(PlannedMember {
            index: i,
            name,
            rel,
            date,
        });
    }

    std::fs::create_dir_all(dest)
        .map_err(|e| fetch_failed(format!("archive_extract: mkdir {}: {}", dest.display(), e)))?;

    let mut written = Vec::with_capacity(plan.len());
    let mut recorded_dates = Vec::with_capacity(plan.len());
    let mut dirs = BTreeSet::from([dest.to_path_buf()]);
    for item in plan {
        let mut entry = archive.by_index(item.index).map_err(|e| {
            fetch_failed(format!("archive_extract: read entry {}: {}", item.index, e))
        })?;
        let target = dest.join(&item.rel);
        write_member(&mut entry, dest, &item.rel, &item.name, &mut dirs)?;
        written.push(target);
        if let Some(date) = item.date {
            recorded_dates.push(ExtractedMemberDate {
                member: item.name,
                date,
            });
        }
    }

    finish(&dirs);

    if let Some(dates_path) = dates_out {
        write_member_dates(recorded_dates, dates_path)?;
    }

    Ok(written)
}

/// Write one member's `content` to `rel` under `dest`, adding to `dirs` every directory
/// written to, for [`finish_member_sync`] once every member is in place.
pub(super) fn write_member(
    content: &mut dyn std::io::Read,
    dest: &Path,
    rel: &Path,
    name: &str,
    dirs: &mut std::collections::BTreeSet<PathBuf>,
) -> Result<()> {
    let target = dest.join(rel);
    write_beside(content, &target, name, start_member_sync)?;
    // Every directory from the member's own up to `dest`, since any of them may be new.
    let above = target.ancestors().skip(1).take_while(|dir| *dir != dest);
    dirs.extend(above.map(Path::to_path_buf));
    Ok(())
}

/// Write `content` to `target` through a sibling `.part` and a rename, so a killed run
/// leaves no half-written file that looks complete. `sync` is called on the written file
/// before the rename.
fn write_beside(
    content: &mut dyn std::io::Read,
    target: &Path,
    name: &str,
    sync: impl FnOnce(&std::fs::File),
) -> Result<()> {
    if let Some(parent) = target.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent).map_err(|e| {
            fetch_failed(format!(
                "archive_extract: mkdir {}: {}",
                parent.display(),
                e
            ))
        })?;
    }
    let mut tmp_os = target.to_path_buf().into_os_string();
    tmp_os.push(".part");
    let tmp = PathBuf::from(tmp_os);
    let mut f = crate::new_file::create_new_file(&tmp)
        .map_err(|e| fetch_failed(format!("archive_extract: create {}: {}", tmp.display(), e)))?;
    std::io::copy(content, &mut f)
        .map_err(|e| fetch_failed(format!("archive_extract: extract '{}': {}", name, e)))?;
    sync(&f);
    drop(f);
    std::fs::rename(&tmp, target).map_err(|e| {
        fetch_failed(format!(
            "archive_extract: rename {}: {}",
            target.display(),
            e
        ))
    })
}

/// Write the `dates` file: a JSON array of `{"member", "date"}` objects sorted by member.
fn write_member_dates(mut dates: Vec<ExtractedMemberDate>, path: &Path) -> Result<()> {
    dates.sort_by(|a, b| a.member.cmp(&b.member));
    let mut payload = serde_json::to_string_pretty(&dates)
        .map_err(|e| fetch_failed(format!("archive_extract: serialize dates: {}", e)))?;
    payload.push('\n');
    write_beside(&mut payload.as_bytes(), path, "dates", |file| {
        let _ = file.sync_all();
    })
}

impl Operator for ArchiveExtract {
    fn name(&self) -> &'static str {
        "archive_extract"
    }

    fn version(&self) -> semver::Version {
        semver::Version::new(1, 0, 0)
    }

    fn assets(&self, with: &Value) -> Result<OpAssets> {
        let cfg = ArchiveExtractConfig::parse(with)?;
        cfg.compiled_pattern()?; // fail fast on a bad regex at manifest load
        // Returned case-preserved, exactly as `members` names them — this is the one
        // place a zip member's real, possibly mixed case is known before extraction
        // ever runs. `asset.rs` lowercases for graph identity and keeps this raw
        // spelling alongside it for on-disk resolution (see its `declared_case`).
        // Explicit `members` give per-file produced nodes; a pattern-only selection
        // isn't known until the archive is opened, so `dest` stands in as the coarse
        // produced node.
        let mut assets = OpAssets::default();
        assets.record_reads(cfg.archive.clone(), crate::asset_kind::AssetKind::File);
        if cfg.members.is_empty() {
            // Pattern-only selection isn't known until the archive is opened, so
            // `dest` stands in as the coarse produced node — and it really is a
            // directory: extraction writes however many files the pattern matches
            // into it, not one file under that name.
            assets.record_produces(cfg.dest.clone(), crate::asset_kind::AssetKind::Directory);
        } else {
            // Explicit `members` give per-file produced nodes, case-preserved
            // exactly as `members` names them.
            let base = cfg.dest.trim_end_matches('/');
            for m in &cfg.members {
                assets.record_produces(
                    format!("{}/{}", base, m),
                    crate::asset_kind::AssetKind::File,
                );
            }
        }
        if let Some(dates) = &cfg.dates {
            assets.record_produces(dates.clone(), crate::asset_kind::AssetKind::File);
        }
        Ok(assets)
    }

    fn run(&self, with: &Value, ctx: &OpContext) -> Result<StepOutput> {
        let cfg = ArchiveExtractConfig::parse(with)?;
        let mut writes = vec![("dest", cfg.dest.as_str())];
        if let Some(dates) = &cfg.dates {
            writes.push(("dates", dates.as_str()));
        }
        super::packaged_script::refuse_protected_writes("archive_extract", &writes, ctx.dir)?;
        let plan = cfg.extraction(ctx.dir)?;
        let file = std::fs::File::open(&plan.archive).map_err(|e| {
            fetch_failed(format!(
                "archive_extract: open {}: {}",
                plan.archive.display(),
                e
            ))
        })?;
        let packing = archive_stream::packing(&plan.archive)?;
        let (held, file) = if plan.remove_stale {
            check_dest_can_be_cleared(&plan, ctx)?;
            let (held, file) = match packing {
                Some(packing) => (archive_stream::names(&plan.archive, packing)?, file),
                None => archive_file_names(file)?,
            };
            if !held
                .iter()
                .any(|name| member_selected(name, &plan.members, plan.pattern.as_ref()))
            {
                return Err(fetch_failed(format!(
                    "archive_extract: no member of {} is selected, so `remove_stale` removed nothing from {}",
                    plan.archive.display(),
                    plan.dest.display()
                )));
            }
            (held, file)
        } else {
            (Vec::new(), file)
        };
        match packing {
            Some(packing) => {
                let dates = archive_stream::extract(
                    ctx.dir,
                    &plan.archive,
                    packing,
                    &plan.dest,
                    &plan.members,
                    plan.pattern.as_ref(),
                    plan.dates.as_deref(),
                )?;
                if let Some(path) = &plan.dates {
                    write_member_dates(dates, path)?;
                }
            }
            None => {
                extract_members_in(
                    ctx.dir,
                    file,
                    &plan.dest,
                    &plan.members,
                    plan.pattern.as_ref(),
                    plan.dates.as_deref(),
                    |dirs| {
                        finish_member_sync(dirs);
                    },
                )?;
            }
        }
        // Last, so a failed extraction leaves the earlier files in place.
        let mut stderr = String::new();
        if plan.remove_stale {
            let removed = remove_stale_files(&plan.dest, &held, plan.dates.as_deref())?;
            if removed > 0 {
                stderr = format!(
                    "archive_extract: removed {} file(s) the archive does not hold from {}\n",
                    removed,
                    plan.dest.display()
                );
            }
        }
        Ok(StepOutput {
            stderr,
            stdout: None,
            report: None,
            child_run: None,
        })
    }
}
