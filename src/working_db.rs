//! Where a Protocol's working database lives when its `arcform.yaml` names no `db:`.
//!
//! A Protocol directory is what a second person is handed — by a copy, a zip, a shared
//! drive or a clone — and it runs where it lands. The database a run builds is not part
//! of that: the receiver rebuilds it anyway, and a database file inside a folder a sync
//! client is watching gets synced under a running `arc run`. So a Protocol that names no
//! `db:` keeps its database, and the write-ahead log DuckDB writes beside it, in arc's
//! own data folder, as local history ([`crate::history`]) and the fetch cache
//! ([`crate::fetch_cache`]) keep theirs. An explicit `db:` stays where its author wrote
//! it, relative to the manifest directory.
//!
//! # Where the data folder is
//!
//! `$ARCFORM_DB_DIR` when set and non-empty, else `~/.arcform/db`; refused with
//! [`Error::DbRootMissing`], whose message names the variable, when there is neither.
//!
//! Inside it, each Protocol directory gets a directory keyed by a hash of its canonical
//! path, holding `<name>.duckdb` and a `protocol-path` file naming the directory in the
//! clear for a person inspecting the folder. Two Protocols with one `name:` in two
//! directories therefore never share a database, and a directory copied to a new path
//! gets a fresh one, so every SQL step runs again where it lands.
//!
//! `arc run` names the database's path once per run when the manifest names no `db:`,
//! and every `command:` step and hook reads the path from `ARC_DB_PATH`, so a step that
//! runs the DuckDB CLI by hand opens the database the SQL steps ran on.

use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

use crate::error::{Error, Result};

/// The variable that puts the data folder somewhere other than `~/.arcform/db`.
pub(crate) const DB_DIR_ENV: &str = "ARCFORM_DB_DIR";

/// The variable a `command:` step and a hook read the run's database path from.
pub(crate) const DB_PATH_ENV: &str = "ARC_DB_PATH";

/// The file beside a database in the data folder that names its Protocol directory.
const PROTOCOL_PATH_FILE: &str = "protocol-path";

/// A database in the data folder, and the Protocol directory it is keyed to.
#[derive(Debug)]
pub(crate) struct Located {
    /// `<root>/<key>/<name>.duckdb`.
    pub(crate) path: PathBuf,
    /// The canonical Protocol directory the key is made from, which
    /// [`mark`] names beside the database.
    pub(crate) protocol_dir: PathBuf,
}

/// The database of the Protocol named `name` in `dir`, in the data folder.
pub(crate) fn locate(name: &str, dir: &Path) -> Result<Located> {
    locate_with(std::env::var_os(DB_DIR_ENV), dirs::home_dir(), name, dir)
}

/// [`locate`], with the variable and the home directory passed in as [`resolve_root`]
/// takes them, so a test can drive the case where there is neither: on Linux an unset
/// `HOME` does not give it, because the home directory falls back to the passwd entry.
fn locate_with(
    env: Option<std::ffi::OsString>,
    home: Option<PathBuf>,
    name: &str,
    dir: &Path,
) -> Result<Located> {
    let root = resolve_root(env, home)?;
    path_under(&root, name, dir)
}

/// The database of the Protocol named `name` in `dir`, under the data folder `root`:
/// `<root>/<key>/<name>.duckdb`, the key made from `dir`'s canonical path.
/// Refused when `name` is not a plain file name — one holding a `/`, or `.` or `..` —
/// because the database would then leave the directory keyed to `dir`, where two
/// Protocols could share it.
fn path_under(root: &Path, name: &str, dir: &Path) -> Result<Located> {
    if Path::new(name).file_name() != Some(std::ffi::OsStr::new(name)) {
        return Err(Error::DbNameNotAFileName {
            name: name.to_string(),
        });
    }
    let canonical = canonical_dir(dir)?;
    Ok(Located {
        path: root
            .join(path_key(&canonical))
            .join(format!("{name}.duckdb")),
        protocol_dir: canonical,
    })
}

/// `dir` with every link and `..` resolved, so one directory reached by two spellings
/// has one key.
fn canonical_dir(dir: &Path) -> Result<PathBuf> {
    dir.canonicalize().map_err(|e| Error::FileRead {
        path: dir.to_path_buf(),
        source: e,
    })
}

