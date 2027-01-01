//! Subflow protocol resolution, workspace mirroring, transitive tree hashing,
//! zero-copy input/output exchange, and recursion/cycle guards.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path, PathBuf};

use sha2::{Digest, Sha256};

use crate::error::{Error, Result};
use crate::manifest::{
    InputKind, InputSpec, MANIFEST_FILENAME, Manifest, check_protocol_name, normalize_declared_path,
};

/// Maximum subflow nesting depth before spawning another child protocol is refused.
pub(crate) const MAX_SUBFLOW_DEPTH: usize = 16;

/// Environment variable carrying the `\x1f`-delimited stack of active protocol canonical IDs.
pub(crate) const SUBFLOW_STACK_ENV: &str = "ARC_SUBFLOW_STACK";

/// Environment variable carrying the current subflow nesting depth.
pub(crate) const SUBFLOW_DEPTH_ENV: &str = "ARC_SUBFLOW_DEPTH";

/// Parsed reference to a child protocol: either a relative local path or a registry entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProtocolRef {
    Local(String),
    Registry {
        namespace: String,
        name: String,
        revision: Option<String>,
    },
}

/// Parse a child protocol reference into [`ProtocolRef`].
pub(crate) fn parse_protocol_ref(raw: &str) -> Result<ProtocolRef> {
    if raw.trim().is_empty() {
        return Err(Error::ManifestValidation(
            "protocol reference cannot be empty".to_string(),
        ));
    }
    if raw.trim() != raw {
        return Err(Error::ManifestValidation(format!(
            "protocol reference '{raw}' cannot have leading or trailing whitespace"
        )));
    }
    if raw.chars().any(char::is_control) {
        return Err(Error::ManifestValidation(
            "protocol reference cannot contain control characters".to_string(),
        ));
    }
    if raw.starts_with('/') || Path::new(raw).is_absolute() {
        return Err(Error::ManifestValidation(format!(
            "protocol reference '{raw}' must be a relative path (./ or ../) or '<namespace>/<name>[@<revision>]', not an absolute path"
        )));
    }
    if let Some(rest) = raw.strip_prefix("./").or_else(|| raw.strip_prefix("../")) {
        if rest.trim().is_empty() {
            return Err(Error::ManifestValidation(format!(
                "local protocol reference '{raw}' cannot be empty after its relative prefix"
            )));
        }
        return Ok(ProtocolRef::Local(raw.to_string()));
    }

    let (left, revision) = match raw.split_once('@') {
        Some((left, rev)) => {
            validate_registry_revision(raw, rev)?;
            (left, Some(rev.to_string()))
        }
        None => (raw, None),
    };

    let mut parts = left.split('/');
    let (Some(ns), Some(name), None) = (parts.next(), parts.next(), parts.next()) else {
        return Err(Error::ManifestValidation(format!(
            "protocol reference '{raw}' must be a relative path (./ or ../) or '<namespace>/<name>[@<revision>]'"
        )));
    };
    check_protocol_name(ns).map_err(|e| match e {
        Error::ManifestValidation(msg) => {
            Error::ManifestValidation(format!("protocol reference '{raw}' namespace: {msg}"))
        }
        other => other,
    })?;
    check_protocol_name(name).map_err(|e| match e {
        Error::ManifestValidation(msg) => {
            Error::ManifestValidation(format!("protocol reference '{raw}' name: {msg}"))
        }
        other => other,
    })?;

    Ok(ProtocolRef::Registry {
        namespace: ns.to_string(),
        name: name.to_string(),
        revision,
    })
}

fn validate_registry_revision(raw: &str, rev: &str) -> Result<()> {
    if rev.is_empty() {
        return Err(Error::ManifestValidation(format!(
            "protocol reference '{raw}' has an empty revision after '@'"
        )));
    }
    if rev.starts_with('-') {
        return Err(Error::ManifestValidation(format!(
            "protocol reference '{raw}': revision '{rev}' cannot start with '-'"
        )));
    }
    if rev.contains("..") {
        return Err(Error::ManifestValidation(format!(
            "protocol reference '{raw}': revision '{rev}' cannot contain '..'"
        )));
    }
    if rev.chars().any(|c| {
        c.is_whitespace()
            || c.is_control()
            || (!c.is_ascii_alphanumeric() && !matches!(c, '.' | '_' | '-' | '/' | '+'))
    }) {
        return Err(Error::ManifestValidation(format!(
            "protocol reference '{raw}': revision '{rev}' contains invalid characters"
        )));
    }
    if rev.split('/').any(|seg| {
        seg.is_empty() || seg.starts_with('.') || seg.ends_with('.') || seg.ends_with(".lock")
    }) {
        return Err(Error::ManifestValidation(format!(
            "protocol reference '{raw}': revision '{rev}' is not a valid git reference"
        )));
    }
    let all_hex = rev.bytes().all(|b| b.is_ascii_hexdigit());
    if all_hex && (7..=39).contains(&rev.len()) {
        return Err(Error::ManifestValidation(format!(
            "protocol reference '{raw}': abbreviated commit hash '{rev}' is not allowed; \
             use a full 40-character lowercase hex SHA, tag, branch, or 'latest'"
        )));
    }
    if all_hex
        && rev.len() == 40
        && !rev
            .bytes()
            .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
    {
        return Err(Error::ManifestValidation(format!(
            "protocol reference '{raw}': 40-character commit hash '{rev}' must use lowercase hex"
        )));
    }
    Ok(())
}

/// Result of resolving a child protocol reference to an authored directory and hash.
#[derive(Debug, Clone)]
pub struct ResolvedProtocol {
    pub source_dir: PathBuf,
    pub canonical_id: String,
    pub revision: Option<String>,
    pub source_hash: String,
}

/// Strategy for resolving a [`ProtocolRef`] against a caller's source directory.
pub(crate) trait ProtocolResolver {
    fn resolve(
        &self,
        reference: &ProtocolRef,
        caller_source_dir: &Path,
    ) -> Result<ResolvedProtocol>;
}

/// Resolver for local relative protocol paths (`./...` and `../...`).
pub(crate) struct LocalProtocolResolver;

impl ProtocolResolver for LocalProtocolResolver {
    fn resolve(
        &self,
        reference: &ProtocolRef,
        caller_source_dir: &Path,
    ) -> Result<ResolvedProtocol> {
        let ProtocolRef::Local(rel) = reference else {
            return Err(Error::ManifestValidation(
                "LocalProtocolResolver cannot resolve a registry protocol reference".to_string(),
            ));
        };
        let (source_dir, manifest) = resolve_local_dir_and_manifest(rel, caller_source_dir)?;
        let mut active = BTreeSet::new();
        let source_hash = hash_authored_tree(&source_dir, &manifest, &mut active, 0)?;
        let canonical_id = source_dir.to_string_lossy().into_owned();
        Ok(ResolvedProtocol {
            source_dir,
            canonical_id,
            revision: None,
            source_hash,
        })
    }
}

/// Resolver for registry protocol references (`<namespace>/<name>[@<revision>]`).
pub(crate) struct RegistryProtocolResolver;

impl ProtocolResolver for RegistryProtocolResolver {
    fn resolve(
        &self,
        reference: &ProtocolRef,
        _caller_source_dir: &Path,
    ) -> Result<ResolvedProtocol> {
        let ProtocolRef::Registry {
            namespace,
            name,
            revision,
        } = reference
        else {
            return Err(Error::ManifestValidation(
                "RegistryProtocolResolver cannot resolve a local protocol reference".to_string(),
            ));
        };
        let display = match revision {
            Some(rev) => format!("{namespace}/{name}@{rev}"),
            None => format!("{namespace}/{name}"),
        };
        Err(Error::RegistryUnimplemented {
            feature: format!(
                "subflow registry protocol resolution for '{display}' is not yet enabled; use a relative local path (./ or ../)"
            ),
        })
    }
}

/// Dispatch resolution of `reference` to the matching resolver.
pub(crate) fn resolve_protocol(
    reference: &ProtocolRef,
    caller_source_dir: &Path,
) -> Result<ResolvedProtocol> {
    match reference {
        ProtocolRef::Local(_) => LocalProtocolResolver.resolve(reference, caller_source_dir),
        ProtocolRef::Registry { .. } => {
            RegistryProtocolResolver.resolve(reference, caller_source_dir)
        }
    }
}

fn resolve_local_dir_and_manifest(
    raw_rel: &str,
    caller_source_dir: &Path,
) -> Result<(PathBuf, Manifest)> {
    let candidate = caller_source_dir.join(raw_rel);
    let canon_dir = std::fs::canonicalize(&candidate).map_err(|e| Error::FileRead {
        path: candidate.clone(),
        source: e,
    })?;
    if !canon_dir.is_dir() {
        return Err(Error::ManifestValidation(format!(
            "subflow path '{}' is not a directory",
            canon_dir.display()
        )));
    }
    let manifest_path = canon_dir.join(MANIFEST_FILENAME);
    if !manifest_path.is_file() {
        return Err(Error::ManifestNotFound);
    }
    let contents = std::fs::read_to_string(&manifest_path).map_err(|e| Error::FileRead {
        path: manifest_path.clone(),
        source: e,
    })?;
    // Parse without calling Manifest::validate so transitive hashing works before or outside full
    // operator catalog validation; run-time execution calls Manifest::load directly.
    let manifest: Manifest = serde_yaml::from_str(&contents)?;
    Ok((canon_dir, manifest))
}

/// Derive a safe, collision-resistant directory key for a step's isolated subflow workspace.
#[cfg(test)]
pub(crate) fn step_workspace_key(step_name: &str) -> String {
    step_workspace_key_for(step_name, step_name)
}

/// Derive a subflow workspace directory name using `step_name` for the readable slug prefix
/// and `digest_key` for the trailing hash, so per-item workspaces inside a `for_each` block
/// are isolated without placing item keys in directory names or published `log_path` values.
pub(crate) fn step_workspace_key_for(step_name: &str, digest_key: &str) -> String {
    let mut slug = String::new();
    let mut prev_dash = false;
    for ch in step_name.chars() {
        if ch.is_ascii_alphanumeric() {
            slug.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !slug.is_empty() && !prev_dash {
            slug.push('-');
            prev_dash = true;
        }
        if slug.len() >= 32 {
            break;
        }
    }
    let slug = slug.trim_matches('-');
    let prefix = if slug.is_empty() { "step" } else { slug };
    let digest = Sha256::digest(digest_key.as_bytes());
    let hex12: String = digest[..6].iter().map(|b| format!("{b:02x}")).collect();
    format!("{prefix}-{hex12}")
}

/// Find the deepest existing ancestor of `path`, canonicalised, together with the non-existent tail.
pub(crate) fn deepest_existing_canonical(path: &Path) -> Option<(PathBuf, PathBuf)> {
    for ancestor in path.ancestors() {
        if ancestor.as_os_str().is_empty() {
            if path.is_relative()
                && let Ok(canon) = std::fs::canonicalize(".")
            {
                return Some((canon, path.to_path_buf()));
            }
            continue;
        }
        if let Ok(canon) = std::fs::canonicalize(ancestor) {
            let tail = path
                .strip_prefix(ancestor)
                .map(Path::to_path_buf)
                .unwrap_or_default();
            return Some((canon, tail));
        }
    }
    None
}

/// Where a path leads, whether or not a file is there.
pub(crate) struct Trail {
    /// The place of every symbolic link followed on the way, in order: folders' links
    /// and the file's own.
    pub(crate) links: Vec<PathBuf>,
    /// The canonical place the path ends at, a dangling link's being where its file
    /// would be. `None` when the links loop.
    pub(crate) end: Option<PathBuf>,
}

/// Follow `path` one component at a time, reading each link met, so a part that does
/// not exist hides no link before or after it.
pub(crate) fn follow(path: &Path) -> Trail {
    /// As many links as Linux follows before it calls them a loop.
    const MAX_LINKS: usize = 40;

    // Where a relative path starts. An absolute one's root replaces it when pushed, as
    // an absolute link target's does below.
    let mut place = std::fs::canonicalize(".").unwrap_or_default();
    let mut links = Vec::new();
    // What is left to walk, the next component last.
    let mut left: Vec<std::ffi::OsString> = Vec::new();
    let walk = |left: &mut Vec<std::ffi::OsString>, path: &Path| {
        left.extend(path.iter().rev().map(|part| part.to_os_string()));
    };
    walk(&mut left, path);
    while let Some(part) = left.pop() {
        // A target's leading `.` needs no case: it is pushed after a folder that exists,
        // where `Path` drops it.
        if part == ".." {
            place.pop();
            continue;
        }
        place.push(&part);
        if let Ok(target) = std::fs::read_link(&place) {
            if links.len() == MAX_LINKS {
                return Trail { links, end: None };
            }
            place.pop();
            // The folder in its canonical form, as `end` has it, so the two compare.
            let folder = std::fs::canonicalize(&place).unwrap_or_else(|_| place.clone());
            links.push(folder.join(&part));
            walk(&mut left, &target);
        }
    }
    // No link is left in `place`. Canonicalising what exists of it gives names the case
    // they have on disk, where the file system ignores case.
    let end = deepest_existing_canonical(&place).map(|(canon, missing)| {
        // Joining an empty tail would end a file's path in a separator.
        if missing.as_os_str().is_empty() {
            canon
        } else {
            canon.join(missing)
        }
    });
    Trail { links, end }
}

/// Whether two places [`follow`] gives are one. Names that differ only in case count as
/// the same, since they are where the file system ignores case, and no name not yet on
/// disk says whether it does. Where case counts, two files are taken for one, so a
/// caller asks this only to leave a file alone.
pub(crate) fn same_place(a: &Path, b: &Path) -> bool {
    let folded = |path: &Path| path.to_string_lossy().to_lowercase();
    folded(a) == folded(b)
}

/// Canonicalise `path` (up to its deepest existing ancestor) and verify it remains inside `root`.
pub(crate) fn canonicalize_inside(root: &Path, path: &Path) -> Result<PathBuf> {
    if path.as_os_str().is_empty() {
        return Err(Error::ManifestValidation(
            "empty path cannot resolve inside root".to_string(),
        ));
    }
    let canonical_root = std::fs::canonicalize(root)?;
    let Some((mut resolved, tail)) = deepest_existing_canonical(path) else {
        return Err(Error::ManifestValidation(format!(
            "path '{}' escapes root '{}'",
            path.display(),
            canonical_root.display()
        )));
    };
    let mut checked_first_tail = false;
    for component in tail.components() {
        match component {
            Component::Normal(part) => {
                if !checked_first_tail {
                    checked_first_tail = true;
                    let probe = resolved.join(part);
                    if let Ok(meta) = std::fs::symlink_metadata(&probe)
                        && meta.file_type().is_symlink()
                    {
                        return Err(Error::ManifestValidation(format!(
                            "path '{}' traverses an unresolvable symbolic link inside '{}'",
                            path.display(),
                            root.display()
                        )));
                    }
                }
                resolved.push(part);
            }
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(Error::ManifestValidation(format!(
                    "path '{}' contains a disallowed component outside '{}'",
                    path.display(),
                    root.display()
                )));
            }
        }
    }
    if !resolved.starts_with(&canonical_root) {
        return Err(Error::ManifestValidation(format!(
            "path '{}' resolves to '{}', outside '{}'",
            path.display(),
            resolved.display(),
            canonical_root.display()
        )));
    }
    Ok(resolved)
}

