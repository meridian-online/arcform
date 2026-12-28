//! A folder inside a Protocol, held open while a file in it is replaced.
//!
//! Checking that a path stays inside the Protocol and then opening the path again
//! leaves a gap: a folder on the way can be swapped for a symbolic link in between,
//! and the write then lands outside. [`BoundDir`] closes it on Unix by opening the
//! folder one component at a time from the Protocol's root, following no link, and by
//! reading, writing, renaming and removing relative to the folder it opened. On other
//! platforms the canonical path is used again for each step, so the gap stays there.

use std::ffi::OsStr;
use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};

use crate::error::{Error, Result};

/// What stands at a name in a [`BoundDir`], found without following a link.
pub(crate) enum Entry {
    Absent,
    /// A symbolic link, which is not followed.
    Link,
    /// Anything else, opened for reading without blocking; it may be no regular file.
    Opened(File),
}

/// A folder that was found inside a root, held open.
pub(crate) struct BoundDir {
    path: PathBuf,
    #[cfg(unix)]
    handle: std::os::fd::OwnedFd,
}

impl BoundDir {
    /// Open `folder`, a place under `root`, or `None` when it resolves outside `root`.
    /// With `create`, the folders missing on the way are made; without, a missing one
    /// is an error.
    pub(crate) fn open(root: &Path, folder: &Path, create: bool) -> Result<Option<Self>> {
        let path = match crate::subflow::canonicalize_inside(root, folder) {
            Ok(path) => path,
            Err(Error::ManifestValidation(_)) => return Ok(None),
            Err(other) => return Err(other),
        };
        let root = std::fs::canonicalize(root)?;
        Self::open_canonical(&root, path, create)
            .map(Some)
            .map_err(Error::Io)
    }

    /// The canonical path the folder had when it was opened.
    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    /// Replace `name` with a file holding `bytes`, atomically. A link at `name` is
    /// replaced, not written through.
    pub(crate) fn replace(&self, name: &OsStr, bytes: &[u8]) -> io::Result<()> {
        crate::edit::write_through_temp(
            name,
            bytes,
            |tmp| self.create_new(tmp),
            |_| {},
            |tmp| self.rename(tmp, name),
            |tmp| {
                let _ = self.remove(OsStr::new(tmp));
            },
        )
    }
}

#[cfg(unix)]
mod unix {
    use super::*;
    use std::ffi::CString;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::OpenOptionsExt;

    /// `name` as the calls below take it. One holding a NUL byte names no file, and is
    /// passed as the empty name, which each call refuses.
    fn c_name(name: &OsStr) -> CString {
        CString::new(name.as_bytes()).unwrap_or_default()
    }

    fn done(status: libc::c_int) -> io::Result<()> {
        if status == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }

    fn open_at(at: RawFd, name: &OsStr, flags: libc::c_int) -> io::Result<OwnedFd> {
        let name = c_name(name);
        let mode: libc::c_uint = 0o666;
        // SAFETY: `name` is a NUL-terminated string that outlives the call, and `at` is
        // a descriptor its caller holds open.
        let fd = unsafe { libc::openat(at, name.as_ptr(), flags | libc::O_CLOEXEC, mode) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `openat` just returned `fd`, and nothing else owns it.
        Ok(unsafe { OwnedFd::from_raw_fd(fd) })
    }

    impl BoundDir {
        /// Open `path`, canonical and under the canonical `root`. A component that has
        /// become a link since the path was resolved fails the open.
        pub(super) fn open_canonical(root: &Path, path: PathBuf, create: bool) -> io::Result<Self> {
            const FOLDER: libc::c_int = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW;
            let named = |e: io::Error| io::Error::new(e.kind(), format!("{}: {e}", path.display()));
            let mut handle: OwnedFd = std::fs::OpenOptions::new()
                .read(true)
                .custom_flags(FOLDER)
                .open(root)
                .map_err(named)?
                .into();
            let inside = path.strip_prefix(root).map_err(io::Error::other)?;
            for part in inside.iter() {
                let mut next = open_at(handle.as_raw_fd(), part, FOLDER);
                if create
                    && next
                        .as_ref()
                        .is_err_and(|e| e.kind() == io::ErrorKind::NotFound)
                {
                    let name = c_name(part);
                    // SAFETY: `name` is NUL-terminated and `handle` is open.
                    let made =
                        done(unsafe { libc::mkdirat(handle.as_raw_fd(), name.as_ptr(), 0o777) });
                    if let Err(e) = made
                        && e.kind() != io::ErrorKind::AlreadyExists
                    {
                        return Err(named(e));
                    }
                    next = open_at(handle.as_raw_fd(), part, FOLDER);
                }
                handle = next.map_err(named)?;
            }
            Ok(Self { path, handle })
        }

        pub(crate) fn entry(&self, name: &OsStr) -> io::Result<Entry> {
            let flags = libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK;
            match open_at(self.handle.as_raw_fd(), name, flags) {
                Ok(fd) => Ok(Entry::Opened(fd.into())),
                Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Entry::Absent),
                Err(e) if e.raw_os_error() == Some(libc::ELOOP) => Ok(Entry::Link),
                Err(e) => Err(e),
            }
        }

        pub(super) fn create_new(&self, name: &str) -> io::Result<File> {
            let flags = libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW;
            open_at(self.handle.as_raw_fd(), OsStr::new(name), flags).map(File::from)
        }

        pub(super) fn rename(&self, from: &str, to: &OsStr) -> io::Result<()> {
            let (from, to) = (c_name(OsStr::new(from)), c_name(to));
            let at = self.handle.as_raw_fd();
            // SAFETY: both names are NUL-terminated and `at` is open.
            done(unsafe { libc::renameat(at, from.as_ptr(), at, to.as_ptr()) })
        }

        /// Remove the file or link at `name`; a link's target is left alone.
        pub(crate) fn remove(&self, name: &OsStr) -> io::Result<()> {
            let name = c_name(name);
            // SAFETY: `name` is NUL-terminated and the handle is open.
            done(unsafe { libc::unlinkat(self.handle.as_raw_fd(), name.as_ptr(), 0) })
        }
    }
}

