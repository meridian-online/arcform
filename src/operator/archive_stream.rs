//! The tar and gzip half of `archive_extract@1`: archives read from front to back, where
//! a zip (`src/operator/archive_extract.rs`) is read through the directory at its end.
//!
//! An archive is opened twice, once to list and check its members and once to extract
//! them, so a bad member is refused before anything is written.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::{BufReader, Read};
use std::path::{Path, PathBuf};
use std::time::{Duration, UNIX_EPOCH};

use super::archive_extract::{
    ExtractedMemberDate, finish_member_sync, member_selected, refuse_protected_member,
    safe_relative, write_member,
};
use super::fetch_failed;
use crate::error::Result;

/// How an archive is packed, read from its content and not its name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Packing {
    Tar,
    TarGz,
    /// One compressed file, with no list of members.
    Gzip,
}

/// Bytes of a tar header, which holds `ustar` at 257 in every tar written since 1988.
const TAR_HEADER: usize = 512;

fn has_tar_header(mut reader: impl Read) -> std::io::Result<bool> {
    let mut head = Vec::with_capacity(TAR_HEADER);
    reader
        .by_ref()
        .take(TAR_HEADER as u64)
        .read_to_end(&mut head)?;
    Ok(head.len() == TAR_HEADER && &head[257..262] == b"ustar")
}

/// How the archive at `path` is packed, or `None` when it is neither tar nor gzip, which
/// leaves it to the zip reader.
pub(super) fn packing(path: &Path) -> Result<Option<Packing>> {
    let failed = |e: std::io::Error| {
        fetch_failed(format!("archive_extract: read {}: {}", path.display(), e))
    };
    let open = || File::open(path).map(BufReader::new);
    let mut magic = Vec::new();
    open()
        .and_then(|f| f.take(2).read_to_end(&mut magic))
        .map_err(failed)?;
    if magic == [0x1f, 0x8b] {
        let inner = flate2::read::MultiGzDecoder::new(open().map_err(failed)?);
        return Ok(Some(if has_tar_header(inner).map_err(failed)? {
            Packing::TarGz
        } else {
            Packing::Gzip
        }));
    }
    let tar = open().and_then(has_tar_header).map_err(failed)?;
    Ok(tar.then_some(Packing::Tar))
}

/// One file an archive holds.
struct Member {
    name: String,
    /// Seconds since the Unix epoch, or `None` where the archive records no time.
    modified: Option<u64>,
}

/// The name a gzip file's content is extracted under: the archive's own, less `.gz`.
/// The name its header can carry is not used, since a step could not know it.
fn gzip_member_name(path: &Path) -> String {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    match name.len().checked_sub(3) {
        Some(at)
            if at > 0 && name.is_char_boundary(at) && name[at..].eq_ignore_ascii_case(".gz") =>
        {
            name[..at].to_string()
        }
        _ => format!("{name}.out"),
    }
}

/// Call `visit` with each file in the archive, in order, and its content. A tar's
/// directories, links and devices are passed over: only a file has content to extract.
fn each_member(
    path: &Path,
    packing: Packing,
    mut visit: impl FnMut(Member, &mut dyn Read) -> Result<()>,
) -> Result<()> {
    let failed = |e: std::io::Error| {
        fetch_failed(format!("archive_extract: read {}: {}", path.display(), e))
    };
    let file = BufReader::new(File::open(path).map_err(failed)?);
    let reader: Box<dyn Read> = match packing {
        Packing::Tar => Box::new(file),
        Packing::TarGz => Box::new(flate2::read::MultiGzDecoder::new(file)),
        Packing::Gzip => {
            let mut content = flate2::read::MultiGzDecoder::new(file);
            let modified = content.header().map(|h| u64::from(h.mtime()));
            let member = Member {
                name: gzip_member_name(path),
                modified: modified.filter(|t| *t > 0),
            };
            return visit(member, &mut content);
        }
    };
    let mut archive = tar::Archive::new(reader);
    for entry in archive.entries().map_err(failed)? {
        let mut entry = entry.map_err(failed)?;
        let kind = entry.header().entry_type();
        if !(kind.is_file() || kind.is_contiguous() || kind.is_gnu_sparse()) {
            continue;
        }
        let raw = String::from_utf8_lossy(&entry.path_bytes()).into_owned();
        // `tar -C dir -cf out.tar .` writes each name with a leading `./`.
        let name = raw.strip_prefix("./").unwrap_or(&raw).to_string();
        let modified = entry.header().mtime().ok().filter(|t| *t > 0);
        visit(Member { name, modified }, &mut entry)?;
    }
    // Reading to the end checks a gzip's checksum, which lies after the tar's last block.
    std::io::copy(&mut archive.into_inner(), &mut std::io::sink()).map_err(failed)?;
    Ok(())
}

/// The name of every file the archive holds, duplicates included.
pub(super) fn names(path: &Path, packing: Packing) -> Result<Vec<String>> {
    let mut names = Vec::new();
    each_member(path, packing, |member, _| {
        names.push(member.name);
        Ok(())
    })?;
    Ok(names)
}

fn utc_date(seconds: u64) -> Option<String> {
    let at = UNIX_EPOCH.checked_add(Duration::from_secs(seconds))?;
    // The formatter panics past the year 9999.
    (seconds < 253_402_300_800)
        .then(|| humantime::format_rfc3339_seconds(at).to_string()[..10].to_string())
}