/// Collect normalised relative paths for all manifest and target DuckDB databases and their WAL files.
pub(crate) fn excluded_db_paths(manifest: &Manifest) -> BTreeSet<String> {
    let mut excluded = BTreeSet::new();
    for raw in manifest
        .db
        .iter()
        .chain(manifest.targets.values().filter_map(|t| t.db.as_ref()))
    {
        let norm = normalize_declared_path(raw);
        if norm != "." && !norm.is_empty() {
            excluded.insert(format!("{norm}.wal"));
            excluded.insert(norm);
        }
    }
    excluded
}

/// Relative path under a Protocol directory holding arc's recorded staged input entries.
pub(crate) const STAGED_INPUTS_REL_PATH: &str = "build/.arcform/staged-inputs.json";

/// On-disk identity recorded when `arc run --input` stages a declared input slot without
/// copying, so re-runs and subflows distinguish arc-staged entries from user-authored paths.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum StagedInputRecord {
    Symlink {
        target: String,
    },
    #[cfg(unix)]
    Hardlink {
        dev: u64,
        ino: u64,
    },
    #[cfg(not(unix))]
    Hardlink {
        len: u64,
    },
}

impl<'de> serde::Deserialize<'de> for StagedInputRecord {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(serde::Deserialize)]
        #[serde(tag = "kind", rename_all = "snake_case")]
        enum Tagged {
            Symlink {
                target: String,
            },
            #[cfg(unix)]
            Hardlink {
                dev: u64,
                ino: u64,
            },
            #[cfg(not(unix))]
            Hardlink {
                len: u64,
            },
        }

        #[derive(serde::Deserialize)]
        #[serde(untagged)]
        enum AnyRecord {
            LegacySymlink(String),
            Tagged(Tagged),
        }

        match AnyRecord::deserialize(deserializer)? {
            AnyRecord::LegacySymlink(target) => Ok(Self::Symlink { target }),
            AnyRecord::Tagged(Tagged::Symlink { target }) => Ok(Self::Symlink { target }),
            #[cfg(unix)]
            AnyRecord::Tagged(Tagged::Hardlink { dev, ino }) => Ok(Self::Hardlink { dev, ino }),
            #[cfg(not(unix))]
            AnyRecord::Tagged(Tagged::Hardlink { len }) => Ok(Self::Hardlink { len }),
        }
    }
}

/// Read `build/.arcform/staged-inputs.json` under `dir`, returning an empty map if absent,
/// symlink-escaping, or unreadable.
pub(crate) fn read_staged_inputs(dir: &Path) -> BTreeMap<String, StagedInputRecord> {
    let path = dir.join(STAGED_INPUTS_REL_PATH);
    let is_regular = std::fs::symlink_metadata(&path).is_ok_and(|m| m.file_type().is_file());
    if !is_regular || !crate::protocol_files::resolves_inside(dir, &path).unwrap_or(false) {
        return BTreeMap::new();
    }
    std::fs::read_to_string(&path)
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default()
}

/// Atomically persist `build/.arcform/staged-inputs.json` under `dir` (removing it if empty).
pub(crate) fn write_staged_inputs(
    dir: &Path,
    map: &BTreeMap<String, StagedInputRecord>,
) -> Result<()> {
    let path = dir.join(STAGED_INPUTS_REL_PATH);
    if !crate::protocol_files::resolves_inside(dir, &path)? {
        return Err(Error::ManifestValidation(
            "build/.arcform/staged-inputs.json escapes the Protocol directory via a symbolic link"
                .to_string(),
        ));
    }
    if map.is_empty() {
        if std::fs::symlink_metadata(&path).is_ok_and(|m| m.file_type().is_file()) {
            std::fs::remove_file(&path)?;
        }
        return Ok(());
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let body =
        serde_json::to_string_pretty(map).map_err(|e| Error::Io(std::io::Error::other(e)))?;
    let tmp = path.with_file_name(format!(".staged-inputs.tmp.{}", std::process::id()));
    std::fs::write(&tmp, body)?;
    std::fs::rename(&tmp, &path)?;
    Ok(())
}

/// Capture the on-disk identity of a freshly staged input entry at `dest`.
pub(crate) fn record_staged_entry(dest: &Path) -> Result<StagedInputRecord> {
    let meta = std::fs::symlink_metadata(dest)?;
    if meta.file_type().is_symlink() {
        let target = std::fs::read_link(dest)?.to_string_lossy().into_owned();
        return Ok(StagedInputRecord::Symlink { target });
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Ok(StagedInputRecord::Hardlink {
            dev: meta.dev(),
            ino: meta.ino(),
        })
    }
    #[cfg(not(unix))]
    {
        Ok(StagedInputRecord::Hardlink { len: meta.len() })
    }
}

/// Whether `dest` is a symbolic link whose target matches the recorded `Symlink` entry
/// for `slot` in `staged_map`.
pub(crate) fn is_recorded_staged_symlink(
    staged_map: &BTreeMap<String, StagedInputRecord>,
    slot: &str,
    dest: &Path,
) -> bool {
    let Some(StagedInputRecord::Symlink { target }) = staged_map.get(slot) else {
        return false;
    };
    let Ok(meta) = std::fs::symlink_metadata(dest) else {
        return false;
    };
    meta.file_type().is_symlink()
        && std::fs::read_link(dest)
            .is_ok_and(|link_target| Path::new(target) == link_target.as_path())
}

/// Whether `dest` on disk still matches the entry (symlink or hardlink) recorded for `slot`
/// in `staged_map`.
pub(crate) fn is_recorded_staged_entry(
    staged_map: &BTreeMap<String, StagedInputRecord>,
    slot: &str,
    dest: &Path,
) -> bool {
    let Some(recorded) = staged_map.get(slot) else {
        return false;
    };
    match recorded {
        StagedInputRecord::Symlink { .. } => is_recorded_staged_symlink(staged_map, slot, dest),
        #[cfg(unix)]
        StagedInputRecord::Hardlink { dev, ino } => {
            use std::os::unix::fs::MetadataExt;
            std::fs::symlink_metadata(dest).is_ok_and(|meta| {
                meta.file_type().is_file() && meta.dev() == *dev && meta.ino() == *ino
            })
        }
        #[cfg(not(unix))]
        StagedInputRecord::Hardlink { len } => std::fs::symlink_metadata(dest)
            .is_ok_and(|meta| meta.file_type().is_file() && meta.len() == *len),
    }
}

/// Where `rel` leads when it goes through a symbolic link arc itself made for one of
/// `inputs`, or `None` when no such link is recorded. `rel` is relative to `dir` and
/// normalised. A link inside the input's own folder may not lead out of that folder.
pub(crate) fn resolve_staged_input(
    dir: &Path,
    inputs: &indexmap::IndexMap<String, InputSpec>,
    rel: &str,
) -> Result<Option<PathBuf>> {
    let Some((slot, resolved)) = staged_place(dir, inputs, rel)? else {
        return Ok(None);
    };
    std::fs::metadata(&resolved).map_err(|e| unreadable_input(slot, rel, e))?;
    Ok(Some(resolved))
}

fn unreadable_input(slot: &str, rel: &str, e: std::io::Error) -> Error {
    Error::ManifestValidation(format!("the input `{slot}` cannot be read at '{rel}': {e}"))
}

/// Where `rel` leads as [`resolve_staged_input`] says, with the input it belongs to, whether
/// or not a file is there yet.
pub(crate) fn staged_place<'a>(
    dir: &Path,
    inputs: &'a indexmap::IndexMap<String, InputSpec>,
    rel: &str,
) -> Result<Option<(&'a str, PathBuf)>> {
    let Some((slot, slot_rel)) = inputs.iter().find_map(|(slot, spec)| {
        let slot_rel = normalize_declared_path(&spec.path);
        let named = !slot_rel.is_empty()
            && slot_rel != "."
            && (slot_rel == rel
                || (spec.kind == InputKind::Directory && rel.starts_with(&format!("{slot_rel}/"))));
        named.then_some((slot, slot_rel))
    }) else {
        return Ok(None);
    };
    let slot_path = dir.join(&slot_rel);
    if !crate::protocol_files::resolves_inside(dir, slot_path.parent().unwrap_or(dir))?
        || !is_recorded_staged_symlink(&read_staged_inputs(dir), slot, &slot_path)
    {
        return Ok(None);
    }
    let target = std::fs::canonicalize(&slot_path).map_err(|e| unreadable_input(slot, rel, e))?;
    if rel == slot_rel {
        return Ok(Some((slot, target)));
    }
    let resolved = canonicalize_inside(&target, &target.join(&rel[slot_rel.len() + 1..]))?;
    Ok(Some((slot, resolved)))
}

/// Return the set of normalised relative paths for declared `manifest.inputs` slots
/// whose on-disk entry under `protocol_dir` matches `build/.arcform/staged-inputs.json`
/// (and whose parent directory resolves inside `protocol_dir`).
/// User-planted symlinks are NOT included.
pub(crate) fn recorded_staged_input_paths(
    protocol_dir: &Path,
    manifest: &Manifest,
) -> Result<BTreeSet<String>> {
    if manifest.inputs.is_empty() {
        return Ok(BTreeSet::new());
    }
    let staged_map = read_staged_inputs(protocol_dir);
    if staged_map.is_empty() {
        return Ok(BTreeSet::new());
    }
    let mut paths = BTreeSet::new();
    for (slot, spec) in &manifest.inputs {
        let norm_rel = normalize_declared_path(&spec.path);
        if norm_rel.is_empty() || norm_rel == "." {
            continue;
        }
        let dest = protocol_dir.join(&norm_rel);
        let parent = dest.parent().unwrap_or(protocol_dir);
        if crate::protocol_files::resolves_inside(protocol_dir, parent)?
            && is_recorded_staged_entry(&staged_map, slot, &dest)
        {
            paths.insert(norm_rel);
        }
    }
    Ok(paths)
}

#[derive(Debug, Clone)]
struct ExclusionScope {
    prefix: String,
    excluded_dbs: BTreeSet<String>,
    extra_excluded: BTreeSet<String>,
}

fn is_excluded_within_root(
    rel: &str,
    excluded_dbs: &BTreeSet<String>,
    extra_excluded: &BTreeSet<String>,
) -> bool {
    if rel == "build"
        || rel.starts_with("build/")
        || rel == ".git"
        || rel.starts_with(".git/")
        || rel == crate::history::VERSIONS_FILENAME
    {
        return true;
    }
    if rel.split('/').any(|seg| seg.starts_with(".env")) {
        return true;
    }
    if excluded_dbs.contains(rel) {
        return true;
    }
    extra_excluded.iter().any(|p| {
        rel == p
            || (rel.len() > p.len()
                && rel.starts_with(p.as_str())
                && rel.as_bytes()[p.len()] == b'/')
    })
}

