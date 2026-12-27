//! Making a file that is about to be renamed over a step's output, or that sits beside it.

use std::fs::{File, OpenOptions};
use std::io::{ErrorKind, Result};
use std::path::{Path, PathBuf};

/// Where a file that will replace `dest` is written first: the whole name and `.part`.
/// Replacing the extension instead would give a `dest` that ends in `.part` back as its own
/// unfinished file, for a failed step to delete.
pub(crate) fn part_beside(dest: &Path) -> PathBuf {
    let mut part = dest.as_os_str().to_os_string();
    part.push(".part");
    PathBuf::from(part)
}

/// Make an empty file at `path` and open it for writing, first removing a file or a
/// symbolic link already there.
///
/// `File::create` and `fs::write` follow a link, so one left at a predictable name, in a
/// cloned Protocol's folder for example, would send the write to the file it points to.
/// `create_new` never does. Only the last name in `path` is covered: a folder on the way
/// to it that is a link is still followed.
pub(crate) fn create_new_file(path: &Path) -> Result<File> {
    let create = || OpenOptions::new().write(true).create_new(true).open(path);
    match create() {
        Err(e) if e.kind() == ErrorKind::AlreadyExists => {
            std::fs::remove_file(path)?;
            create()
        }
        made => made,
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use super::*;

    #[test]
    fn a_file_already_there_is_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.part");
        for text in ["longer than the next", "short"] {
            let mut file = create_new_file(&path).unwrap();
            file.write_all(text.as_bytes()).unwrap();
            assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
        }
    }

    #[test]
    fn a_folder_already_there_is_refused_and_kept() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.part");
        std::fs::create_dir(&path).unwrap();
        let refused = create_new_file(&path).unwrap_err();
        // The error says why the folder could not be removed, not that it is there.
        assert_ne!(refused.kind(), ErrorKind::AlreadyExists, "{refused}");
        assert!(path.is_dir());
    }

    // One link leads to a file and the other nowhere, which `File::create` would make.
    #[cfg(unix)]
    #[test]
    fn a_link_already_there_is_replaced_and_not_followed() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let kept = outside.path().join("kept.txt");
        let absent = outside.path().join("absent.txt");
        std::fs::write(&kept, "kept").unwrap();
        for (name, target) in [("a.part", &kept), ("b.part", &absent)] {
            let path = dir.path().join(name);
            std::os::unix::fs::symlink(target, &path).unwrap();
            create_new_file(&path).unwrap().write_all(b"new").unwrap();
            assert!(!path.is_symlink());
            assert_eq!(std::fs::read_to_string(&path).unwrap(), "new");
        }
        assert_eq!(std::fs::read_to_string(&kept).unwrap(), "kept");
        assert!(!absent.exists());
    }
}
