//! Replacing the folder a recorded step wrote last time.
//!
//! DuckDB writes a partitioned export, a Delta Lake table and an Iceberg table only
//! where there is none yet, so a file-writing operation whose output is a folder would
//! run once and then fail each time its table changed. DuckDB's own `OVERWRITE` covers
//! the partitioned export alone, and empties the folder whatever is in it.
//!
//! arc instead replaces only what the step itself wrote. After such a step succeeds,
//! the folder's contents are fingerprinted under `build/.arcform/folders.json`. Before
//! the step writes again, the folder is moved aside when it still matches, and is
//! deleted once the new one is in place or moved back when the write fails. A folder
//! holding anything else, or changed since, is left alone and the step fails saying so.
//!
//! Deleting `build/` forgets every fingerprint, which is the safe direction: the step
//! then refuses to replace the folder until a person removes it.

use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::manifest::Manifest;
use crate::state::hash_every_file;
use crate::terminal::eprintln_warning;

/// What the last successful run of a step left in a folder.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Fingerprint {
    step: String,
    contents: String,
}

/// Folder, as [`key`] names it, to what was left in it.
type Fingerprints = BTreeMap<String, Fingerprint>;

fn store_path(dir: &Path) -> PathBuf {
    dir.join("build").join(".arcform").join("folders.json")
}

/// The recorded fingerprints, or none when the file is absent or unreadable, so that
/// no folder counts as the step's own.
fn read_store(dir: &Path) -> Fingerprints {
    std::fs::read_to_string(store_path(dir))
        .ok()
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or_default()
}

fn write_store(dir: &Path, store: &Fingerprints) -> io::Result<()> {
    let path = store_path(dir);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let text = serde_json::to_string_pretty(store).map_err(io::Error::other)?;
    crate::edit::write_atomic(&path, text.as_bytes()).map_err(io::Error::other)
}

/// The name a folder is recorded under: relative to the Protocol's folder when it is
/// inside, so that a Protocol moved whole keeps its record.
fn key(dir: &Path, folder: &Path) -> String {
    folder
        .strip_prefix(dir)
        .unwrap_or(folder)
        .components()
        .collect::<PathBuf>()
        .to_string_lossy()
        .into_owned()
}

/// Whether the tree at `folder` holds a symbolic link, which
/// [`hash_every_file`] passes over and no step here writes.
fn holds_link(folder: &Path) -> io::Result<bool> {
    let mut stack = vec![folder.to_path_buf()];
    while let Some(current) = stack.pop() {
        for entry in std::fs::read_dir(&current)? {
            let entry = entry?;
            let kind = entry.file_type()?;
            if kind.is_symlink() {
                return Ok(true);
            }
            if kind.is_dir() {
                stack.push(entry.path());
            }
        }
    }
    Ok(false)
}

fn exists(path: &Path) -> bool {
    path.symlink_metadata().is_ok()
}

/// The folders inside `dir`, relative to it, that a recorded step of `manifest` writes
/// and that still hold exactly what it last wrote. A copy of the Protocol leaves these
/// out: it does not carry `build/`, so a copied folder would be one its step has no
/// record of writing. A folder whose step has gone is not among them, since nothing in
/// the copy would write it again.
pub(crate) fn unchanged_folders(dir: &Path, manifest: &Manifest) -> Vec<PathBuf> {
    let store = read_store(dir);
    if store.is_empty() {
        return Vec::new();
    }
    manifest
        .top_level_steps()
        .iter()
        .filter_map(|step| {
            let model = std::fs::read_to_string(dir.join(step.sql.as_ref()?)).ok()?;
            let raw = crate::record::recorded_output_folder(&step.name, &model)?;
            let written = dir.join(raw);
            let recorded = store
                .get(&key(dir, &written))
                .filter(|r| r.step == step.name)?;
            // `models/../out` is inside and is `out`; a link before the `..` could make
            // the two different folders, so both must resolve to one.
            let name = crate::manifest::normalize_declared_path(&key(dir, &written));
            let folder = dir.join(&name);
            let unchanged = crate::protocol_files::stays_inside_by_name(Path::new(&name))
                && crate::protocol_files::resolves_inside(dir, &folder).is_ok_and(|inside| inside)
                && written
                    .canonicalize()
                    .is_ok_and(|w| folder.canonicalize().is_ok_and(|f| f == w))
                && folder.symlink_metadata().is_ok_and(|m| m.is_dir())
                && holds_link(&folder).is_ok_and(|links| !links)
                && hash_every_file(&folder).as_ref() == Some(&recorded.contents);
            unchanged.then(|| PathBuf::from(name))
        })
        .collect()
}