fn is_excluded_in_scopes(rel: &str, scopes: &[ExclusionScope]) -> bool {
    for scope in scopes {
        let local_rel = if scope.prefix.is_empty() {
            Some(rel)
        } else {
            rel.strip_prefix(&scope.prefix)
                .and_then(|rest| rest.strip_prefix('/'))
        };
        if let Some(local) = local_rel
            && !local.is_empty()
            && is_excluded_within_root(local, &scope.excluded_dbs, &scope.extra_excluded)
        {
            return true;
        }
    }
    false
}

/// The folders the recorded steps of the Protocol at `dir` wrote when it was run by
/// itself: outputs, not authored files.
fn unchanged_output_folders(dir: &Path, manifest: &Manifest) -> BTreeSet<String> {
    crate::owned_folder::unchanged_folders(dir, manifest)
        .iter()
        .map(|folder| normalize_declared_path(&folder.to_string_lossy()))
        .collect()
}

/// Read declared `db:` / `targets.*.db` + `.wal` paths, recorded staged inputs and unchanged written folders from a nested
/// regular `arcform.yaml`, if present. Returns `Ok(None)` if no regular `arcform.yaml` exists in `dir`.
fn read_nested_manifest_exclusions(
    dir: &Path,
) -> Result<Option<(BTreeSet<String>, BTreeSet<String>)>> {
    let manifest_path = dir.join(MANIFEST_FILENAME);
    let meta = match std::fs::symlink_metadata(&manifest_path) {
        Ok(meta) => meta,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(Error::Io(e)),
    };
    if !meta.file_type().is_file() {
        return Ok(None);
    }
    let contents = std::fs::read_to_string(&manifest_path).map_err(|e| Error::FileRead {
        path: manifest_path,
        source: e,
    })?;
    let exclusions = match serde_yaml::from_str::<Manifest>(&contents) {
        Ok(nested) => {
            let mut extra = recorded_staged_input_paths(dir, &nested)?;
            extra.extend(unchanged_output_folders(dir, &nested));
            (excluded_db_paths(&nested), extra)
        }
        Err(_) => (BTreeSet::new(), BTreeSet::new()),
    };
    Ok(Some(exclusions))
}

/// Check whether `canon_target` (already inside `canon_source`) hits an exclusion under `canon_source`
/// or any nested Protocol ancestor directory between `canon_source` and `canon_target`.
fn is_excluded_canonical_target(
    canon_source: &Path,
    top_excluded_dbs: &BTreeSet<String>,
    top_extra_excluded: &BTreeSet<String>,
    canon_target: &Path,
) -> Result<bool> {
    let Ok(rel_from_source) = canon_target.strip_prefix(canon_source) else {
        return Ok(false);
    };
    let top_rel = rel_from_source
        .to_string_lossy()
        .replace(std::path::MAIN_SEPARATOR, "/");
    if top_rel.is_empty() {
        return Ok(false);
    }
    if is_excluded_within_root(&top_rel, top_excluded_dbs, top_extra_excluded) {
        return Ok(true);
    }

    let components: Vec<_> = rel_from_source.components().collect();
    let mut anc = canon_source.to_path_buf();
    for (idx, comp) in components
        .iter()
        .enumerate()
        .take(components.len().saturating_sub(1))
    {
        anc.push(comp.as_os_str());
        if let Some((sub_dbs, sub_staged)) = read_nested_manifest_exclusions(&anc)? {
            let sub_rel: PathBuf = components[idx + 1..].iter().collect();
            let sub_rel_str = sub_rel
                .to_string_lossy()
                .replace(std::path::MAIN_SEPARATOR, "/");
            if is_excluded_within_root(&sub_rel_str, &sub_dbs, &sub_staged) {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

fn collect_authored_files(
    canon_source: &Path,
    manifest: &Manifest,
    extra_excluded: &BTreeSet<String>,
) -> Result<Vec<(String, PathBuf)>> {
    let top_excluded_dbs = excluded_db_paths(manifest);
    let mut top_extra_excluded = extra_excluded.clone();
    top_extra_excluded.extend(recorded_staged_input_paths(canon_source, manifest)?);
    top_extra_excluded.extend(unchanged_output_folders(canon_source, manifest));
    let scopes = vec![ExclusionScope {
        prefix: String::new(),
        excluded_dbs: top_excluded_dbs.clone(),
        extra_excluded: top_extra_excluded.clone(),
    }];
    let mut active_dirs = BTreeSet::new();
    active_dirs.insert(canon_source.to_path_buf());
    let mut walk = AuthoredWalk {
        canon_source,
        top_excluded_dbs: &top_excluded_dbs,
        top_extra_excluded: &top_extra_excluded,
        scopes,
        active_dirs,
        files: Vec::new(),
    };
    walk.visit(canon_source, "")?;
    let mut files = walk.files;
    files.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(files)
}

/// The walk [`collect_authored_files`] makes: the exclusions it holds each file to, the
/// folders it is inside, and the files found so far.
struct AuthoredWalk<'a> {
    canon_source: &'a Path,
    top_excluded_dbs: &'a BTreeSet<String>,
    top_extra_excluded: &'a BTreeSet<String>,
    /// The top Protocol's exclusions, then those of each nested one the walk is inside.
    scopes: Vec<ExclusionScope>,
    /// The canonical folders the walk is inside, so a symlink cycle ends.
    active_dirs: BTreeSet<PathBuf>,
    files: Vec<(String, PathBuf)>,
}

impl AuthoredWalk<'_> {
    /// Add the authored files under `dir`, each named from `rel_prefix`.
    fn visit(&mut self, dir: &Path, rel_prefix: &str) -> Result<()> {
        let mut entries: Vec<_> =
            std::fs::read_dir(dir)?.collect::<std::result::Result<Vec<_>, _>>()?;
        entries.sort_by_key(|e| e.file_name());

        for entry in entries {
            let name = entry.file_name().to_string_lossy().into_owned();
            let rel = if rel_prefix.is_empty() {
                name
            } else {
                format!("{rel_prefix}/{name}")
            };
            if is_excluded_in_scopes(&rel, &self.scopes) {
                continue;
            }
            let path = entry.path();
            let sym_meta = std::fs::symlink_metadata(&path)?;
            let effective_path = if sym_meta.file_type().is_symlink() {
                let link_target = std::fs::read_link(&path)
                    .map(|p| p.display().to_string())
                    .unwrap_or_else(|_| "<unreadable>".to_string());
                let canon_target = std::fs::canonicalize(&path).map_err(|e| {
                    Error::ManifestValidation(format!(
                        "authored symlink '{}' -> '{}' cannot be resolved ({e}); \
                         remove or fix the dangling symlink inside '{}'",
                        path.display(),
                        link_target,
                        self.canon_source.display()
                    ))
                })?;
                if !canon_target.starts_with(self.canon_source) {
                    return Err(Error::ManifestValidation(format!(
                        "authored symlink '{}' -> '{}' resolves to '{}', outside '{}'",
                        path.display(),
                        link_target,
                        canon_target.display(),
                        self.canon_source.display()
                    )));
                }
                if is_excluded_canonical_target(
                    self.canon_source,
                    self.top_excluded_dbs,
                    self.top_extra_excluded,
                    &canon_target,
                )? {
                    continue;
                }
                canon_target
            } else {
                path
            };

            let meta = std::fs::metadata(&effective_path)?;
            if meta.is_dir() {
                let canon_dir = std::fs::canonicalize(&effective_path)?;
                if !canon_dir.starts_with(self.canon_source)
                    || !self.active_dirs.insert(canon_dir.clone())
                {
                    continue;
                }
                let pushed_scope = if let Some((sub_dbs, sub_staged)) =
                    read_nested_manifest_exclusions(&canon_dir)?
                {
                    self.scopes.push(ExclusionScope {
                        prefix: rel.clone(),
                        excluded_dbs: sub_dbs,
                        extra_excluded: sub_staged,
                    });
                    true
                } else {
                    false
                };
                let res = self.visit(&canon_dir, &rel);
                if pushed_scope {
                    self.scopes.pop();
                }
                self.active_dirs.remove(&canon_dir);
                res?;
            } else if meta.is_file() {
                self.files.push((rel, effective_path));
            }
        }
        Ok(())
    }
}

fn clean_work_dir(
    dir: &Path,
    rel_prefix: &str,
    synced_files: &BTreeSet<String>,
    needed_dirs: &BTreeSet<String>,
) -> Result<()> {
    let entries: Vec<_> = std::fs::read_dir(dir)?.collect::<std::result::Result<Vec<_>, _>>()?;
    for entry in entries {
        let name = entry.file_name().to_string_lossy().into_owned();
        let rel = if rel_prefix.is_empty() {
            name
        } else {
            format!("{rel_prefix}/{name}")
        };
        if rel == "build" {
            continue;
        }
        let path = entry.path();
        let meta = std::fs::symlink_metadata(&path)?;
        if meta.file_type().is_symlink() {
            remove_existing_entry(&path, &meta)?;
        } else if meta.file_type().is_dir() {
            if synced_files.contains(&rel) {
                std::fs::remove_dir_all(&path)?;
            } else {
                clean_work_dir(&path, &rel, synced_files, needed_dirs)?;
                if !needed_dirs.contains(&rel) && std::fs::read_dir(&path)?.next().is_none() {
                    std::fs::remove_dir(&path)?;
                }
            }
        } else if !synced_files.contains(&rel) || needed_dirs.contains(&rel) {
            std::fs::remove_file(&path)?;
        }
    }
    Ok(())
}

/// Mirror authored files from `source_dir` into `work_dir`, deleting stale authored entries while
/// preserving `work_dir/build/`.
#[cfg(test)]
pub(crate) fn sync_authored_files(
    source_dir: &Path,
    work_dir: &Path,
    manifest: &Manifest,
) -> Result<()> {
    sync_authored_files_excluding(source_dir, work_dir, manifest, &BTreeSet::new())
}

/// Mirror authored files from `source_dir` into `work_dir`, skipping any normalized top-level
/// relative paths in `extra_excluded` (such as child `inputs:` paths supplied by a parent
/// `run_protocol` step) and deleting stale authored entries while preserving `work_dir/build/`.
pub(crate) fn sync_authored_files_excluding(
    source_dir: &Path,
    work_dir: &Path,
    manifest: &Manifest,
    extra_excluded: &BTreeSet<String>,
) -> Result<()> {
    let canon_source = std::fs::canonicalize(source_dir)?;
    let work_parent = match work_dir.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    let canon_work = if std::fs::symlink_metadata(work_parent).is_ok() {
        canonicalize_inside(work_parent, work_dir)?
    } else {
        let Some((existing_root, _)) = deepest_existing_canonical(work_parent) else {
            return Err(Error::ManifestValidation(format!(
                "work directory '{}' has no existing ancestor",
                work_dir.display()
            )));
        };
        canonicalize_inside(&existing_root, work_dir)?
    };
    let top_excluded_dbs = excluded_db_paths(manifest);
    let empty_extra = BTreeSet::new();
    let work_inside_excluded = canon_work != canon_source
        && canon_work.starts_with(&canon_source)
        && canon_work.strip_prefix(&canon_source).is_ok_and(|rel| {
            let rel_str = rel
                .to_string_lossy()
                .replace(std::path::MAIN_SEPARATOR, "/");
            is_excluded_within_root(&rel_str, &top_excluded_dbs, &empty_extra)
        });
    if canon_source == canon_work
        || canon_source.starts_with(&canon_work)
        || (canon_work.starts_with(&canon_source) && !work_inside_excluded)
    {
        return Err(Error::ManifestValidation(format!(
            "refusing to mirror '{}' into overlapping work directory '{}'",
            canon_source.display(),
            canon_work.display()
        )));
    }
    if let Ok(meta) = std::fs::symlink_metadata(&canon_work)
        && !meta.is_dir()
    {
        return Err(Error::ManifestValidation(format!(
            "work directory '{}' exists and is not a directory",
            canon_work.display()
        )));
    }
    std::fs::create_dir_all(&canon_work)?;

    let norm_extra: BTreeSet<String> = extra_excluded
        .iter()
        .map(|p| normalize_declared_path(p))
        .filter(|p| !p.is_empty() && p != ".")
        .collect();
    let files = collect_authored_files(&canon_source, manifest, &norm_extra)?;
    let mut synced_files = BTreeSet::new();
    let mut needed_dirs = BTreeSet::new();
    for (rel, _) in &files {
        synced_files.insert(rel.clone());
        let mut prefix = String::new();
        let segments: Vec<&str> = rel.split('/').collect();
        for seg in segments.iter().take(segments.len().saturating_sub(1)) {
            if !prefix.is_empty() {
                prefix.push('/');
            }
            prefix.push_str(seg);
            needed_dirs.insert(prefix.clone());
        }
    }

    clean_work_dir(&canon_work, "", &synced_files, &needed_dirs)?;

    for (rel, src_file) in &files {
        let dst_file = canonicalize_inside(&canon_work, &canon_work.join(rel))?;
        if let Some(parent) = dst_file.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let src_meta = std::fs::metadata(src_file)?;
        if let Ok(dst_meta) = std::fs::symlink_metadata(&dst_file) {
            if dst_meta.file_type().is_file()
                && dst_meta.len() == src_meta.len()
                && dst_meta.permissions() == src_meta.permissions()
                && std::fs::read(&dst_file)? == std::fs::read(src_file)?
            {
                continue;
            }
            remove_existing_entry(&dst_file, &dst_meta)?;
        }
        std::fs::copy(src_file, &dst_file)?;
    }

    Ok(())
}

fn is_run_protocol_step(step: &crate::manifest::Step) -> bool {
    step.op
        .as_deref()
        .map(|s| s.split_once('@').map_or(s, |(name, _)| name).trim())
        == Some("run_protocol")
}

/// Compute a deterministic SHA-256 digest over a protocol's authored files and transitive local subflows.
pub(crate) fn hash_authored_tree(
    source_dir: &Path,
    manifest: &Manifest,
    active_path: &mut BTreeSet<PathBuf>,
    depth: usize,
) -> Result<String> {
    let canon_source = std::fs::canonicalize(source_dir)?;
    if !active_path.insert(canon_source.clone()) {
        return Err(Error::ManifestValidation(format!(
            "subflow cycle detected at '{}'",
            canon_source.display()
        )));
    }
    let result = hash_authored_tree_inner(&canon_source, manifest, active_path, depth);
    active_path.remove(&canon_source);
    result
}

fn hash_authored_tree_inner(
    canon_source: &Path,
    manifest: &Manifest,
    active_path: &mut BTreeSet<PathBuf>,
    depth: usize,
) -> Result<String> {
    let files = collect_authored_files(canon_source, manifest, &BTreeSet::new())?;
    let mut hasher = Sha256::new();
    for (rel, path) in &files {
        // arc's record beside a fetched file changes each time its source is asked.
        if crate::ingress_meta::is_sidecar(path) {
            continue;
        }
        let bytes = std::fs::read(path).map_err(|e| Error::FileRead {
            path: path.clone(),
            source: e,
        })?;
        let file_hash = crate::state::content_hash(&bytes);
        hasher.update(rel.as_bytes());
        hasher.update(b"\0");
        hasher.update(file_hash.as_bytes());
        hasher.update(b"\n");
    }

    hasher.update(b"\0subflows\0\n");
    for step in manifest.leaves() {
        if !is_run_protocol_step(step) {
            continue;
        }
        let Some(raw_proto) = step
            .with
            .as_ref()
            .and_then(|v| v.as_mapping())
            .and_then(|m| m.get(serde_yaml::Value::String("protocol".to_string())))
            .and_then(|v| v.as_str())
        else {
            return Err(Error::ManifestValidation(format!(
                "step '{}': run_protocol step is missing string 'with.protocol'",
                step.name
            )));
        };
        // A list's step may name a child for each item, which is not known until the
        // list is read: the name as written stands for it.
        if crate::block::holds_item_value(raw_proto) {
            hasher.update(step.name.as_bytes());
            hasher.update(b"\0");
            hasher.update(raw_proto.as_bytes());
            hasher.update(b"\n");
            continue;
        }
        let proto_ref = parse_protocol_ref(raw_proto)?;
        if let ProtocolRef::Local(rel_proto) = proto_ref {
            if depth >= MAX_SUBFLOW_DEPTH {
                return Err(Error::ManifestValidation(format!(
                    "maximum subflow nesting depth ({MAX_SUBFLOW_DEPTH}) exceeded at step '{}'",
                    step.name
                )));
            }
            let (child_canonical, child_manifest) =
                resolve_local_dir_and_manifest(&rel_proto, canon_source)?;
            if active_path.contains(&child_canonical) {
                return Err(Error::ManifestValidation(format!(
                    "subflow cycle detected: step '{}' in '{}' resolves to '{}', which is already active",
                    step.name,
                    canon_source.display(),
                    child_canonical.display()
                )));
            }
            let child_hash =
                hash_authored_tree(&child_canonical, &child_manifest, active_path, depth + 1)?;
            hasher.update(step.name.as_bytes());
            hasher.update(b"\0");
            hasher.update(child_hash.as_bytes());
            hasher.update(b"\n");
        }
    }

    Ok(format!("{:x}", hasher.finalize()))
}

fn remove_existing_entry(path: &Path, meta: &std::fs::Metadata) -> Result<()> {
    if meta.file_type().is_dir() {
        std::fs::remove_dir_all(path)?;
        return Ok(());
    }
    #[cfg(windows)]
    if meta.file_type().is_symlink() {
        return match std::fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(_) => std::fs::remove_dir(path).map_err(Error::Io),
        };
    }
    std::fs::remove_file(path).map_err(Error::Io)
}

fn create_input_symlink(target: &Path, link: &Path, _is_dir: bool) -> Result<()> {
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(target, link).map_err(Error::Io)
    }
    #[cfg(windows)]
    {
        if _is_dir {
            std::os::windows::fs::symlink_dir(target, link).map_err(Error::Io)
        } else {
            std::os::windows::fs::symlink_file(target, link).map_err(Error::Io)
        }
    }
}