/// The first sixteen hex digits of the SHA-256 of `path`'s bytes, as local history
/// keys a spec by its canonical path.
fn path_key(path: &Path) -> String {
    let digest = Sha256::digest(path.as_os_str().as_encoded_bytes());
    digest[..8]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// Name the Protocol directory `dir` in the clear beside the database at `db_path`,
/// creating the database's directory. A file that already names it is left alone.
pub(crate) fn mark(db_path: &Path, dir: &Path) -> Result<()> {
    let Some(key_dir) = db_path.parent() else {
        return Ok(());
    };
    let refused = |path: &Path| {
        let path = path.to_path_buf();
        move |source| Error::DbFolderWrite { path, source }
    };
    std::fs::create_dir_all(key_dir).map_err(refused(key_dir))?;
    let marker = key_dir.join(PROTOCOL_PATH_FILE);
    let text = format!("{}\n", dir.display());
    if std::fs::read_to_string(&marker).is_ok_and(|old| old == text) {
        return Ok(());
    }
    std::fs::write(&marker, text).map_err(refused(&marker))
}

/// `$ARCFORM_DB_DIR` when set and non-empty, else `~/.arcform/db`.
pub(crate) fn root_from_env() -> Result<PathBuf> {
    resolve_root(std::env::var_os(DB_DIR_ENV), dirs::home_dir())
}

/// `$ARCFORM_DB_DIR` when set and non-empty, else `~/.arcform/db`.
fn resolve_root(env: Option<std::ffi::OsString>, home: Option<PathBuf>) -> Result<PathBuf> {
    if let Some(dir) = env
        && !dir.is_empty()
    {
        return Ok(PathBuf::from(dir));
    }
    home.map(|home| home.join(".arcform").join("db"))
        .ok_or(Error::DbRootMissing)
}

/// Total regular-file bytes inside arc-managed Protocol database directories under `root`.
/// Only counts `<16-hex-key>/` directories carrying a `protocol-path` marker file, matching
/// [`clear`]. Returns `0` when `root` does not exist or cannot be read.
pub(crate) fn dir_bytes(root: &Path) -> u64 {
    let Ok(entries) = std::fs::read_dir(root) else {
        return 0;
    };
    let mut total = 0u64;
    for entry in entries.flatten() {
        let path = entry.path();
        if is_managed_db_dir(&path) {
            total = total.saturating_add(crate::local_assets::store::dir_size_bytes(&path));
        }
    }
    total
}

/// Remove every arc-managed Protocol database directory inside `root`, leaving `root`
/// itself and any unrelated files or folders untouched. Protocols recreate their working
/// database on the next run. Returns the regular-file bytes reclaimed.
pub(crate) fn clear(root: &Path) -> Result<u64> {
    let read_dir = match std::fs::read_dir(root) {
        Ok(rd) => rd,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        Err(source) => {
            return Err(Error::DbFolderWrite {
                path: root.to_path_buf(),
                source,
            });
        }
    };

    let mut reclaimed = 0u64;
    for entry in read_dir {
        let entry = entry.map_err(|source| Error::DbFolderWrite {
            path: root.to_path_buf(),
            source,
        })?;
        let path = entry.path();
        if !is_managed_db_dir(&path) {
            continue;
        }
        reclaimed = reclaimed.saturating_add(crate::local_assets::store::dir_size_bytes(&path));
        std::fs::remove_dir_all(&path).map_err(|source| Error::DbFolderWrite { path, source })?;
    }
    Ok(reclaimed)
}

/// True when `path` is a real (non-symlink) directory whose name is a 16-hex-digit
/// [`path_key`] and which holds a regular `protocol-path` marker file written by [`mark`].
fn is_managed_db_dir(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    if name.len() != 16 || !name.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        return false;
    }
    let Ok(dir_meta) = std::fs::symlink_metadata(path) else {
        return false;
    };
    if !dir_meta.file_type().is_dir() {
        return false;
    }
    std::fs::symlink_metadata(path.join(PROTOCOL_PATH_FILE)).is_ok_and(|m| m.file_type().is_file())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_variable_names_the_root_when_it_is_set() {
        let root = resolve_root(Some("/data/arc-db".into()), Some("/home/a".into())).unwrap();
        assert_eq!(root, PathBuf::from("/data/arc-db"));
    }

    #[test]
    fn an_unset_or_empty_variable_falls_back_to_the_home_directory() {
        for env in [None, Some(std::ffi::OsString::new())] {
            let root = resolve_root(env, Some("/home/a".into())).unwrap();
            assert_eq!(root, PathBuf::from("/home/a/.arcform/db"));
        }
    }

    #[test]
    fn neither_a_variable_nor_a_home_directory_is_refused_naming_the_variable() {
        let err = resolve_root(None, None).unwrap_err();
        assert!(matches!(err, Error::DbRootMissing), "{err:?}");
        assert!(err.to_string().contains(DB_DIR_ENV), "{err}");
    }

    #[test]
    fn with_neither_a_variable_nor_a_home_directory_no_database_is_located() {
        let protocol = tempfile::tempdir().unwrap();
        match locate_with(None, None, "p", protocol.path()) {
            Err(Error::DbRootMissing) => {}
            Ok(located) => panic!(
                "with no data folder the database was placed at {}, relative to wherever arc runs",
                located.path.display()
            ),
            Err(other) => panic!("refused, but not for the missing data folder: {other:?}"),
        }
        let located = locate_with(Some("/data/arc-db".into()), None, "p", protocol.path()).unwrap();
        assert!(located.path.starts_with("/data/arc-db"), "{located:?}");
    }

    #[test]
    fn the_database_is_the_protocols_name_under_a_key_of_its_canonical_directory() {
        let root = tempfile::tempdir().unwrap();
        let protocol = tempfile::tempdir().unwrap();
        let located = path_under(root.path(), "tides", protocol.path()).unwrap();
        let path = located.path;

        let canonical = protocol.path().canonicalize().unwrap();
        assert_eq!(located.protocol_dir, canonical);
        assert_eq!(
            path,
            root.path().join(path_key(&canonical)).join("tides.duckdb")
        );
        assert!(
            !path.starts_with(protocol.path()) && !path.starts_with(&canonical),
            "the database is not inside the Protocol directory: {}",
            path.display()
        );
    }

    #[test]
    fn one_directory_reached_two_ways_has_one_key_and_two_directories_have_two() {
        let root = tempfile::tempdir().unwrap();
        let base = tempfile::tempdir().unwrap();
        let a = base.path().join("a");
        let b = base.path().join("b");
        std::fs::create_dir_all(&a).unwrap();
        std::fs::create_dir_all(&b).unwrap();

        let direct = path_under(root.path(), "p", &a).unwrap().path;
        let roundabout = path_under(root.path(), "p", &b.join("..").join("a"))
            .unwrap()
            .path;
        assert_eq!(direct, roundabout);

        let other = path_under(root.path(), "p", &b).unwrap().path;
        assert_ne!(direct, other, "one name in two directories, two databases");
    }

    #[test]
    fn a_name_that_is_not_a_plain_file_name_is_refused_naming_it() {
        let root = tempfile::tempdir().unwrap();
        let protocol = tempfile::tempdir().unwrap();
        for name in ["../shared", "a/b", "..", ".", "a/"] {
            let err = path_under(root.path(), name, protocol.path()).unwrap_err();
            assert!(
                matches!(&err, Error::DbNameNotAFileName { name: n } if n == name),
                "{name}: {err:?}"
            );
        }
        assert!(path_under(root.path(), "tides.v2", protocol.path()).is_ok());
    }

    #[test]
    fn a_marker_that_cannot_be_written_is_refused_naming_it() {
        let root = tempfile::tempdir().unwrap();
        let marker = root.path().join("k").join(PROTOCOL_PATH_FILE);
        std::fs::create_dir_all(&marker).unwrap();
        let err = mark(
            &root.path().join("k").join("p.duckdb"),
            Path::new("/work/p"),
        )
        .unwrap_err();
        assert!(
            matches!(&err, Error::DbFolderWrite { path, .. } if *path == marker),
            "{err:?}"
        );
    }

    #[test]
    fn a_key_directory_that_cannot_be_made_is_refused_naming_it() {
        let root = tempfile::tempdir().unwrap();
        let key_dir = root.path().join("k");
        std::fs::write(&key_dir, "a file where the key directory goes").unwrap();
        let err = mark(&key_dir.join("p.duckdb"), Path::new("/work/p")).unwrap_err();
        assert!(
            matches!(&err, Error::DbFolderWrite { path, .. } if *path == key_dir),
            "the refusal names the key directory {}: {err:?}",
            key_dir.display()
        );
    }

    #[test]
    fn a_marker_that_already_names_the_directory_is_not_rewritten() {
        let root = tempfile::tempdir().unwrap();
        let db = root.path().join("k").join("p.duckdb");
        mark(&db, Path::new("/work/p")).unwrap();
        let marker = root.path().join("k").join(PROTOCOL_PATH_FILE);
        let then = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000_000);
        std::fs::File::options()
            .write(true)
            .open(&marker)
            .unwrap()
            .set_modified(then)
            .unwrap();

        mark(&db, Path::new("/work/p")).unwrap();
        assert_eq!(
            std::fs::metadata(&marker).unwrap().modified().unwrap(),
            then,
            "a marker that already names the directory was written again"
        );
    }

    #[test]
    fn a_directory_that_does_not_exist_is_refused_naming_it() {
        let root = tempfile::tempdir().unwrap();
        let gone = root.path().join("gone");
        let err = path_under(root.path(), "p", &gone).unwrap_err();
        assert!(err.to_string().contains("gone"), "{err}");
    }

    #[test]
    fn the_key_is_sixteen_hex_digits_of_the_sha256_of_the_path() {
        // `printf /a | sha256sum` = 6a50dc8584134c7de537c0052ff6d236bf874355e050c90523e0c5ff2a543a28
        assert_eq!(path_key(Path::new("/a")), "6a50dc8584134c7d");
    }

    #[test]
    fn the_marker_names_the_directory_in_the_clear_and_is_rewritten_when_it_differs() {
        let root = tempfile::tempdir().unwrap();
        let db = root.path().join("k").join("p.duckdb");
        mark(&db, Path::new("/work/p")).unwrap();
        let marker = root.path().join("k").join(PROTOCOL_PATH_FILE);
        assert_eq!(std::fs::read_to_string(&marker).unwrap(), "/work/p\n");

        std::fs::write(&marker, "something else\n").unwrap();
        mark(&db, Path::new("/work/p")).unwrap();
        assert_eq!(std::fs::read_to_string(&marker).unwrap(), "/work/p\n");
    }

    #[test]
    fn dir_bytes_and_clear_measure_and_reclaim_only_managed_working_databases() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("does-not-exist");
        assert_eq!(dir_bytes(&missing), 0);
        assert_eq!(clear(&missing).unwrap(), 0);

        let root = dir.path().join("db");
        let proto_a = root.join("aaaa1111bbbb2222");
        let proto_b = root.join("cccc3333dddd4444");
        std::fs::create_dir_all(&proto_a).unwrap();
        std::fs::create_dir_all(&proto_b).unwrap();
        std::fs::write(proto_a.join("a.duckdb"), vec![1u8; 400]).unwrap();
        std::fs::write(proto_a.join(PROTOCOL_PATH_FILE), b"/work/a\n").unwrap();
        std::fs::write(proto_b.join("b.duckdb"), vec![2u8; 250]).unwrap();
        std::fs::write(proto_b.join(PROTOCOL_PATH_FILE), b"/work/b\n").unwrap();

        // Unrelated entries inside `$ARCFORM_DB_DIR` must neither be counted nor deleted.
        let stray = root.join("stray.tmp");
        std::fs::write(&stray, vec![3u8; 10]).unwrap();
        let unrelated_dir = root.join("shared-notes");
        std::fs::create_dir_all(&unrelated_dir).unwrap();
        let unrelated_file = unrelated_dir.join("keep.txt");
        std::fs::write(&unrelated_file, b"keep me").unwrap();
        let unmarked_hex = root.join("eeee5555ffff6666");
        std::fs::create_dir_all(&unmarked_hex).unwrap();
        let unmarked_file = unmarked_hex.join("other.duckdb");
        std::fs::write(&unmarked_file, b"unmarked").unwrap();

        let expected = 400 + b"/work/a\n".len() as u64 + 250 + b"/work/b\n".len() as u64;
        assert_eq!(dir_bytes(&root), expected);

        let reclaimed = clear(&root).unwrap();
        assert_eq!(reclaimed, expected);
        assert_eq!(dir_bytes(&root), 0);
        assert!(root.exists(), "clear preserves the db root directory");
        assert!(!proto_a.exists() && !proto_b.exists());
        assert!(stray.exists(), "stray top-level file must survive clear");
        assert!(
            unrelated_file.exists(),
            "unrelated folder must survive clear"
        );
        assert!(
            unmarked_file.exists(),
            "16-hex directory without protocol-path marker must survive clear"
        );
    }
}