/// Extract the selected members into `dest` and return their dates, one for each when
/// `dates_out` is set and none otherwise. The members are checked first as a zip's are:
/// each name in `members` appears once, no selected name appears twice, each stays
/// inside `dest`, and each has a date when dates are wanted.
pub(super) fn extract(
    protocol_dir: &Path,
    path: &Path,
    packing: Packing,
    dest: &Path,
    members: &[String],
    pattern: Option<&regex::Regex>,
    dates_out: Option<&Path>,
) -> Result<Vec<ExtractedMemberDate>> {
    extract_then(
        protocol_dir,
        path,
        packing,
        dest,
        members,
        pattern,
        dates_out,
        |dirs| {
            finish_member_sync(dirs);
        },
    )
}

/// [`extract`], with `finish` called once every member is in place, on every directory
/// written to, `dest` included.
#[allow(clippy::too_many_arguments)]
fn extract_then(
    protocol_dir: &Path,
    path: &Path,
    packing: Packing,
    dest: &Path,
    members: &[String],
    pattern: Option<&regex::Regex>,
    dates_out: Option<&Path>,
    finish: impl FnOnce(&BTreeSet<PathBuf>),
) -> Result<Vec<ExtractedMemberDate>> {
    let protected = crate::protocol_files::ProtectedTargets::scan(protocol_dir);
    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    let mut targets: BTreeSet<PathBuf> = BTreeSet::new();
    let mut dates = Vec::new();
    each_member(path, packing, |member, content| {
        if packing == Packing::Gzip {
            // Its only member, whose checksum follows it.
            std::io::copy(content, &mut std::io::sink()).map_err(|e| {
                fetch_failed(format!("archive_extract: read {}: {}", path.display(), e))
            })?;
        }
        if !member_selected(&member.name, members, pattern) {
            return Ok(());
        }
        let count = counts.entry(member.name.clone()).or_insert(0);
        *count += 1;
        if *count > 1 {
            return Ok(());
        }
        let rel = safe_relative(&member.name).ok_or_else(|| {
            fetch_failed(format!(
                "archive_extract: unsafe member path '{}' (it would be written outside `dest`)",
                member.name
            ))
        })?;
        refuse_protected_member(&protected, dest, &rel, &member.name)?;
        if dates_out.is_some_and(|dates| dest.join(&rel) == dates) {
            return Err(fetch_failed(format!(
                "archive_extract: the dates path collides with extracted member '{}'",
                member.name
            )));
        }
        if !targets.insert(rel.clone()) {
            return Err(fetch_failed(format!(
                "archive_extract: multiple selected members resolve to '{}'",
                rel.display()
            )));
        }
        if dates_out.is_some() {
            let date = member.modified.and_then(utc_date).ok_or_else(|| {
                fetch_failed(format!(
                    "archive_extract: member '{}' carries no valid date in the archive",
                    member.name
                ))
            })?;
            dates.push(ExtractedMemberDate {
                member: member.name,
                date,
            });
        }
        Ok(())
    })?;
    let wrong = members
        .iter()
        .map(|m| (m, counts.get(m).copied().unwrap_or(0)))
        .chain(counts.iter().map(|(name, count)| (name, *count)))
        .find(|(_, count)| *count != 1);
    if let Some((name, count)) = wrong {
        return Err(fetch_failed(format!(
            "archive_extract: archive holds {count} members named '{name}'; expected 1"
        )));
    }

    std::fs::create_dir_all(dest)
        .map_err(|e| fetch_failed(format!("archive_extract: mkdir {}: {}", dest.display(), e)))?;
    let mut dirs = BTreeSet::from([dest.to_path_buf()]);
    each_member(path, packing, |member, content| {
        if !member_selected(&member.name, members, pattern) {
            return Ok(());
        }
        let rel = safe_relative(&member.name).expect("checked above");
        write_member(content, dest, &rel, &member.name, &mut dirs)
    })?;
    finish(&dirs);
    Ok(dates)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_tar_is_synced_once_over_every_directory_it_wrote_to() {
        let tmp = tempfile::tempdir().unwrap();
        let archive = tmp.path().join("a.tar");
        let dest = tmp.path().join("out");
        let mut tar = tar::Builder::new(Vec::new());
        for name in [
            "top.txt",
            "a/b/deep.txt",
            "a/b/other.txt",
            "skipped/not.json",
        ] {
            let mut header = tar::Header::new_gnu();
            header.set_size(1);
            header.set_mode(0o644);
            tar.append_data(&mut header, name, &b"x"[..]).unwrap();
        }
        std::fs::write(&archive, tar.into_inner().unwrap()).unwrap();
        let packing = packing(&archive).unwrap().expect("a tar");
        let text = regex::Regex::new(r"\.txt$").unwrap();
        let mut synced = Vec::new();
        extract_then(
            tmp.path(),
            &archive,
            packing,
            &dest,
            &[],
            Some(&text),
            None,
            |dirs| {
                assert_eq!(std::fs::read(dest.join("top.txt")).unwrap(), b"x");
                assert_eq!(std::fs::read(dest.join("a/b/other.txt")).unwrap(), b"x");
                synced.push(dirs.iter().cloned().collect::<Vec<_>>());
            },
        )
        .unwrap();
        assert_eq!(
            synced,
            [[dest.clone(), dest.join("a"), dest.join("a/b")].to_vec()]
        );
    }

    #[test]
    fn a_gzip_files_content_is_named_after_the_archive() {
        for (archive, member) in [
            ("raw/access.log.gz", "access.log"),
            ("DATA.CSV.GZ", "DATA.CSV"),
            ("raw/export", "export.out"),
            (".gz", ".gz.out"),
        ] {
            assert_eq!(gzip_member_name(Path::new(archive)), member, "{archive}");
        }
    }

    #[test]
    fn a_time_is_dated_in_utc_and_one_past_the_year_9999_has_no_date() {
        assert_eq!(utc_date(1_767_225_600).as_deref(), Some("2026-01-01"));
        assert_eq!(utc_date(253_402_300_800), None);
    }
}