/// Remove a staged file or symbolic link at `path` without following symlinks.
pub(crate) fn remove_staged_path(path: &Path) -> Result<()> {
    let meta = match std::fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(Error::Io(e)),
    };
    if meta.file_type().is_dir() {
        return Ok(());
    }
    #[cfg(windows)]
    if meta.file_type().is_symlink() {
        return match std::fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(_) => std::fs::remove_dir(path).map_err(Error::Io),
        };
    }
    std::fs::remove_file(path).map_err(Error::Io)
}

fn should_fallback_to_symlink(err: &std::io::Error) -> bool {
    matches!(
        err.kind(),
        std::io::ErrorKind::CrossesDevices
            | std::io::ErrorKind::PermissionDenied
            | std::io::ErrorKind::Unsupported
            | std::io::ErrorKind::TooManyLinks
    )
}

fn link_file_with_fallback<F>(canon_src: &Path, dst: &Path, hard_link_fn: F) -> Result<()>
where
    F: FnOnce(&Path, &Path) -> std::io::Result<()>,
{
    match hard_link_fn(canon_src, dst) {
        Ok(()) => Ok(()),
        Err(e) if should_fallback_to_symlink(&e) => create_input_symlink(canon_src, dst, false),
        Err(e) => Err(Error::Io(e)),
    }
}

/// Link an external file or directory input (`src`) into `dst` without copying bytes.
///
/// If `src` and `dst` already resolve to the same canonical path, returns `Ok(())`
/// without unlinking `dst`. Refuses ancestor/descendant overlaps between `src` and `dst`
/// before creating parent directories or unlinking `dst`. When `dst` already exists,
/// removes and replaces it only if `replace_existing` is true; otherwise refuses without
/// touching `dst`. Hardlinks files (falling back to a symlink when hardlinking is
/// cross-device, unsupported, or disallowed) and symlinks directories.
pub(crate) fn link_input_zero_copy(
    src: &Path,
    dst: &Path,
    is_dir: bool,
    replace_existing: bool,
) -> Result<()> {
    let canon_src = std::fs::canonicalize(src)?;
    if let Ok(canon_dst) = std::fs::canonicalize(dst)
        && canon_src == canon_dst
    {
        return Ok(());
    }

    let parent_to_check = match dst.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    if let Some((canon_parent, _)) = deepest_existing_canonical(parent_to_check)
        && canon_parent.starts_with(&canon_src)
    {
        return Err(Error::ManifestValidation(format!(
            "cannot stage input '{}' into '{}': destination sits inside the source directory, \
             which would create a symlink loop",
            src.display(),
            dst.display()
        )));
    }

    let existing_meta = match std::fs::symlink_metadata(dst) {
        Ok(meta) => {
            if !meta.file_type().is_symlink()
                && let Ok(canon_dst) = std::fs::canonicalize(dst)
                && canon_src.starts_with(&canon_dst)
            {
                return Err(Error::ManifestValidation(format!(
                    "cannot stage input '{}' into '{}': source sits inside the existing \
                     destination path that would be removed",
                    src.display(),
                    dst.display()
                )));
            }
            if !replace_existing {
                return Err(Error::ManifestValidation(format!(
                    "cannot stage input '{}' into '{}': destination already exists and was not \
                     staged by arc; move or remove the existing path before overriding it with --input",
                    src.display(),
                    dst.display()
                )));
            }
            Some(meta)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(Error::Io(e)),
    };

    if let Some(meta) = existing_meta {
        remove_existing_entry(dst, &meta)?;
    }

    if let Some(parent) = dst.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }

    if is_dir {
        create_input_symlink(&canon_src, dst, true)?;
    } else {
        link_file_with_fallback(&canon_src, dst, |src_p, dst_p| {
            std::fs::hard_link(src_p, dst_p)
        })?;
    }
    Ok(())
}

fn unique_sibling_path(dst: &Path, prefix: &str) -> Result<PathBuf> {
    let parent = match dst.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let pid = std::process::id();
    for attempt in 0u32..64 {
        let candidate = if attempt == 0 {
            parent.join(format!("{prefix}-{pid}-{nanos}"))
        } else {
            parent.join(format!("{prefix}-{pid}-{nanos}-{attempt}"))
        };
        match std::fs::symlink_metadata(&candidate) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(candidate),
            Ok(_) => continue,
            Err(e) => return Err(Error::Io(e)),
        }
    }
    Err(Error::Io(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        format!(
            "could not allocate unique sibling path under '{}'",
            parent.display()
        ),
    )))
}

fn resolve_output_symlink(root_canon: &Path, from: &Path) -> Result<PathBuf> {
    let link_target = std::fs::read_link(from)
        .map(|p| p.display().to_string())
        .unwrap_or_else(|_| "<unreadable>".to_string());
    let canon = std::fs::canonicalize(from).map_err(|e| {
        Error::ManifestValidation(format!(
            "output directory '{}' contains unresolvable symbolic link '{}' -> '{}' ({e})",
            root_canon.display(),
            from.display(),
            link_target
        ))
    })?;
    if !canon.starts_with(root_canon) {
        return Err(Error::ManifestValidation(format!(
            "output directory '{}' contains escaping symbolic link '{}' -> '{}' (resolves to '{}')",
            root_canon.display(),
            from.display(),
            link_target,
            canon.display()
        )));
    }
    Ok(canon)
}

fn validate_output_dir_symlinks(
    root_canon: &Path,
    dir: &Path,
    active_dirs: &mut BTreeSet<PathBuf>,
) -> Result<()> {
    let mut entries: Vec<_> =
        std::fs::read_dir(dir)?.collect::<std::result::Result<Vec<_>, _>>()?;
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        let from = entry.path();
        let sym_meta = std::fs::symlink_metadata(&from)?;
        let effective = if sym_meta.file_type().is_symlink() {
            resolve_output_symlink(root_canon, &from)?
        } else {
            from
        };
        let meta = std::fs::metadata(&effective)?;
        if meta.is_dir() {
            let canon_dir = std::fs::canonicalize(&effective)?;
            if !active_dirs.insert(canon_dir.clone()) {
                continue;
            }
            let res = validate_output_dir_symlinks(root_canon, &canon_dir, active_dirs);
            active_dirs.remove(&canon_dir);
            res?;
        }
    }
    Ok(())
}

fn copy_dir_recursive(
    root_canon: &Path,
    src: &Path,
    dst: &Path,
    active_dirs: &mut BTreeSet<PathBuf>,
) -> Result<()> {
    std::fs::create_dir_all(dst)?;
    let mut entries: Vec<_> =
        std::fs::read_dir(src)?.collect::<std::result::Result<Vec<_>, _>>()?;
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        let from = entry.path();
        let to = dst.join(entry.file_name());
        let sym_meta = std::fs::symlink_metadata(&from)?;
        let effective = if sym_meta.file_type().is_symlink() {
            resolve_output_symlink(root_canon, &from)?
        } else {
            from
        };
        let meta = std::fs::metadata(&effective)?;
        if meta.is_dir() {
            let canon_dir = std::fs::canonicalize(&effective)?;
            if !active_dirs.insert(canon_dir.clone()) {
                continue;
            }
            let res = copy_dir_recursive(root_canon, &canon_dir, &to, active_dirs);
            active_dirs.remove(&canon_dir);
            res?;
        } else if meta.is_file() {
            std::fs::copy(&effective, &to)?;
        }
    }
    Ok(())
}

fn move_dir_zero_copy(
    src: &Path,
    canon_src: &Path,
    dst: &Path,
    src_sym_meta: &std::fs::Metadata,
) -> Result<()> {
    if !src_sym_meta.file_type().is_symlink() {
        match std::fs::rename(src, dst) {
            Ok(()) => return Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::CrossesDevices => {}
            Err(e) => return Err(Error::Io(e)),
        }
    }
    let staging = unique_sibling_path(dst, ".arc-subflow-stage")?;
    let mut active_dirs = BTreeSet::new();
    active_dirs.insert(canon_src.to_path_buf());
    if let Err(err) = copy_dir_recursive(canon_src, canon_src, &staging, &mut active_dirs) {
        let _ = std::fs::remove_dir_all(&staging);
        return Err(err);
    }
    if let Err(err) = std::fs::rename(&staging, dst) {
        let _ = std::fs::remove_dir_all(&staging);
        return Err(Error::Io(err));
    }
    remove_existing_entry(src, src_sym_meta)
}