/// A step's output folder made ready to be written, with what it held kept beside it
/// until [`finish`](Self::finish) says how the write went.
#[derive(Debug)]
#[must_use = "the folder set aside is deleted or put back by `finish`"]
pub(crate) struct ReadyFolder {
    dir: PathBuf,
    step: String,
    folder: PathBuf,
    /// Where the earlier contents are, when there were any.
    aside: Option<PathBuf>,
}

/// Make `folder` ready for `step` to write: nothing there, or an empty folder. What
/// `step` left there last time is moved to a hidden sibling; anything else is an error
/// saying why it was not touched.
pub(crate) fn make_ready(dir: &Path, step: &str, folder: &Path) -> io::Result<ReadyFolder> {
    // Without a trailing `/`, which would have the system follow a link at the folder.
    let folder = &folder.components().collect::<PathBuf>();
    let refuse = |why: String| {
        Err(io::Error::other(format!(
            "'{}' {why}, so arc will not replace it; remove it or write to another path",
            folder.display()
        )))
    };
    let mut ready = ReadyFolder {
        dir: dir.to_path_buf(),
        step: step.to_string(),
        folder: folder.to_path_buf(),
        aside: None,
    };
    let Some(name) = folder.file_name() else {
        return refuse("is not the name of a folder a step can write".to_string());
    };
    let mut aside_name = std::ffi::OsString::from(".");
    aside_name.push(name);
    aside_name.push(".arc-previous");
    let aside = folder.with_file_name(aside_name);

    if exists(&aside) {
        // An earlier run was stopped between moving the folder aside and finishing.
        if exists(folder) {
            return Err(io::Error::other(format!(
                "an earlier run was stopped while writing '{}'; its last complete contents are \
                 in '{}'. Remove '{}' to go back to them, or remove '{}' to keep what is there",
                folder.display(),
                aside.display(),
                folder.display(),
                aside.display()
            )));
        }
        std::fs::rename(&aside, folder)?;
    }

    let kind = match folder.symlink_metadata() {
        Ok(metadata) => metadata.file_type(),
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(ready),
        Err(e) => return Err(e),
    };
    if kind.is_symlink() {
        return refuse("is a symbolic link".to_string());
    }
    if !kind.is_dir() {
        return refuse("is a file, not a folder".to_string());
    }
    if std::fs::read_dir(folder)?.next().is_none() {
        return Ok(ready);
    }
    let store = read_store(dir);
    let recorded = store
        .get(&key(dir, folder))
        .filter(|recorded| recorded.step == step);
    let Some(recorded) = recorded else {
        return refuse(format!(
            "already holds files that arc has no record of step '{step}' writing"
        ));
    };
    if holds_link(folder)? || hash_every_file(folder).as_ref() != Some(&recorded.contents) {
        return refuse(format!("has changed since step '{step}' wrote it"));
    }
    std::fs::rename(folder, &aside)?;
    ready.aside = Some(aside);
    Ok(ready)
}

impl ReadyFolder {
    /// Settle the folder once the step's write is over. After a success the new
    /// contents are recorded as the step's and the earlier ones deleted; after a
    /// failure whatever the write left is deleted and the earlier contents are put
    /// back.
    ///
    /// What cannot be done is a warning and not an error: the write has already
    /// succeeded or failed, and the step's outcome is that.
    pub(crate) fn finish(self, succeeded: bool) {
        if succeeded {
            self.keep_new();
        } else {
            self.put_back();
        }
    }