#[cfg(not(unix))]
impl BoundDir {
    fn open_canonical(_root: &Path, path: PathBuf, create: bool) -> io::Result<Self> {
        if create {
            std::fs::create_dir_all(&path)?;
        }
        if !std::fs::metadata(&path)?.is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::NotADirectory,
                format!("{}: not a directory", path.display()),
            ));
        }
        Ok(Self { path })
    }

    pub(crate) fn entry(&self, name: &OsStr) -> io::Result<Entry> {
        let path = self.path.join(name);
        match std::fs::symlink_metadata(&path) {
            Ok(meta) if meta.file_type().is_symlink() => Ok(Entry::Link),
            Ok(_) => File::open(&path).map(Entry::Opened),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Entry::Absent),
            Err(e) => Err(e),
        }
    }

    fn create_new(&self, name: &str) -> io::Result<File> {
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(self.path.join(name))
    }

    fn rename(&self, from: &str, to: &OsStr) -> io::Result<()> {
        std::fs::rename(self.path.join(from), self.path.join(to))
    }

    /// Remove the file or link at `name`; a link's target is left alone.
    pub(crate) fn remove(&self, name: &OsStr) -> io::Result<()> {
        std::fs::remove_file(self.path.join(name))
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn a_folder_swapped_for_a_link_after_it_was_opened_does_not_move_the_write() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("p");
        let away = tmp.path().join("away");
        std::fs::create_dir_all(root.join("checks")).unwrap();
        std::fs::create_dir_all(&away).unwrap();
        std::fs::write(root.join("checks/q.sql"), "old").unwrap();
        std::fs::write(away.join("q.sql"), "theirs").unwrap();

        let bound = BoundDir::open(&root, &root.join("checks"), false)
            .unwrap()
            .expect("inside");
        std::fs::rename(root.join("checks"), root.join("moved")).unwrap();
        std::os::unix::fs::symlink(&away, root.join("checks")).unwrap();

        let name = OsStr::new("q.sql");
        let Entry::Opened(mut file) = bound.entry(name).unwrap() else {
            panic!("a file");
        };
        let mut read = String::new();
        io::Read::read_to_string(&mut file, &mut read).unwrap();
        assert_eq!(read, "old");
        bound.replace(name, b"new").unwrap();
        assert_eq!(
            std::fs::read_to_string(root.join("moved/q.sql")).unwrap(),
            "new"
        );
        bound.remove(name).unwrap();
        assert!(!root.join("moved/q.sql").exists());
        assert_eq!(
            std::fs::read_to_string(away.join("q.sql")).unwrap(),
            "theirs"
        );
        assert_eq!(std::fs::read_dir(&away).unwrap().count(), 1);
    }

    #[test]
    fn a_component_that_became_a_link_after_it_was_resolved_fails_the_open() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap().join("p");
        let away = tmp.path().join("away");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&away).unwrap();
        std::os::unix::fs::symlink(&away, root.join("checks")).unwrap();
        // `checks/new` as it was resolved while `checks` was still a folder.
        assert!(BoundDir::open_canonical(&root, root.join("checks/new"), true).is_err());
        assert_eq!(std::fs::read_dir(&away).unwrap().count(), 0);
    }
}