fn move_file_zero_copy(src: &Path, dst: &Path, src_sym_meta: &std::fs::Metadata) -> Result<()> {
    if !src_sym_meta.file_type().is_symlink() {
        match std::fs::rename(src, dst) {
            Ok(()) => return Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::CrossesDevices => {}
            Err(e) => return Err(Error::Io(e)),
        }
    }
    let tmp = unique_sibling_path(dst, ".arc-subflow-tmp")?;
    if let Err(err) = std::fs::copy(src, &tmp) {
        let _ = std::fs::remove_file(&tmp);
        return Err(Error::Io(err));
    }
    if let Err(err) = std::fs::rename(&tmp, dst) {
        let _ = std::fs::remove_file(&tmp);
        return Err(Error::Io(err));
    }
    remove_existing_entry(src, src_sym_meta)
}

/// Hand back a produced file or directory (`src`, contained under `src_root`) into the parent
/// destination (`dst`, contained under `dst_root`) without copying when on the same filesystem,
/// falling back across devices cleanly.
pub(crate) fn hand_back_output_zero_copy(
    src_root: &Path,
    src: &Path,
    dst_root: &Path,
    dst: &Path,
    is_dir: bool,
) -> Result<()> {
    let src: PathBuf = src.components().collect();
    let dst: PathBuf = dst.components().collect();
    let src_sym_meta = std::fs::symlink_metadata(&src)?;
    let canon_src = std::fs::canonicalize(&src).map_err(|e| {
        if src_sym_meta.file_type().is_symlink() {
            let target = std::fs::read_link(&src)
                .map(|p| p.display().to_string())
                .unwrap_or_else(|_| "<unreadable>".to_string());
            Error::ManifestValidation(format!(
                "output symlink '{}' -> '{}' cannot be resolved ({e})",
                src.display(),
                target
            ))
        } else {
            Error::Io(e)
        }
    })?;
    canonicalize_inside(src_root, &src)?;
    canonicalize_inside(dst_root, &dst)?;
    let src_meta = std::fs::metadata(&src)?;
    if is_dir && !src_meta.is_dir() {
        return Err(Error::ManifestValidation(format!(
            "expected output directory at '{}', found a file",
            src.display()
        )));
    }
    if !is_dir && !src_meta.is_file() {
        return Err(Error::ManifestValidation(format!(
            "expected output file at '{}', found a directory",
            src.display()
        )));
    }
    if is_dir {
        let mut active_dirs = BTreeSet::new();
        active_dirs.insert(canon_src.clone());
        validate_output_dir_symlinks(&canon_src, &canon_src, &mut active_dirs)?;
    }
    if let Ok(canon_dst) = std::fs::canonicalize(&dst)
        && canon_src == canon_dst
    {
        return Ok(());
    }

    let parent_to_check = match dst.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    if let Some((canon_parent, _)) = deepest_existing_canonical(parent_to_check)
        && canon_parent.starts_with(&canon_src)
    {
        return Err(Error::ManifestValidation(format!(
            "cannot hand back '{}' into '{}': destination sits inside source",
            src.display(),
            dst.display()
        )));
    }

    let existing_meta = match std::fs::symlink_metadata(&dst) {
        Ok(meta) => {
            if !meta.file_type().is_symlink()
                && let Ok(canon_dst) = std::fs::canonicalize(&dst)
                && canon_src.starts_with(&canon_dst)
            {
                return Err(Error::ManifestValidation(format!(
                    "cannot hand back '{}' into '{}': source sits inside destination",
                    src.display(),
                    dst.display()
                )));
            }
            Some(meta)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(Error::Io(e)),
    };

    if let Some(parent) = dst.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }

    let backup = if let Some(ref meta) = existing_meta
        && (is_dir || meta.file_type().is_dir())
    {
        let bak = unique_sibling_path(&dst, ".arc-subflow-bak")?;
        std::fs::rename(&dst, &bak)?;
        Some((bak, meta.clone()))
    } else {
        None
    };

    let move_res = if is_dir {
        move_dir_zero_copy(&src, &canon_src, &dst, &src_sym_meta)
    } else {
        move_file_zero_copy(&src, &dst, &src_sym_meta)
    };

    match move_res {
        Ok(()) => {
            if let Some((bak, meta)) = backup {
                remove_existing_entry(&bak, &meta)?;
            }
            Ok(())
        }
        Err(err) => {
            if let Some((bak, _)) = backup {
                let _ = std::fs::rename(&bak, &dst);
            }
            Err(err)
        }
    }
}