    fn keep_new(self) {
        let mut store = read_store(&self.dir);
        let key = key(&self.dir, &self.folder);
        match hash_every_file(&self.folder) {
            Some(contents) => {
                let step = self.step.clone();
                store.insert(key, Fingerprint { step, contents });
            }
            None => {
                store.remove(&key);
            }
        }
        if let Err(e) = write_store(&self.dir, &store) {
            eprintln_warning(format!(
                "step '{}' wrote '{}', but arc could not record that it did ({e}), so its next \
                 run will not replace it",
                self.step,
                self.folder.display()
            ));
        }
        if let Some(aside) = &self.aside
            && let Err(e) = std::fs::remove_dir_all(aside)
        {
            eprintln_warning(format!(
                "step '{}' replaced '{}', but its earlier contents could not be removed from \
                 '{}': {e}",
                self.step,
                self.folder.display(),
                aside.display()
            ));
        }
    }

    fn put_back(self) {
        let cleared = match std::fs::remove_dir_all(&self.folder) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        };
        let restored = cleared.and_then(|()| match &self.aside {
            Some(aside) => std::fs::rename(aside, &self.folder),
            None => Ok(()),
        });
        if let Err(e) = restored {
            let kept = self.aside.as_ref().map_or(String::new(), |aside| {
                format!("; its earlier contents are in '{}'", aside.display())
            });
            eprintln_warning(format!(
                "step '{}' failed and '{}' could not be put back as it was: {e}{kept}",
                self.step,
                self.folder.display()
            ));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    struct Place {
        root: tempfile::TempDir,
    }

    impl Place {
        fn new() -> Self {
            Place {
                root: tempfile::tempdir().unwrap(),
            }
        }
        fn dir(&self) -> &Path {
            self.root.path()
        }
        fn folder(&self) -> PathBuf {
            self.dir().join("exports/parts")
        }
        fn aside(&self) -> PathBuf {
            self.dir().join("exports/.parts.arc-previous")
        }
        fn write(&self, name: &str, text: &str) {
            let path = self.folder().join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        }
        fn read(&self, name: &str) -> String {
            fs::read_to_string(self.folder().join(name)).unwrap()
        }
        fn ready(&self, step: &str) -> io::Result<ReadyFolder> {
            make_ready(self.dir(), step, &self.folder())
        }
        /// A first successful write of one file.
        fn written() -> Self {
            let place = Place::new();
            let ready = place.ready("export").unwrap();
            place.write("a=1/data.csv", "one");
            ready.finish(true);
            place
        }
        fn refusal(&self, step: &str) -> String {
            self.ready(step).unwrap_err().to_string()
        }
    }

    #[test]
    fn what_the_step_wrote_is_replaced_whole() {
        let place = Place::written();
        let ready = place.ready("export").unwrap();
        assert!(!place.folder().exists(), "moved aside before the write");
        place.write("a=2/data.csv", "two");
        ready.finish(true);
        assert_eq!(place.read("a=2/data.csv"), "two");
        assert!(!place.folder().join("a=1").exists(), "no stale partition");
        assert!(!place.aside().exists());
        // And again, so the record follows the newest contents.
        place.ready("export").unwrap().finish(false);
    }

    #[test]
    fn a_failed_write_puts_back_what_was_there_and_can_be_tried_again() {
        let place = Place::written();
        let ready = place.ready("export").unwrap();
        place.write("half.csv", "ha");
        ready.finish(false);
        assert_eq!(place.read("a=1/data.csv"), "one");
        assert!(!place.folder().join("half.csv").exists());
        place.ready("export").unwrap().finish(false);
        assert_eq!(place.read("a=1/data.csv"), "one");
    }

    #[test]
    fn a_failed_first_write_leaves_nothing_to_block_the_next() {
        let place = Place::new();
        let ready = place.ready("export").unwrap();
        place.write("half.csv", "ha");
        ready.finish(false);
        assert!(!place.folder().exists());
        place.ready("export").unwrap().finish(false);
    }

    #[test]
    fn files_arc_did_not_write_are_never_touched() {
        let place = Place::new();
        place.write("mine.txt", "keep");
        assert!(
            place
                .refusal("export")
                .contains("no record of step 'export'")
        );
        assert_eq!(place.read("mine.txt"), "keep");

        let place = Place::written();
        assert!(place.refusal("other").contains("no record of step 'other'"));

        place.write("mine.txt", "keep");
        assert!(place.refusal("export").contains("has changed since"));
        assert_eq!(place.read("mine.txt"), "keep");
        assert_eq!(place.read("a=1/data.csv"), "one");
    }

    // A step's hash passes over a file of this name; deleting the folder would not.
    #[test]
    fn a_file_added_beside_what_arc_wrote_is_kept_whatever_its_name() {
        let place = Place::written();
        place.write("a=1/data.csv.arcmeta", "mine");
        assert!(place.refusal("export").contains("has changed since"));
        assert_eq!(place.read("a=1/data.csv.arcmeta"), "mine");
    }

    #[test]
    fn forgetting_the_record_refuses_to_replace() {
        let place = Place::written();
        fs::remove_dir_all(place.dir().join("build")).unwrap();
        assert!(place.refusal("export").contains("no record of"));
        assert_eq!(place.read("a=1/data.csv"), "one");
    }

    #[test]
    fn an_empty_folder_is_ready_and_a_file_is_refused() {
        let place = Place::new();
        fs::create_dir_all(place.folder()).unwrap();
        place.ready("export").unwrap().finish(true);
        fs::remove_dir_all(place.folder()).unwrap();
        fs::write(place.folder(), "a file").unwrap();
        assert!(place.refusal("export").contains("is a file, not a folder"));
        assert_eq!(fs::read_to_string(place.folder()).unwrap(), "a file");
    }

    #[test]
    fn a_failed_write_to_a_path_ending_in_a_slash_is_put_back() {
        let place = Place::written();
        let ready = make_ready(place.dir(), "export", &place.dir().join("exports/parts/")).unwrap();
        ready.finish(false);
        assert_eq!(place.read("a=1/data.csv"), "one");
        assert!(!place.aside().exists());
    }

    #[cfg(unix)]
    #[test]
    fn a_link_in_the_folder_or_at_it_is_refused() {
        use std::os::unix::fs::symlink;
        let place = Place::written();
        let outside = place.dir().join("outside");
        fs::create_dir(&outside).unwrap();
        fs::write(outside.join("theirs.txt"), "keep").unwrap();
        symlink(&outside, place.folder().join("link")).unwrap();
        assert!(place.refusal("export").contains("has changed since"));

        fs::remove_dir_all(place.folder()).unwrap();
        symlink(&outside, place.folder()).unwrap();
        assert!(place.refusal("export").contains("is a symbolic link"));
        let slashed = place.dir().join("exports/parts/");
        let why = make_ready(place.dir(), "export", &slashed).unwrap_err();
        assert!(why.to_string().contains("is a symbolic link"), "{why}");
        assert!(outside.join("theirs.txt").exists());
    }

    #[test]
    fn a_run_stopped_midway_is_recovered_or_explained() {
        // Stopped before the write began: the earlier contents come back.
        let place = Place::written();
        drop(place.ready("export").unwrap());
        assert!(place.aside().exists() && !place.folder().exists());
        place.ready("export").unwrap().finish(false);
        assert_eq!(place.read("a=1/data.csv"), "one");

        // Stopped during it: neither copy is deleted, and both are named.
        drop(place.ready("export").unwrap());
        place.write("half.csv", "ha");
        let why = place.refusal("export");
        assert!(why.contains("stopped while writing"), "{why}");
        assert!(why.contains(".parts.arc-previous"), "{why}");
        assert!(place.aside().exists() && place.folder().join("half.csv").exists());
    }

    /// A Protocol at `dir` whose one step, `export`, is a recorded partitioned export to
    /// `path`, with what a run leaves there and its record.
    fn exported(dir: &Path, path: &str) -> Manifest {
        let arguments = serde_json::json!({ "path": path, "partition_by": ["id"] });
        let model = crate::record::operation_model(&crate::record::OperationRequest {
            long_name: "write-delimited",
            on: Some("orders"),
            reads: &serde_json::Map::new(),
            name: "export",
            arguments: arguments.as_object().unwrap(),
            description: None,
            stage: None,
            group: None,
            tags: &[],
            secrets: &[],
            connection: None,
        })
        .unwrap();
        let yaml = "name: p\nsteps:\n  - name: export\n    sql: models/export.sql\n";
        fs::create_dir_all(dir.join("models")).unwrap();
        fs::write(dir.join("arcform.yaml"), yaml).unwrap();
        fs::write(dir.join("models/export.sql"), model.model).unwrap();
        let folder = dir.join(path);
        let ready = make_ready(dir, "export", &folder).unwrap();
        fs::create_dir_all(folder.join("id=1")).unwrap();
        fs::write(folder.join("id=1/data.csv"), "one").unwrap();
        ready.finish(true);
        serde_yaml::from_str(yaml).unwrap()
    }

    #[test]
    fn a_written_folder_is_matched_only_inside_the_protocol_and_unchanged() {
        for path in ["out/parts", "./out/parts/", "models/../out/parts"] {
            let root = tempfile::tempdir().unwrap();
            let manifest = exported(root.path(), path);
            let found = unchanged_folders(root.path(), &manifest);
            assert_eq!(found, [PathBuf::from("out/parts")], "{path}");
            fs::write(root.path().join("out/parts/mine.txt"), "keep").unwrap();
            assert!(unchanged_folders(root.path(), &manifest).is_empty());
        }
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("p");
        fs::create_dir(&dir).unwrap();
        let manifest = exported(&dir, "../outside");
        assert!(unchanged_folders(&dir, &manifest).is_empty());

        let gone: Manifest = serde_yaml::from_str("name: p\nsteps: []\n").unwrap();
        let manifest = exported(&dir, "out/parts");
        assert_eq!(unchanged_folders(&dir, &manifest).len(), 1);
        assert!(unchanged_folders(&dir, &gone).is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn a_written_folder_reached_through_a_link_out_is_not_matched() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("p");
        let outside = root.path().join("outside");
        fs::create_dir(&dir).unwrap();
        fs::create_dir(&outside).unwrap();
        std::os::unix::fs::symlink(&outside, dir.join("out")).unwrap();
        let manifest = exported(&dir, "out/parts");
        assert!(outside.join("parts/id=1/data.csv").exists());
        assert!(unchanged_folders(&dir, &manifest).is_empty());

        // `link/../made` is `real/made`, whatever `made` itself holds.
        fs::create_dir_all(dir.join("real/nested")).unwrap();
        std::os::unix::fs::symlink(dir.join("real/nested"), dir.join("link")).unwrap();
        let manifest = exported(&dir, "link/../made");
        assert!(dir.join("real/made/id=1/data.csv").exists());
        fs::create_dir_all(dir.join("made/id=1")).unwrap();
        fs::write(dir.join("made/id=1/data.csv"), "one").unwrap();
        assert!(unchanged_folders(&dir, &manifest).is_empty());
    }

    #[test]
    fn a_nested_protocols_written_folder_is_not_an_authored_file() {
        use crate::subflow::{hash_authored_tree, sync_authored_files};
        let root = tempfile::tempdir().unwrap();
        let (source, work) = (root.path().join("source"), root.path().join("work"));
        let sub = source.join("sub");
        fs::create_dir_all(&sub).unwrap();
        fs::write(source.join("arcform.yaml"), "name: outer\nsteps: []\n").unwrap();
        exported(&sub, "out/parts");
        let outer: Manifest = serde_yaml::from_str("name: outer\nsteps: []\n").unwrap();
        let digest = || {
            hash_authored_tree(&source, &outer, &mut std::collections::BTreeSet::new(), 0).unwrap()
        };

        let with_folder = digest();
        sync_authored_files(&source, &work, &outer).unwrap();
        assert!(work.join("sub/models/export.sql").exists());
        assert!(!work.join("sub/out").exists());
        fs::remove_dir_all(sub.join("out/parts")).unwrap();
        assert_eq!(digest(), with_folder);

        exported(&sub, "out/parts");
        fs::write(sub.join("out/parts/mine.txt"), "keep").unwrap();
        assert_ne!(digest(), with_folder);
        sync_authored_files(&source, &work, &outer).unwrap();
        assert!(work.join("sub/out/parts/mine.txt").exists());
    }
}