/// Validate subflow recursion depth and cycle membership, returning the updated stack and child depth.
pub(crate) fn check_cycle_and_depth(
    stack_env: Option<&str>,
    depth_env: Option<&str>,
    caller_canonical_id: &str,
    child_canonical_id: &str,
) -> Result<(String, usize)> {
    let current_depth = match depth_env.map(str::trim).filter(|s| !s.is_empty()) {
        Some(raw) => raw.parse::<usize>().map_err(|_| {
            Error::ManifestValidation(format!(
                "invalid {SUBFLOW_DEPTH_ENV} value '{raw}': expected a non-negative integer"
            ))
        })?,
        None => 0,
    };
    if current_depth >= MAX_SUBFLOW_DEPTH {
        return Err(Error::ManifestValidation(format!(
            "maximum subflow nesting depth ({MAX_SUBFLOW_DEPTH}) reached while invoking '{child_canonical_id}'"
        )));
    }

    let mut stack: Vec<String> = match stack_env.filter(|s| !s.is_empty()) {
        Some(raw) => raw
            .split('\x1f')
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect(),
        None => Vec::new(),
    };
    if stack.is_empty() {
        stack.push(caller_canonical_id.to_string());
    } else if stack.last().map(String::as_str) != Some(caller_canonical_id) {
        if let Some(pos) = stack.iter().position(|id| id == caller_canonical_id) {
            let mut chain = stack[pos..].to_vec();
            chain.push(caller_canonical_id.to_string());
            return Err(Error::ManifestValidation(format!(
                "subflow cycle detected: {}",
                chain.join(" -> ")
            )));
        }
        stack.push(caller_canonical_id.to_string());
    }

    if let Some(pos) = stack.iter().position(|id| id == child_canonical_id) {
        let mut chain = stack[pos..].to_vec();
        chain.push(child_canonical_id.to_string());
        return Err(Error::ManifestValidation(format!(
            "subflow cycle detected: {}",
            chain.join(" -> ")
        )));
    }

    stack.push(child_canonical_id.to_string());
    Ok((stack.join("\x1f"), current_depth + 1))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_relative_path_is_followed_from_the_current_folder() {
        let here = std::fs::canonicalize(".").unwrap();
        let trail = follow(Path::new("src/../../no-such-file"));
        assert_eq!(trail.end, Some(here.parent().unwrap().join("no-such-file")));
        assert!(follow(Path::new("src/lib.rs")).end.unwrap().is_file());
    }

    #[test]
    fn a_step_back_out_of_a_missing_folder_leaves_it() {
        let here = std::fs::canonicalize(".").unwrap();
        let trail = follow(Path::new("no-such-folder/../src/lib.rs"));
        assert_eq!(trail.end, Some(here.join("src").join("lib.rs")));
    }

    #[cfg(unix)]
    #[test]
    fn a_link_target_that_starts_with_a_dot_leads_where_it_does_without_one() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().canonicalize().unwrap();
        let link = dir.join("link");
        for (target, end) in [
            ("./q.sql", "q.sql"),
            ("./fresh/q.sql", "fresh/q.sql"),
            ("./../q.sql", "../q.sql"),
        ] {
            std::os::unix::fs::symlink(target, &link).unwrap();
            let end = match end.strip_prefix("../") {
                Some(name) => dir.parent().unwrap().join(name),
                None => dir.join(end),
            };
            let trail = follow(&link);
            assert_eq!(trail.end.unwrap().as_os_str(), end.as_os_str(), "{target}");
            assert_eq!(trail.links, vec![link.clone()], "{target}");
            std::fs::remove_file(&link).unwrap();
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_path_is_followed_through_as_many_links_as_linux_allows_and_no_more() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().canonicalize().unwrap();
        for n in 1..=41 {
            let target = format!("l{}", n - 1);
            std::os::unix::fs::symlink(target, dir.join(format!("l{n}"))).unwrap();
        }
        // `l0` does not exist, and is where the chain ends all the same.
        let trail = follow(&dir.join("l40"));
        assert_eq!(trail.end, Some(dir.join("l0")));
        assert_eq!(trail.links.len(), 40);
        assert_eq!(trail.links[0], dir.join("l40"));
        assert_eq!(follow(&dir.join("l41")).end, None);
    }
    use std::fs;
    use tempfile::tempdir;

    fn write_file(path: &Path, contents: &str) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, contents).unwrap();
    }

    #[test]
    fn parse_protocol_ref_handles_local_and_registry_grammar() {
        assert_eq!(
            parse_protocol_ref("./child").unwrap(),
            ProtocolRef::Local("./child".to_string())
        );
        assert_eq!(
            parse_protocol_ref("../hts_outline").unwrap(),
            ProtocolRef::Local("../hts_outline".to_string())
        );
        assert_eq!(
            parse_protocol_ref("../nested/child_two").unwrap(),
            ProtocolRef::Local("../nested/child_two".to_string())
        );

        assert_eq!(
            parse_protocol_ref("usitc/hts_outline").unwrap(),
            ProtocolRef::Registry {
                namespace: "usitc".to_string(),
                name: "hts_outline".to_string(),
                revision: None,
            }
        );
        assert_eq!(
            parse_protocol_ref("usitc/hts_outline@latest").unwrap(),
            ProtocolRef::Registry {
                namespace: "usitc".to_string(),
                name: "hts_outline".to_string(),
                revision: Some("latest".to_string()),
            }
        );
        assert_eq!(
            parse_protocol_ref("usitc/hts_outline@v1.0.0").unwrap(),
            ProtocolRef::Registry {
                namespace: "usitc".to_string(),
                name: "hts_outline".to_string(),
                revision: Some("v1.0.0".to_string()),
            }
        );
        assert_eq!(
            parse_protocol_ref("usitc/hts_outline@main").unwrap(),
            ProtocolRef::Registry {
                namespace: "usitc".to_string(),
                name: "hts_outline".to_string(),
                revision: Some("main".to_string()),
            }
        );
        let commit_40 = "0123456789abcdef0123456789abcdef01234567";
        assert_eq!(
            parse_protocol_ref(&format!("usitc/hts_outline@{commit_40}")).unwrap(),
            ProtocolRef::Registry {
                namespace: "usitc".to_string(),
                name: "hts_outline".to_string(),
                revision: Some(commit_40.to_string()),
            }
        );

        for invalid in [
            "",
            "   ",
            "./",
            "../",
            "./   ",
            "./child\0bad",
            "/abs/path",
            "hts_outline",
            "a/b/c",
            "/hts",
            "usitc/",
            "USITC/hts",
            "usitc/HTS",
            "usitc/hts-dash",
            "usitc/hts@",
            "usitc/hts@0123456",
            "usitc/hts@0123456789ab",
            "usitc/hts@0123456789abcdef0123456789abcdef0123456",
            "usitc/hts@0123456789ABCDEF0123456789ABCDEF01234567",
            "usitc/hts@0123456789abcdef0123456789abcdef0123456A",
            "usitc/hts@a..b",
            "usitc/hts@a b",
            "usitc/hts@a\tb",
            "usitc/hts@a\nb",
            "usitc/hts@\x01",
            "usitc/hts@-flag",
            "usitc/hts@a~1",
            "usitc/hts@a^1",
            "usitc/hts@a:b",
            "usitc/hts@a@b",
            "usitc/hts@.hidden",
            "usitc/hts@branch.lock",
            "usitc/hts@a//b",
        ] {
            assert!(
                parse_protocol_ref(invalid).is_err(),
                "expected refusal for '{invalid:?}'"
            );
        }
    }

    #[test]
    fn step_workspace_key_prevents_traversal_and_case_collisions() {
        let traversal = step_workspace_key("../../../../tmp/target");
        assert!(!traversal.contains('/'), "{traversal}");
        assert!(!traversal.contains('\\'), "{traversal}");
        assert!(!traversal.contains(".."), "{traversal}");
        assert!(
            traversal
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-'),
            "{traversal}"
        );
        let (_, hex) = traversal.rsplit_once('-').expect("suffix hash");
        assert_eq!(hex.len(), 12, "{traversal}");
        assert!(hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')));

        let upper = step_workspace_key("Step");
        let lower = step_workspace_key("step");
        assert_ne!(upper, lower);
        assert_eq!(upper, step_workspace_key("Step"));

        let dots = step_workspace_key("...");
        assert!(!dots.is_empty() && !dots.contains(".."), "{dots}");
    }

    #[test]
    fn canonicalize_inside_refuses_symlink_escape() {
        let tmp = tempdir().unwrap();
        let root = tmp.path().join("root");
        let outside = tmp.path().join("outside");
        fs::create_dir_all(root.join("real")).unwrap();
        fs::create_dir_all(&outside).unwrap();
        write_file(&outside.join("secret.txt"), "secret");
        write_file(&root.join("real/ok.txt"), "ok");

        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&outside, root.join("escape")).unwrap();
            std::os::unix::fs::symlink(outside.join("missing"), root.join("dangling")).unwrap();
            std::os::unix::fs::symlink(root.join("real"), root.join("alias")).unwrap();
        }

        let canon_root = fs::canonicalize(&root).unwrap();
        assert_eq!(
            canonicalize_inside(&root, &root.join("real/ok.txt")).unwrap(),
            canon_root.join("real/ok.txt")
        );
        assert_eq!(
            canonicalize_inside(&root, &root.join("new_dir/out.parquet")).unwrap(),
            canon_root.join("new_dir/out.parquet")
        );
        assert!(canonicalize_inside(&root, &root.join("missing/../escape")).is_err());
        assert!(canonicalize_inside(&root, &outside.join("secret.txt")).is_err());

        #[cfg(unix)]
        {
            assert!(canonicalize_inside(&root, &root.join("escape")).is_err());
            assert!(canonicalize_inside(&root, &root.join("escape/secret.txt")).is_err());
            assert!(canonicalize_inside(&root, &root.join("escape/new.txt")).is_err());
            assert!(canonicalize_inside(&root, &root.join("dangling")).is_err());
            assert!(canonicalize_inside(&root, &root.join("dangling/sub")).is_err());
            assert_eq!(
                canonicalize_inside(&root, &root.join("alias/ok.txt")).unwrap(),
                canon_root.join("real/ok.txt")
            );
        }
    }

    #[test]
    fn sync_authored_files_mirrors_removes_stale_and_preserves_build_and_excludes_db() {
        let tmp = tempdir().unwrap();
        let src = tmp.path().join("src");
        let work_root = tmp.path().join("work_root");
        let work = work_root.join("work");
        let outside = tmp.path().join("outside");
        fs::create_dir_all(&src).unwrap();
        fs::create_dir_all(&work_root).unwrap();
        fs::create_dir_all(&outside).unwrap();

        let manifest_yaml = "\
name: child
db: ./local.duckdb
targets:
  prod:
    db: data/prod.duckdb
steps:
  - name: model
    sql: models/model.sql
";
        write_file(&src.join("arcform.yaml"), manifest_yaml);
        write_file(&src.join("models/model.sql"), "SELECT 1 AS n;");
        write_file(&src.join("scripts/run.sh"), "#!/bin/sh\necho hi\n");
        write_file(&src.join("build/src_artifact.parquet"), "skip");
        write_file(&src.join(".git/config"), "[core]");
        write_file(&src.join("protocol-versions.jsonl"), "{}\n");
        write_file(&src.join(".env"), "SECRET=1\n");
        write_file(&src.join(".env.local"), "SECRET=2\n");
        write_file(&src.join("nested/.env.staging"), "SECRET=3\n");
        write_file(&src.join("local.duckdb"), "db");
        write_file(&src.join("local.duckdb.wal"), "wal");
        write_file(&src.join("data/prod.duckdb"), "db");
        write_file(&src.join("data/prod.duckdb.wal"), "wal");
        write_file(&outside.join("secret.txt"), "outside");

        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(src.join(".env"), src.join("env_alias.txt")).unwrap();
        }

        // Pre-populate work_dir with preserved build artifacts and stale authored files.
        write_file(&work.join("build/.arcform/state.duckdb"), "preserve-state");
        write_file(&work.join("build/out.parquet"), "preserve-out");
        write_file(&work.join("arcform.yaml"), "stale yaml");
        write_file(&work.join("models/stale.sql"), "SELECT 0;");
        write_file(&work.join("old_dir/old.txt"), "old");

        let manifest: Manifest = serde_yaml::from_str(manifest_yaml).unwrap();
        sync_authored_files(&src, &work, &manifest).unwrap();

        assert_eq!(
            fs::read_to_string(work.join("arcform.yaml")).unwrap(),
            manifest_yaml
        );
        assert_eq!(
            fs::read_to_string(work.join("models/model.sql")).unwrap(),
            "SELECT 1 AS n;"
        );
        assert_eq!(
            fs::read_to_string(work.join("scripts/run.sh")).unwrap(),
            "#!/bin/sh\necho hi\n"
        );
        assert_eq!(
            fs::read_to_string(work.join("build/.arcform/state.duckdb")).unwrap(),
            "preserve-state"
        );
        assert_eq!(
            fs::read_to_string(work.join("build/out.parquet")).unwrap(),
            "preserve-out"
        );

        for absent in [
            "build/src_artifact.parquet",
            ".git",
            "protocol-versions.jsonl",
            ".env",
            ".env.local",
            "nested",
            "local.duckdb",
            "local.duckdb.wal",
            "data/prod.duckdb",
            "data/prod.duckdb.wal",
            "env_alias.txt",
            "models/stale.sql",
            "old_dir",
        ] {
            assert!(
                fs::symlink_metadata(work.join(absent)).is_err(),
                "expected '{absent}' to be absent from work_dir"
            );
        }

        // Overlapping work_dir cases: same dir, ancestor, and non-excluded subdir must fail;
        // a work_dir under an excluded directory such as build/ is allowed.
        assert!(sync_authored_files(&src, &src, &manifest).is_err());
        assert!(sync_authored_files(&src, src.parent().unwrap(), &manifest).is_err());
        assert!(sync_authored_files(&src, &src.join("models/work"), &manifest).is_err());
        let inside_build_work = src.join("build/subflows/work");
        sync_authored_files(&src, &inside_build_work, &manifest).unwrap();
        assert_eq!(
            fs::read_to_string(inside_build_work.join("models/model.sql")).unwrap(),
            "SELECT 1 AS n;"
        );
        assert_eq!(
            fs::read_to_string(src.join("build/src_artifact.parquet")).unwrap(),
            "skip"
        );

        // Escaping work_dir symlink must be refused.
        #[cfg(unix)]
        {
            let bad_work = work_root.join("bad_work");
            std::os::unix::fs::symlink(&outside, &bad_work).unwrap();
            assert!(sync_authored_files(&src, &bad_work, &manifest).is_err());
        }
    }

    #[test]
    fn sync_and_hash_exclude_nested_protocol_build_git_versions_and_dbs() {
        let tmp = tempdir().unwrap();
        let src = tmp.path().join("src");
        let work_root = tmp.path().join("work_root");
        let work = work_root.join("work");
        fs::create_dir_all(&work_root).unwrap();

        let parent_yaml = "\
name: parent
steps:
  - name: step_a
    sql: models/a.sql
";
        let nested_yaml = "\
name: nested_sub
db: local.duckdb
targets:
  prod:
    db: data/prod.duckdb
steps:
  - name: sub_step
    sql: models/sub.sql
";
        write_file(&src.join("arcform.yaml"), parent_yaml);
        write_file(&src.join("models/a.sql"), "SELECT 1;\n");
        write_file(&src.join("sub/arcform.yaml"), nested_yaml);
        write_file(&src.join("sub/models/sub.sql"), "SELECT 10;\n");
        write_file(&src.join("sub/build/out.parquet"), "nested-build-v1");
        write_file(&src.join("sub/.git/HEAD"), "ref: refs/heads/main\n");
        write_file(&src.join("sub/protocol-versions.jsonl"), "{\"v\":1}\n");
        write_file(&src.join("sub/local.duckdb"), "nested-db-v1");
        write_file(&src.join("sub/local.duckdb.wal"), "nested-wal-v1");
        write_file(&src.join("sub/data/prod.duckdb"), "nested-prod-db-v1");
        write_file(&src.join("sub/data/prod.duckdb.wal"), "nested-prod-wal-v1");

        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(src.join("sub"), src.join("alias_sub")).unwrap();
        }

        let manifest: Manifest = serde_yaml::from_str(parent_yaml).unwrap();
        sync_authored_files(&src, &work, &manifest).unwrap();

        assert_eq!(
            fs::read_to_string(work.join("sub/arcform.yaml")).unwrap(),
            nested_yaml
        );
        assert_eq!(
            fs::read_to_string(work.join("sub/models/sub.sql")).unwrap(),
            "SELECT 10;\n"
        );
        for absent in [
            "sub/build",
            "sub/.git",
            "sub/protocol-versions.jsonl",
            "sub/local.duckdb",
            "sub/local.duckdb.wal",
            "sub/data/prod.duckdb",
            "sub/data/prod.duckdb.wal",
            "alias_sub/build",
            "alias_sub/.git",
            "alias_sub/protocol-versions.jsonl",
            "alias_sub/local.duckdb",
            "alias_sub/local.duckdb.wal",
            "alias_sub/data/prod.duckdb",
            "alias_sub/data/prod.duckdb.wal",
        ] {
            assert!(
                fs::symlink_metadata(work.join(absent)).is_err(),
                "expected nested excluded path '{absent}' to be absent from work_dir"
            );
        }

        let mut active = BTreeSet::new();
        let h1 = hash_authored_tree(&src, &manifest, &mut active, 0).unwrap();

        write_file(&src.join("sub/build/out.parquet"), "nested-build-v2");
        write_file(&src.join("sub/.git/HEAD"), "ref: refs/heads/dev\n");
        write_file(&src.join("sub/protocol-versions.jsonl"), "{\"v\":2}\n");
        write_file(&src.join("sub/local.duckdb"), "nested-db-v2");
        write_file(&src.join("sub/local.duckdb.wal"), "nested-wal-v2");
        write_file(&src.join("sub/data/prod.duckdb"), "nested-prod-db-v2");
        write_file(&src.join("sub/data/prod.duckdb.wal"), "nested-prod-wal-v2");

        let h2 = hash_authored_tree(&src, &manifest, &mut active, 0).unwrap();
        assert_eq!(h1, h2);

        write_file(&src.join("sub/models/sub.sql"), "SELECT 99;\n");
        let h3 = hash_authored_tree(&src, &manifest, &mut active, 0).unwrap();
        assert_ne!(h1, h3);
    }

    #[cfg(unix)]
    #[test]
    fn walk_authored_dir_refuses_escaping_and_dangling_symlinks() {
        let tmp = tempdir().unwrap();
        let src = tmp.path().join("src");
        let work_root = tmp.path().join("work_root");
        let work = work_root.join("work");
        let outside = tmp.path().join("outside");
        fs::create_dir_all(&src).unwrap();
        fs::create_dir_all(&work_root).unwrap();
        fs::create_dir_all(&outside).unwrap();

        let manifest_yaml = "\
name: symlink_check
steps:
  - name: s
    sql: models/s.sql
";
        write_file(&src.join("arcform.yaml"), manifest_yaml);
        write_file(&src.join("models/s.sql"), "SELECT 1;\n");
        write_file(&outside.join("secret.txt"), "secret");
        let manifest: Manifest = serde_yaml::from_str(manifest_yaml).unwrap();

        let escape_link = src.join("escape_link.txt");
        std::os::unix::fs::symlink(outside.join("secret.txt"), &escape_link).unwrap();
        let mut active = BTreeSet::new();
        let sync_err = sync_authored_files(&src, &work, &manifest)
            .unwrap_err()
            .to_string();
        assert!(
            sync_err.contains("escape_link.txt") && sync_err.contains("secret.txt"),
            "{sync_err}"
        );
        let hash_err = hash_authored_tree(&src, &manifest, &mut active, 0)
            .unwrap_err()
            .to_string();
        assert!(
            hash_err.contains("escape_link.txt") && hash_err.contains("secret.txt"),
            "{hash_err}"
        );
        fs::remove_file(&escape_link).unwrap();

        let broken_link = src.join("broken_link.sql");
        std::os::unix::fs::symlink("missing_target.sql", &broken_link).unwrap();
        let sync_dangling_err = sync_authored_files(&src, &work, &manifest)
            .unwrap_err()
            .to_string();
        assert!(
            sync_dangling_err.contains("broken_link.sql")
                && sync_dangling_err.contains("missing_target.sql"),
            "{sync_dangling_err}"
        );
        let hash_dangling_err = hash_authored_tree(&src, &manifest, &mut active, 0)
            .unwrap_err()
            .to_string();
        assert!(
            hash_dangling_err.contains("broken_link.sql")
                && hash_dangling_err.contains("missing_target.sql"),
            "{hash_dangling_err}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn walk_authored_dir_skips_recorded_staged_inputs_and_refuses_user_planted_symlinks() {
        let tmp = tempdir().unwrap();
        let src = tmp.path().join("src");
        let work_root = tmp.path().join("work_root");
        let work = work_root.join("work");
        let ext_a = tmp.path().join("ext_a");
        let ext_b = tmp.path().join("ext_b");
        let rogue = tmp.path().join("rogue");
        fs::create_dir_all(&work_root).unwrap();
        write_file(&ext_a.join("parts/p.csv"), "id\n1\n");
        write_file(&ext_a.join("cross.csv"), "id\n10\n");
        write_file(&ext_b.join("parts/p.csv"), "id\n2\n");
        write_file(&rogue.join("secret.txt"), "secret");

        let manifest_yaml = "\
name: staged_child
inputs:
  parts:
    path: data/parts/
    kind: directory
  cross_file:
    path: data/cross.csv
steps:
  - name: s
    sql: models/s.sql
";
        let nested_yaml = "\
name: nested_staged
inputs:
  sub_parts:
    path: data/sub_parts/
    kind: directory
steps:
  - name: ns
    sql: models/ns.sql
";
        write_file(&src.join("arcform.yaml"), manifest_yaml);
        write_file(&src.join("models/s.sql"), "SELECT 1;\n");
        write_file(&src.join("sub/arcform.yaml"), nested_yaml);
        write_file(&src.join("sub/models/ns.sql"), "SELECT 2;\n");

        fs::create_dir_all(src.join("data")).unwrap();
        std::os::unix::fs::symlink(ext_a.join("parts"), src.join("data/parts")).unwrap();
        std::os::unix::fs::symlink(ext_a.join("cross.csv"), src.join("data/cross.csv")).unwrap();
        let mut staged = BTreeMap::new();
        staged.insert(
            "parts".to_string(),
            record_staged_entry(&src.join("data/parts")).unwrap(),
        );
        staged.insert(
            "cross_file".to_string(),
            record_staged_entry(&src.join("data/cross.csv")).unwrap(),
        );
        write_staged_inputs(&src, &staged).unwrap();

        fs::create_dir_all(src.join("sub/data")).unwrap();
        std::os::unix::fs::symlink(ext_a.join("parts"), src.join("sub/data/sub_parts")).unwrap();
        let mut nested_staged = BTreeMap::new();
        nested_staged.insert(
            "sub_parts".to_string(),
            record_staged_entry(&src.join("sub/data/sub_parts")).unwrap(),
        );
        write_staged_inputs(&src.join("sub"), &nested_staged).unwrap();

        let manifest: Manifest = serde_yaml::from_str(manifest_yaml).unwrap();
        let recorded = recorded_staged_input_paths(&src, &manifest).unwrap();
        assert_eq!(
            recorded,
            BTreeSet::from(["data/cross.csv".to_string(), "data/parts".to_string()])
        );

        sync_authored_files(&src, &work, &manifest).unwrap();
        assert!(work.join("models/s.sql").is_file());
        assert!(work.join("sub/models/ns.sql").is_file());
        assert!(fs::symlink_metadata(work.join("data/parts")).is_err());
        assert!(fs::symlink_metadata(work.join("data/cross.csv")).is_err());
        assert!(fs::symlink_metadata(work.join("sub/data/sub_parts")).is_err());

        let mut active = BTreeSet::new();
        let h1 = hash_authored_tree(&src, &manifest, &mut active, 0).unwrap();

        // Re-staging to a different external input keeps the authored-tree hash identical.
        fs::remove_file(src.join("data/parts")).unwrap();
        std::os::unix::fs::symlink(ext_b.join("parts"), src.join("data/parts")).unwrap();
        staged.insert(
            "parts".to_string(),
            record_staged_entry(&src.join("data/parts")).unwrap(),
        );
        write_staged_inputs(&src, &staged).unwrap();
        let h2 = hash_authored_tree(&src, &manifest, &mut active, 0).unwrap();
        assert_eq!(h1, h2);

        // Replacing the staged symlink with an unrecorded user-planted external symlink is refused.
        fs::remove_file(src.join("data/parts")).unwrap();
        std::os::unix::fs::symlink(&rogue, src.join("data/parts")).unwrap();
        assert!(
            !recorded_staged_input_paths(&src, &manifest)
                .unwrap()
                .contains("data/parts")
        );
        let sync_err = sync_authored_files(&src, &work, &manifest)
            .unwrap_err()
            .to_string();
        assert!(
            sync_err.contains("data/parts") && sync_err.contains("rogue"),
            "{sync_err}"
        );
        let hash_err = hash_authored_tree(&src, &manifest, &mut active, 0)
            .unwrap_err()
            .to_string();
        assert!(
            hash_err.contains("data/parts") && hash_err.contains("rogue"),
            "{hash_err}"
        );

        // Restore top-level staged link and verify an unrecorded link in nested sub/ is also refused.
        fs::remove_file(src.join("data/parts")).unwrap();
        std::os::unix::fs::symlink(ext_b.join("parts"), src.join("data/parts")).unwrap();
        fs::remove_file(src.join("sub/data/sub_parts")).unwrap();
        std::os::unix::fs::symlink(&rogue, src.join("sub/data/sub_parts")).unwrap();
        let nested_sync_err = sync_authored_files(&src, &work, &manifest)
            .unwrap_err()
            .to_string();
        assert!(nested_sync_err.contains("sub_parts"), "{nested_sync_err}");
        let nested_hash_err = hash_authored_tree(&src, &manifest, &mut active, 0)
            .unwrap_err()
            .to_string();
        assert!(nested_hash_err.contains("sub_parts"), "{nested_hash_err}");
    }

    #[test]
    fn hash_authored_tree_leaves_fetch_sidecars_out() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("arcform.yaml"), "name: p\nsteps: []\n").unwrap();
        let out = dir.path().join("a.csv");
        std::fs::write(&out, "id\n1\n").unwrap();
        let manifest = Manifest::load(dir.path()).unwrap();
        let hash = || hash_authored_tree(dir.path(), &manifest, &mut BTreeSet::new(), 0).unwrap();
        let bare = hash();
        crate::ingress_meta::write(&out, &crate::ingress_meta::FetchMeta::default()).unwrap();
        assert_eq!(hash(), bare);
        std::fs::write(&out, "id\n2\n").unwrap();
        assert_ne!(hash(), bare);
    }

    #[test]
    fn hash_authored_tree_is_deterministic_transitive_diamond_safe_and_cycle_safe() {
        let tmp = tempdir().unwrap();
        let a = tmp.path().join("a");
        let b = tmp.path().join("b");
        let c = tmp.path().join("c");
        let d = tmp.path().join("d");

        write_file(
            &a.join("arcform.yaml"),
            "\
name: proto_a
steps:
  - name: call_b
    op: run_protocol@1
    with:
      protocol: ../b
",
        );
        write_file(
            &b.join("arcform.yaml"),
            "\
name: proto_b
db: local.duckdb
steps:
  - name: call_c
    op: run_protocol@1
    with:
      protocol: ../c
",
        );
        write_file(
            &c.join("arcform.yaml"),
            "\
name: proto_c
steps:
  - name: leaf
    sql: models/c.sql
",
        );
        write_file(&c.join("models/c.sql"), "SELECT 1 AS v;\n");
        write_file(&b.join("local.duckdb"), "db-v1");
        write_file(&b.join("local.duckdb.wal"), "wal-v1");

        let manifest_a: Manifest =
            serde_yaml::from_str(&fs::read_to_string(a.join("arcform.yaml")).unwrap()).unwrap();

        let mut active = BTreeSet::new();
        let h1 = hash_authored_tree(&a, &manifest_a, &mut active, 0).unwrap();
        assert!(active.is_empty());
        let h2 = hash_authored_tree(&a, &manifest_a, &mut active, 0).unwrap();
        assert_eq!(h1, h2);
        assert_eq!(h1.len(), 64);

        // Editing B's declared db and WAL must NOT change A's hash.
        write_file(&b.join("local.duckdb"), "db-v2-changed");
        write_file(&b.join("local.duckdb.wal"), "wal-v2-changed");
        write_file(&b.join(".env"), "TOKEN=changed");
        write_file(&b.join("build/output.parquet"), "changed");
        let h_after_db = hash_authored_tree(&a, &manifest_a, &mut active, 0).unwrap();
        assert_eq!(h1, h_after_db);

        // Editing C's SQL file MUST change A's hash.
        write_file(&c.join("models/c.sql"), "SELECT 2 AS v;\n");
        let h_after_c = hash_authored_tree(&a, &manifest_a, &mut active, 0).unwrap();
        assert_ne!(h1, h_after_c);

        // Diamond + repeated sibling calls: A -> B -> D, A -> C -> D, and A -> D twice.
        write_file(
            &d.join("arcform.yaml"),
            "\
name: proto_d
steps:
  - name: leaf_d
    sql: models/d.sql
",
        );
        write_file(&d.join("models/d.sql"), "SELECT 42 AS d;\n");
        write_file(
            &b.join("arcform.yaml"),
            "\
name: proto_b
steps:
  - name: call_d
    op: run_protocol@1
    with:
      protocol: ../d
",
        );
        write_file(
            &c.join("arcform.yaml"),
            "\
name: proto_c
steps:
  - name: call_d
    op: run_protocol@1
    with:
      protocol: ../d
",
        );
        write_file(
            &a.join("arcform.yaml"),
            "\
name: proto_a
steps:
  - name: call_b
    op: run_protocol@1
    with:
      protocol: ../b
  - name: call_c
    op: run_protocol@1
    with:
      protocol: ../c
  - name: call_d_1
    op: run_protocol@1
    with:
      protocol: ../d
  - name: call_d_2
    op: run_protocol@1
    with:
      protocol: ../d
",
        );
        let manifest_diamond: Manifest =
            serde_yaml::from_str(&fs::read_to_string(a.join("arcform.yaml")).unwrap()).unwrap();
        let d1 = hash_authored_tree(&a, &manifest_diamond, &mut active, 0).unwrap();
        let d2 = hash_authored_tree(&a, &manifest_diamond, &mut active, 0).unwrap();
        assert_eq!(d1, d2);
        assert!(active.is_empty());

        // True back-edge cycle: A -> B -> A must return Err rather than recursing forever.
        write_file(
            &a.join("arcform.yaml"),
            "\
name: proto_a
steps:
  - name: call_b
    op: run_protocol@1
    with:
      protocol: ../b
",
        );
        write_file(
            &b.join("arcform.yaml"),
            "\
name: proto_b
steps:
  - name: call_a
    op: run_protocol@1
    with:
      protocol: ../a
",
        );
        let manifest_cycle: Manifest =
            serde_yaml::from_str(&fs::read_to_string(a.join("arcform.yaml")).unwrap()).unwrap();
        let err = hash_authored_tree(&a, &manifest_cycle, &mut active, 0)
            .unwrap_err()
            .to_string();
        assert!(err.to_lowercase().contains("cycle"), "{err}");
    }

    #[test]
    fn hand_back_output_replaces_existing_non_empty_directory_without_enotempty() {
        let tmp = tempdir().unwrap();
        let src_dir = tmp.path().join("work/build/parts");
        let dst_dir = tmp.path().join("parent/build/parts");

        write_file(&src_dir.join("new_part.parquet"), "new-bytes");
        write_file(&src_dir.join("sub/nested.parquet"), "nested-new");
        write_file(&dst_dir.join("old_part.parquet"), "old-bytes");
        write_file(&dst_dir.join("old_sub/stale.parquet"), "old-nested");

        hand_back_output_zero_copy(
            &tmp.path().join("work"),
            &src_dir,
            &tmp.path().join("parent"),
            &dst_dir,
            true,
        )
        .unwrap();

        assert_eq!(
            fs::read_to_string(dst_dir.join("new_part.parquet")).unwrap(),
            "new-bytes"
        );
        assert_eq!(
            fs::read_to_string(dst_dir.join("sub/nested.parquet")).unwrap(),
            "nested-new"
        );
        assert!(!dst_dir.join("old_part.parquet").exists());
        assert!(!dst_dir.join("old_sub").exists());
        assert!(!src_dir.exists());

        // No leftover backup directories beside dst_dir.
        let parent_entries: Vec<_> = fs::read_dir(dst_dir.parent().unwrap())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(parent_entries, vec!["parts"]);

        // File hand-back creates missing parents and replaces an existing file cleanly.
        let src_file = tmp.path().join("work/out.csv");
        let dst_file = tmp.path().join("parent/new_nested/out.csv");
        write_file(&src_file, "a,b\n1,2\n");
        hand_back_output_zero_copy(
            &tmp.path().join("work"),
            &src_file,
            &tmp.path().join("parent"),
            &dst_file,
            false,
        )
        .unwrap();
        assert_eq!(fs::read_to_string(&dst_file).unwrap(), "a,b\n1,2\n");
        assert!(!src_file.exists());

        // Missing source fails without removing an existing destination directory.
        let missing_src = tmp.path().join("work/does_not_exist");
        assert!(
            hand_back_output_zero_copy(
                &tmp.path().join("work"),
                &missing_src,
                &tmp.path().join("parent"),
                &dst_dir,
                true,
            )
            .is_err()
        );
        assert_eq!(
            fs::read_to_string(dst_dir.join("new_part.parquet")).unwrap(),
            "new-bytes"
        );
    }

    #[test]
    fn check_cycle_and_depth_detects_cycles_and_depth_cap_16() {
        let (stack, depth) = check_cycle_and_depth(None, None, "A", "B").unwrap();
        assert_eq!(stack, "A\x1fB");
        assert_eq!(depth, 1);

        let (stack2, depth2) = check_cycle_and_depth(Some(&stack), Some("1"), "B", "C").unwrap();
        assert_eq!(stack2, "A\x1fB\x1fC");
        assert_eq!(depth2, 2);

        let err = check_cycle_and_depth(Some(&stack), Some("1"), "B", "A")
            .unwrap_err()
            .to_string();
        assert!(err.contains("A -> B -> A"), "{err}");

        let self_err = check_cycle_and_depth(None, None, "A", "A")
            .unwrap_err()
            .to_string();
        assert!(self_err.contains("A -> A"), "{self_err}");

        // Depth 15 may spawn depth 16, whereas depth 16 refuses spawning depth 17.
        let (_, depth_16) = check_cycle_and_depth(Some(&stack), Some("15"), "B", "C").unwrap();
        assert_eq!(depth_16, 16);

        let cap_err = check_cycle_and_depth(Some(&stack), Some("16"), "B", "C")
            .unwrap_err()
            .to_string();
        assert!(cap_err.contains("16"), "{cap_err}");
    }

    #[test]
    fn registry_resolver_returns_clear_not_enabled_error() {
        let tmp = tempdir().unwrap();
        let parsed = parse_protocol_ref("usitc/hts_outline@v1.0.0").unwrap();
        let err = resolve_protocol(&parsed, tmp.path()).unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("usitc/hts_outline@v1.0.0")
                && (msg.contains("not") || msg.contains("enabled") || msg.contains("implemented")),
            "{msg}"
        );
    }

    #[test]
    fn local_resolver_resolves_canonical_dir_and_hash() {
        let tmp = tempdir().unwrap();
        let caller = tmp.path().join("parent");
        let child = tmp.path().join("child");
        fs::create_dir_all(&caller).unwrap();
        write_file(
            &child.join("arcform.yaml"),
            "name: child\nsteps:\n  - name: s\n    sql: models/s.sql\n",
        );
        write_file(&child.join("models/s.sql"), "SELECT 1;\n");

        let parsed = parse_protocol_ref("../child").unwrap();
        let resolved = resolve_protocol(&parsed, &caller).unwrap();
        let canon_child = fs::canonicalize(&child).unwrap();
        assert_eq!(resolved.source_dir, canon_child);
        assert_eq!(resolved.canonical_id, canon_child.to_string_lossy());
        assert_eq!(resolved.revision, None);
        assert_eq!(resolved.source_hash.len(), 64);
    }

    #[test]
    fn link_input_zero_copy_links_files_and_dirs_and_refuses_overlaps() {
        let tmp = tempdir().unwrap();
        let src_file = tmp.path().join("ext/data.csv");
        let dst_file = tmp.path().join("proto/in/data.csv");
        write_file(&src_file, "x,y\n1,2\n");

        link_input_zero_copy(&src_file, &dst_file, false, false).unwrap();
        assert_eq!(fs::read_to_string(&dst_file).unwrap(), "x,y\n1,2\n");
        // Re-linking the same canonical path is a no-op.
        link_input_zero_copy(&dst_file, &dst_file, false, false).unwrap();
        assert_eq!(fs::read_to_string(&dst_file).unwrap(), "x,y\n1,2\n");

        // Pre-existing file or directory is refused when replace_existing is false.
        let other_file = tmp.path().join("ext/other.csv");
        write_file(&other_file, "x,y\n9,9\n");
        let err_file = link_input_zero_copy(&other_file, &dst_file, false, false)
            .unwrap_err()
            .to_string();
        assert!(
            err_file.contains(&*dst_file.to_string_lossy()),
            "{err_file}"
        );
        assert_eq!(fs::read_to_string(&dst_file).unwrap(), "x,y\n1,2\n");
        // With replace_existing = true, replaces cleanly without touching src_file.
        link_input_zero_copy(&other_file, &dst_file, false, true).unwrap();
        assert_eq!(fs::read_to_string(&dst_file).unwrap(), "x,y\n9,9\n");
        assert_eq!(fs::read_to_string(&src_file).unwrap(), "x,y\n1,2\n");

        let src_dir = tmp.path().join("ext/parts");
        let dst_dir = tmp.path().join("proto/in/parts");
        write_file(&src_dir.join("p.parquet"), "bytes");
        link_input_zero_copy(&src_dir, &dst_dir, true, false).unwrap();
        assert!(
            fs::symlink_metadata(&dst_dir)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(
            fs::read_to_string(dst_dir.join("p.parquet")).unwrap(),
            "bytes"
        );

        let user_dir = tmp.path().join("proto/user_parts");
        write_file(&user_dir.join("keep.txt"), "user-data");
        let err_dir = link_input_zero_copy(&src_dir, &user_dir, true, false)
            .unwrap_err()
            .to_string();
        assert!(err_dir.contains(&*user_dir.to_string_lossy()), "{err_dir}");
        assert_eq!(
            fs::read_to_string(user_dir.join("keep.txt")).unwrap(),
            "user-data"
        );

        // Destination inside source must be refused.
        let nested_dst = src_dir.join("loop");
        assert!(link_input_zero_copy(&src_dir, &nested_dst, true, false).is_err());

        // Source inside existing non-symlink destination must be refused without deleting data.
        let real_dst = tmp.path().join("proto/real");
        let inner_src = real_dst.join("sub");
        write_file(&inner_src.join("keep.csv"), "keep");
        assert!(link_input_zero_copy(&inner_src, &real_dst, true, true).is_err());
        assert_eq!(
            fs::read_to_string(inner_src.join("keep.csv")).unwrap(),
            "keep"
        );
    }

    #[test]
    fn should_fallback_to_symlink_and_link_file_with_fallback_handle_non_exdev_errors() {
        for kind in [
            std::io::ErrorKind::CrossesDevices,
            std::io::ErrorKind::PermissionDenied,
            std::io::ErrorKind::Unsupported,
            std::io::ErrorKind::TooManyLinks,
        ] {
            let err = std::io::Error::new(kind, "hardlink rejected");
            assert!(
                should_fallback_to_symlink(&err),
                "expected fallback for {kind:?}"
            );
        }
        for kind in [
            std::io::ErrorKind::NotFound,
            std::io::ErrorKind::AlreadyExists,
            std::io::ErrorKind::InvalidInput,
        ] {
            let err = std::io::Error::new(kind, "other error");
            assert!(
                !should_fallback_to_symlink(&err),
                "unexpected fallback for {kind:?}"
            );
        }

        let tmp = tempdir().unwrap();
        let src = tmp.path().join("ext/data.csv");
        write_file(&src, "id\n1\n");
        let canon_src = fs::canonicalize(&src).unwrap();

        for (label, kind) in [
            ("eperm", std::io::ErrorKind::PermissionDenied),
            ("enotsup", std::io::ErrorKind::Unsupported),
            ("emlink", std::io::ErrorKind::TooManyLinks),
        ] {
            let dst = tmp.path().join(format!("proto/in/{label}.csv"));
            fs::create_dir_all(dst.parent().unwrap()).unwrap();
            link_file_with_fallback(&canon_src, &dst, |_, _| {
                Err(std::io::Error::new(kind, "hardlink rejected"))
            })
            .unwrap();
            assert!(
                fs::symlink_metadata(&dst).unwrap().file_type().is_symlink(),
                "{label} should stage a symlink"
            );
            assert_eq!(fs::read_to_string(&dst).unwrap(), "id\n1\n");
        }

        let err_dst = tmp.path().join("proto/in/not_found.csv");
        let err = link_file_with_fallback(&canon_src, &err_dst, |_, _| {
            Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "missing parent",
            ))
        })
        .unwrap_err();
        assert!(matches!(err, Error::Io(ref io) if io.kind() == std::io::ErrorKind::NotFound));
        assert!(fs::symlink_metadata(&err_dst).is_err());
    }

    #[test]
    fn sync_authored_files_excluding_skips_overridden_inputs_and_cleans_stale_mirrors() {
        let tmp = tempdir().unwrap();
        let src = tmp.path().join("src");
        let work = tmp.path().join("work");
        let manifest_yaml = "\
name: child
inputs:
  raw:
    path: data/raw.csv
  parts:
    path: data/parts/
    kind: directory
steps:
  - name: s
    command: echo ok
";
        write_file(&src.join("arcform.yaml"), manifest_yaml);
        write_file(&src.join("data/raw.csv"), "sample");
        write_file(&src.join("data/parts/sample.txt"), "sample-part");
        write_file(&src.join("data/keep.txt"), "keep-me");
        // Pre-populate stale mirrored files in work_dir from an un-overridden run.
        write_file(&work.join("data/raw.csv"), "stale-sample");
        write_file(&work.join("data/parts/stale.txt"), "stale-part");

        let manifest: Manifest = serde_yaml::from_str(manifest_yaml).unwrap();
        let extra = BTreeSet::from(["data/raw.csv".to_string(), "data/parts".to_string()]);
        sync_authored_files_excluding(&src, &work, &manifest, &extra).unwrap();

        assert!(!work.join("data/raw.csv").exists());
        assert!(!work.join("data/parts").exists());
        assert_eq!(
            fs::read_to_string(work.join("data/keep.txt")).unwrap(),
            "keep-me"
        );
        // source_dir samples remain completely untouched.
        assert_eq!(
            fs::read_to_string(src.join("data/raw.csv")).unwrap(),
            "sample"
        );
        assert_eq!(
            fs::read_to_string(src.join("data/parts/sample.txt")).unwrap(),
            "sample-part"
        );
    }

    #[cfg(unix)]
    #[test]
    fn hand_back_output_refuses_escaping_and_dangling_symlinks_consistently() {
        let tmp = tempdir().unwrap();
        let work_root = tmp.path().join("work");
        let parent_root = tmp.path().join("parent");
        let outside = tmp.path().join("outside");
        let dst_dir = parent_root.join("build/parts");
        write_file(&outside.join("secret.parquet"), "secret");
        write_file(&dst_dir.join("existing.parquet"), "keep-existing");

        // Directory output containing an escaping symlink must be refused before touching dst.
        let src_escape = work_root.join("build/parts_escape");
        write_file(&src_escape.join("ok.parquet"), "ok");
        std::os::unix::fs::symlink(
            outside.join("secret.parquet"),
            src_escape.join("leak.parquet"),
        )
        .unwrap();
        let escape_err =
            hand_back_output_zero_copy(&work_root, &src_escape, &parent_root, &dst_dir, true)
                .unwrap_err()
                .to_string();
        assert!(
            escape_err.contains("leak.parquet") && escape_err.contains("secret.parquet"),
            "{escape_err}"
        );
        assert_eq!(
            fs::read_to_string(dst_dir.join("existing.parquet")).unwrap(),
            "keep-existing"
        );

        // Top-level symlinked output pointing outside work_root must also be refused.
        let top_escape = work_root.join("build/top_escape.parquet");
        let dst_file = parent_root.join("build/out.parquet");
        write_file(&dst_file, "keep-file");
        std::os::unix::fs::symlink(outside.join("secret.parquet"), &top_escape).unwrap();
        assert!(
            hand_back_output_zero_copy(&work_root, &top_escape, &parent_root, &dst_file, false)
                .is_err()
        );
        assert_eq!(fs::read_to_string(&dst_file).unwrap(), "keep-file");

        // Directory output containing a dangling symlink must also be refused before touching dst.
        let src_dangling = work_root.join("build/parts_dangling");
        write_file(&src_dangling.join("ok.parquet"), "ok");
        std::os::unix::fs::symlink("missing_part.parquet", src_dangling.join("broken.parquet"))
            .unwrap();
        let dangling_err =
            hand_back_output_zero_copy(&work_root, &src_dangling, &parent_root, &dst_dir, true)
                .unwrap_err()
                .to_string();
        assert!(
            dangling_err.contains("broken.parquet")
                && dangling_err.contains("missing_part.parquet"),
            "{dangling_err}"
        );
        assert_eq!(
            fs::read_to_string(dst_dir.join("existing.parquet")).unwrap(),
            "keep-existing"
        );

        // File output that is a dangling symlink must also be refused cleanly.
        let src_file_dangling = work_root.join("build/broken_file.parquet");
        fs::create_dir_all(src_file_dangling.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink("no_such_target.parquet", &src_file_dangling).unwrap();
        let file_err = hand_back_output_zero_copy(
            &work_root,
            &src_file_dangling,
            &parent_root,
            &dst_file,
            false,
        )
        .unwrap_err()
        .to_string();
        assert!(
            file_err.contains("broken_file.parquet") && file_err.contains("no_such_target.parquet"),
            "{file_err}"
        );
        assert_eq!(fs::read_to_string(&dst_file).unwrap(), "keep-file");
    }
}
