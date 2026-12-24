//! `archive_create@1` packs named or matched files into a zip, tar or gzipped tar.
//!
//! The same files give the same bytes on every run and every machine: members are
//! sorted by name, and carry one fixed date and permission rather than the files' own.
//! Matching is the engine's own (`crate::runner::expand_pattern`, then
//! `crate::runner::drop_hidden_matches`, then `crate::ingress_meta::drop_sidecars`), so the files a pattern packs are the ones the
//! engine hashes to tell whether the step is stale.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};

use indexmap::IndexMap;
use serde::Deserialize;
use serde_yaml::Value;

use crate::asset_kind::AssetKind;
use crate::engine::StepOutput;
use crate::error::{Error, Result};
use crate::manifest::{InputKind, InputSpec, Manifest, normalize_declared_path};
use crate::operator::table_cells::{check_relative_path, failed, ready_dest, write_beside};
use crate::operator::{OpAssets, OpContext, Operator, sql_string_literal};
use crate::runner::{component_matches, drop_hidden_matches, expand_pattern};
use crate::subflow::resolve_staged_input;

const NAME: &str = "archive_create";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Format {
    Zip,
    Tar,
    TarGz,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ArchiveCreateConfig {
    /// Files to pack, each a path or a pattern, relative to the Protocol's folder.
    files: Vec<String>,
    /// The archive to write; its ending picks the format.
    dest: String,
    /// Folder the names inside the archive start from. Omitted, the Protocol's folder.
    relative_to: Option<String>,
}

fn is_pattern(path: &str) -> bool {
    path.contains(['*', '?', '['])
}

/// `path` with `/` between its names, or `None` when one is not UTF-8.
fn slashed(path: &Path) -> Option<String> {
    let names: Option<Vec<&str>> = path.iter().map(|name| name.to_str()).collect();
    Some(names?.join("/"))
}

/// Whether `pattern` matches `path`, one component at a time, as `expand_pattern` does.
fn pattern_matches(pattern: &[&str], path: &[&str]) -> bool {
    match (pattern.split_first(), path.split_first()) {
        (None, None) => true,
        (Some((&"**", rest)), _) => {
            pattern_matches(rest, path)
                || path
                    .split_first()
                    .is_some_and(|(_, below)| pattern_matches(pattern, below))
        }
        (Some((head, rest)), Some((name, below))) => {
            component_matches(head, name) && pattern_matches(rest, below)
        }
        _ => false,
    }
}

/// Collect into `rests` each way `pattern` can match `folder` and go on below it: the
/// components left to match there.
fn below_folder<'p>(pattern: &'p [&'p str], folder: &[&str], rests: &mut Vec<&'p [&'p str]>) {
    let Some((head, rest)) = pattern.split_first() else {
        return;
    };
    let Some((name, below)) = folder.split_first() else {
        if !rests.contains(&pattern) {
            rests.push(pattern);
        }
        return;
    };
    if *head == "**" {
        below_folder(rest, folder, rests);
        below_folder(pattern, below, rests);
    } else if component_matches(head, name) {
        below_folder(rest, below, rests);
    }
}

impl ArchiveCreateConfig {
    pub(crate) fn parse(with: &Value) -> Result<Self> {
        let refuse = |message: String| Error::ManifestValidation(format!("{NAME}: {message}"));
        let cfg: Self = serde_yaml::from_value(with.clone())
            .map_err(|e| refuse(format!("invalid `with:` config: {e}")))?;
        if cfg.files.is_empty() {
            return Err(refuse("`files` must name at least one file".into()));
        }
        check_relative_path(NAME, "dest", &cfg.dest)?;
        cfg.format().ok_or_else(|| {
            refuse(format!(
                "`dest` must end in `.zip`, `.tar`, `.tar.gz` or `.tgz`, which picks the format, \
                 not `{}`",
                cfg.dest
            ))
        })?;
        if let Some(folder) = &cfg.relative_to {
            check_relative_path(NAME, "relative_to", folder)?;
        }
        let dest: Vec<&str> = cfg.dest.split('/').collect();
        for file in &cfg.files {
            check_relative_path(NAME, "files", file)?;
            // It would pack the last run's archive, and leave the step stale for good.
            let pattern: Vec<&str> = file.split('/').collect();
            if pattern_matches(&pattern, &dest) {
                return Err(refuse(format!(
                    "`files` names the archive itself: `{file}` matches `{}`; write the archive \
                     to another folder, or match by a narrower pattern",
                    cfg.dest
                )));
            }
        }
        Ok(cfg)
    }

    fn format(&self) -> Option<Format> {
        let dest = &self.dest;
        if dest.ends_with(".zip") {
            Some(Format::Zip)
        } else if dest.ends_with(".tar") {
            Some(Format::Tar)
        } else if dest.ends_with(".tar.gz") || dest.ends_with(".tgz") {
            Some(Format::TarGz)
        } else {
            None
        }
    }

    /// Each file to pack, by its name in the archive. A symbolic link is followed only to
    /// a file in the folder, or where arc itself linked one of the Protocol's `inputs`.
    fn members(
        &self,
        dir: &Path,
        inputs: &IndexMap<String, InputSpec>,
    ) -> Result<BTreeMap<String, PathBuf>> {
        let root = std::fs::canonicalize(dir)
            .map_err(|e| failed(NAME, format!("open {}: {e}", dir.display())))?;
        let base = match &self.relative_to {
            Some(folder) => dir.join(folder),
            None => dir.to_path_buf(),
        };
        self.check_no_input_is_missed(dir, inputs)?;
        let mut members = BTreeMap::new();
        for file in &self.files {
            let found = if is_pattern(file) {
                self.matched(dir, file)?
            } else {
                vec![dir.join(file)]
            };
            if found.is_empty() {
                return Err(failed(NAME, format!("`{file}` matches no file")));
            }
            for path in found {
                let from_dir = path.strip_prefix(dir).unwrap_or(&path);
                let shown = from_dir.display();
                let mut real = std::fs::canonicalize(&path)
                    .map_err(|e| failed(NAME, format!("read {shown}: {e}")))?;
                if !real.starts_with(&root) {
                    let outside = || {
                        failed(
                            NAME,
                            format!("{shown} is a link to a file outside the Protocol's folder"),
                        )
                    };
                    let rel = slashed(from_dir).ok_or_else(outside)?;
                    real = resolve_staged_input(dir, inputs, &rel)
                        .map_err(|e| failed(NAME, e))?
                        .ok_or_else(outside)?;
                }
                if !real.is_file() {
                    return Err(failed(
                        NAME,
                        format!("{shown} is a folder; name what is in it, as `{shown}/**`"),
                    ));
                }
                let below = path.strip_prefix(&base).map_err(|_| {
                    failed(
                        NAME,
                        format!(
                            "{shown} is not under `relative_to`, {}",
                            self.relative_to.as_deref().unwrap_or_default()
                        ),
                    )
                })?;
                let name = slashed(below)
                    .ok_or_else(|| failed(NAME, format!("{shown} has a name that is not UTF-8")))?;
                if name.is_empty() {
                    return Err(failed(
                        NAME,
                        format!("`relative_to` must be a folder, and {shown} is a file"),
                    ));
                }
                members.insert(name, real);
            }
        }
        Ok(members)
    }

    /// Refuse a wildcard that would match files in a folder arc linked for an input, when
    /// no entry of `files` packs them. The engine's matching does not follow a link a
    /// wildcard lands on, so those files would be left out unsaid.
    fn check_no_input_is_missed(
        &self,
        dir: &Path,
        inputs: &IndexMap<String, InputSpec>,
    ) -> Result<()> {
        let hidden = |path: &str| path.split('/').any(|name| name.starts_with('.'));
        let mut linked = Vec::new();
        for spec in inputs.values().filter(|s| s.kind == InputKind::Directory) {
            let folder = normalize_declared_path(&spec.path);
            let link = dir.join(&folder);
            // A link whose folder has gone has no files to miss.
            if std::fs::symlink_metadata(&link).is_ok_and(|m| m.is_symlink())
                && link.is_dir()
                && resolve_staged_input(dir, inputs, &folder)
                    .map_err(|e| failed(NAME, e))?
                    .is_some()
            {
                linked.push(folder);
            }
        }
        if linked.is_empty() {
            return Ok(());
        }
        // A name after a wildcard, as in `**/parts/*.csv`, does follow the link.
        let mut packed = BTreeSet::new();
        for file in &self.files {
            packed.extend(self.matched(dir, file)?);
        }
        for file in self.files.iter().filter(|file| is_pattern(file)) {
            let pattern: Vec<&str> = file.split('/').collect();
            let mut missed = Vec::new();
            for folder in &linked {
                if hidden(folder) && !hidden(file) {
                    continue;
                }
                let components: Vec<&str> = folder.split('/').collect();
                let mut rests = Vec::new();
                below_folder(&pattern, &components, &mut rests);
                for rest in rests {
                    let there = format!("{folder}/{}", rest.join("/"));
                    let files = self.matched(dir, &there)?;
                    if files.iter().any(|path| !packed.contains(path)) {
                        missed.push(format!("`{there}`"));
                    }
                }
            }
            if missed.is_empty() {
                continue;
            }
            let missed = missed.join(" and ");
            // Left in, a pattern that matches nothing else fails the step itself.
            let instead = if self.matched(dir, file)?.is_empty() {
                format!("put {missed} in its place")
            } else {
                format!("add {missed} to `files`")
            };
            return Err(failed(
                NAME,
                format!(
                    "`{file}` does not reach every file it matches in a folder given to the run \
                     as an input, which is a link; {instead}"
                ),
            ));
        }
        Ok(())
    }

    /// The files `pattern` matches, without the hidden ones unless it names one itself:
    /// a `.env` beside the data is not something a `*` should pack. Nor is arc's own record
    /// beside a fetched file, which changes each time its source is asked, unless the
    /// pattern asks for those.
    fn matched(&self, dir: &Path, pattern: &str) -> Result<Vec<PathBuf>> {
        let components: Vec<&str> = pattern.split('/').collect();
        let mut found = Vec::new();
        expand_pattern(dir, &components, &mut found).ok_or_else(|| {
            failed(
                NAME,
                format!("could not list the files `{pattern}` matches"),
            )
        })?;
        drop_hidden_matches(dir, &components, &mut found);
        crate::ingress_meta::drop_sidecars(pattern, &mut found);
        Ok(found)
    }
}

/// Pack `members` into `out`.
fn pack(format: Format, members: &BTreeMap<String, PathBuf>, out: File) -> std::io::Result<()> {
    let out = BufWriter::new(out);
    match format {
        Format::Zip => {
            let mut zip = zip::ZipWriter::new(out);
            for (name, path) in members {
                let mut file = File::open(path)?;
                let options = zip::write::SimpleFileOptions::default()
                    .compression_method(zip::CompressionMethod::Deflated)
                    .last_modified_time(zip::DateTime::default())
                    .unix_permissions(0o644)
                    .large_file(file.metadata()?.len() >= u64::from(u32::MAX));
                zip.start_file(name.as_str(), options)
                    .map_err(std::io::Error::other)?;
                std::io::copy(&mut file, &mut zip)?;
            }
            zip.finish().map_err(std::io::Error::other)?.flush()
        }
        Format::Tar => pack_tar(members, out)?.flush(),
        Format::TarGz => {
            // The gzip header's own date is 0 unless one is given.
            let gzip = flate2::write::GzEncoder::new(out, flate2::Compression::default());
            pack_tar(members, gzip)?.finish()?.flush()
        }
    }
}

fn pack_tar<W: Write>(members: &BTreeMap<String, PathBuf>, out: W) -> std::io::Result<W> {
    let mut tar = tar::Builder::new(out);
    for (name, path) in members {
        let file = File::open(path)?;
        let mut header = tar::Header::new_gnu();
        header.set_size(file.metadata()?.len());
        header.set_mode(0o644);
        header.set_mtime(0);
        header.set_uid(0);
        header.set_gid(0);
        tar.append_data(&mut header, name, file)?;
    }
    tar.into_inner()
}

pub(crate) struct ArchiveCreate;

impl Operator for ArchiveCreate {
    fn name(&self) -> &'static str {
        NAME
    }

    fn version(&self) -> semver::Version {
        semver::Version::new(1, 0, 0)
    }

    fn assets(&self, with: &Value) -> Result<OpAssets> {
        let cfg = ArchiveCreateConfig::parse(with)?;
        let mut assets = OpAssets::default();
        for file in cfg.files {
            let kind = if is_pattern(&file) {
                AssetKind::Pattern
            } else {
                AssetKind::File
            };
            assets.record_reads(file, kind);
        }
        assets.record_produces(cfg.dest, AssetKind::File);
        Ok(assets)
    }

    fn skips_hidden_matches(&self, with: &Value, pattern: &str) -> bool {
        ArchiveCreateConfig::parse(with)
            .is_ok_and(|cfg| cfg.files.iter().any(|file| file.to_lowercase() == pattern))
    }

    /// The engine does not see the files a wildcard misses either, so a step that ran
    /// before an input was given would be skipped rather than refused.
    fn stale_for_inputs(
        &self,
        with: &Value,
        dir: &Path,
        inputs: &IndexMap<String, InputSpec>,
    ) -> bool {
        ArchiveCreateConfig::parse(with)
            .is_ok_and(|cfg| cfg.check_no_input_is_missed(dir, inputs).is_err())
    }

    /// The names the archive would hold and the size of each file, read from the folder.
    fn preview_sql(&self, with: &Value, dir: &Path) -> Result<Option<String>> {
        // A folder with no spec that loads has no inputs, so a link out of it is refused.
        let inputs = Manifest::load(dir)
            .map(|spec| spec.inputs)
            .unwrap_or_default();
        let members = ArchiveCreateConfig::parse(with)?.members(dir, &inputs)?;
        let rows = members
            .iter()
            .map(|(name, path)| {
                let bytes = std::fs::metadata(path)
                    .map_err(|e| failed(NAME, format!("read {name}: {e}")))?
                    .len();
                Ok(format!("({}, {bytes}::BIGINT)", sql_string_literal(name)))
            })
            .collect::<Result<Vec<_>>>()?;
        Ok(Some(format!(
            "SELECT * FROM (VALUES {}) AS members(name, bytes)",
            rows.join(", ")
        )))
    }

    fn run(&self, with: &Value, ctx: &OpContext) -> Result<StepOutput> {
        let cfg = ArchiveCreateConfig::parse(with)?;
        let members = cfg.members(ctx.dir, ctx.parent_inputs)?;
        let format = cfg.format().expect("parse checked the ending");
        let dest = ready_dest(NAME, "dest", ctx.dir, &cfg.dest)?;
        write_beside(NAME, &dest, |part| {
            File::create(part)
                .and_then(|out| pack(format, &members, out))
                .map_err(|e| failed(NAME, format!("write {}: {e}", cfg.dest)))
        })?;
        Ok(StepOutput {
            stderr: format!(
                "{NAME}: packed {} file(s) into {}\n",
                members.len(),
                cfg.dest
            ),
            stdout: None,
            report: None,
            child_run: None,
        })
    }
}

/// What a step with this `with:` acts on, for the tests that hold the schema to it.
#[cfg(test)]
pub(crate) fn plan(with: &Value) -> Result<serde_json::Value> {
    let cfg = ArchiveCreateConfig::parse(with)?;
    Ok(serde_json::json!({
        "files": cfg.files,
        "dest": cfg.dest,
        "relative_to": cfg.relative_to,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(yaml: &str) -> Result<ArchiveCreateConfig> {
        ArchiveCreateConfig::parse(&serde_yaml::from_str(yaml).unwrap())
    }

    fn folder() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        for (path, text) in [
            ("out/b.csv", "id\n2\n"),
            ("out/a.csv", "id\n1\n"),
            ("out/deep/c.csv", ""),
            ("out/.env", "KEY=1"),
            (".hidden/d.csv", "x"),
            ("README.md", "read me"),
        ] {
            let path = dir.path().join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }
        dir
    }

    fn names(yaml: &str, dir: &Path) -> Vec<String> {
        parse(yaml)
            .and_then(|cfg| cfg.members(dir, &IndexMap::new()))
            .unwrap_or_else(|e| panic!("{yaml}: {e}"))
            .into_keys()
            .collect()
    }

    #[test]
    fn files_are_matched_once_each_and_hidden_ones_only_by_name() {
        let dir = folder();
        for (yaml, expected) in [
            (
                "{files: ['out/*', README.md, 'out/a*'], dest: a.zip}",
                vec!["README.md", "out/a.csv", "out/b.csv"],
            ),
            (
                "{files: ['out/**'], dest: a.zip, relative_to: out}",
                vec!["a.csv", "b.csv", "deep/c.csv"],
            ),
            (
                "{files: ['**/*.csv'], dest: a.zip}",
                vec!["out/a.csv", "out/b.csv", "out/deep/c.csv"],
            ),
            (
                "{files: [out/.env, '.hidden/*'], dest: a.zip}",
                vec![".hidden/d.csv", "out/.env"],
            ),
        ] {
            assert_eq!(names(yaml, dir.path()), expected, "{yaml}");
        }
    }

    #[test]
    fn a_pattern_passes_over_the_record_beside_a_fetched_file() {
        let dir = folder();
        let names = |yaml: &str| -> Vec<String> {
            let members = parse(yaml).unwrap().members(dir.path(), &IndexMap::new());
            members.unwrap().into_keys().collect()
        };
        let all = "{files: ['out/*'], dest: a.zip}";
        let before = names(all);
        let meta = crate::ingress_meta::FetchMeta::default();
        crate::ingress_meta::write(&dir.path().join("out/a.csv"), &meta).unwrap();
        assert_eq!(names(all), before);
        assert_eq!(
            names("{files: [out/a.csv.arcmeta], dest: a.zip}"),
            ["out/a.csv.arcmeta"]
        );
        assert_eq!(
            names("{files: ['out/*.arcmeta'], dest: a.zip}"),
            ["out/a.csv.arcmeta"]
        );
    }

    #[test]
    fn what_cannot_be_packed_is_refused() {
        let dir = folder();
        for (yaml, why) in [
            ("{files: [], dest: a.zip}", "at least one"),
            ("{files: [a], dest: a.rar}", "must end in"),
            ("{files: ['../a'], dest: a.zip}", "inside the Protocol"),
            ("{files: [a], dest: /a.zip}", "inside the Protocol"),
            ("{files: ['out/*'], dest: out/a.zip}", "archive itself"),
            ("{files: ['**'], dest: x/a.zip}", "archive itself"),
            ("{files: ['none/*.csv'], dest: a.zip}", "matches no file"),
            ("{files: [none.csv], dest: a.zip}", "none.csv"),
            ("{files: [out], dest: a.zip}", "out/**"),
            (
                "{files: [README.md], dest: a.zip, relative_to: out}",
                "not under `relative_to`",
            ),
            (
                "{files: [README.md], dest: a.zip, relative_to: README.md}",
                "must be a folder",
            ),
        ] {
            let refused = parse(yaml)
                .and_then(|cfg| cfg.members(dir.path(), &IndexMap::new()))
                .unwrap_err()
                .to_string();
            assert!(refused.contains(why), "{yaml}: {refused}");
        }
    }

    /// A link arc made for an input is followed; one to the same folder that arc did not
    /// make is not, nor is one that leads out of the input's own folder.
    #[cfg(unix)]
    #[test]
    fn a_link_is_followed_only_where_arc_linked_an_input() {
        use std::os::unix::fs::symlink;
        let outside = tempfile::tempdir().unwrap();
        let parts = outside.path().join("parts");
        std::fs::create_dir(&parts).unwrap();
        std::fs::write(parts.join("a.csv"), "id\n1\n").unwrap();
        std::fs::write(outside.path().join("private.txt"), "private").unwrap();
        symlink(outside.path().join("private.txt"), parts.join("b.txt")).unwrap();
        let dir = folder();
        std::fs::create_dir(dir.path().join("data")).unwrap();
        for link in ["data/given", "data/planted"] {
            symlink(&parts, dir.path().join(link)).unwrap();
        }
        let more = outside.path().join("more");
        std::fs::create_dir(&more).unwrap();
        std::fs::write(more.join("m.json"), "{}").unwrap();
        std::fs::write(parts.join("p.json"), "{}").unwrap();
        symlink(&more, dir.path().join("data/more")).unwrap();
        symlink(&more, dir.path().join(".in")).unwrap();
        let inputs = Manifest::from_yaml_str(
            "name: p\ninputs:\n  given:\n    path: data/given/\n    kind: directory\n  \
             more:\n    path: data/more/\n    kind: directory\n  \
             hidden:\n    path: .in/\n    kind: directory\n  \
             planted:\n    path: data/planted/\n    kind: directory\nsteps:\n  - name: s\n    \
             command: echo ok\n",
        )
        .unwrap()
        .inputs;
        let made = [
            ("given", "data/given"),
            ("more", "data/more"),
            ("hidden", ".in"),
        ]
        .map(|(slot, link)| {
            let made = crate::subflow::record_staged_entry(&dir.path().join(link)).unwrap();
            (slot.to_string(), made)
        });
        let made = BTreeMap::from(made);
        crate::subflow::write_staged_inputs(dir.path(), &made).unwrap();

        let members = |files: &str| {
            parse(&format!("{{files: [{files}], dest: sent/a.zip}}"))
                .unwrap()
                .members(dir.path(), &inputs)
                .map(|members| members.into_keys().collect::<Vec<_>>())
                .map_err(|e| e.to_string())
        };
        for (files, expected) in [
            ("'data/given/*.csv'", vec!["data/given/a.csv"]),
            ("data/given/a.csv", vec!["data/given/a.csv"]),
            // A name after the wildcard follows the link, and either entry may pack a file.
            ("'**/given/*.csv'", vec!["data/given/a.csv"]),
            (
                "'*/*/*.csv', '**/given/*.csv'",
                vec!["data/given/a.csv", "out/deep/c.csv"],
            ),
            (
                "'*/*/*.csv', data/given/a.csv",
                vec!["data/given/a.csv", "out/deep/c.csv"],
            ),
            (
                "'data/given/*.json', 'data/more/*.json'",
                vec!["data/given/p.json", "data/more/m.json"],
            ),
            // Nothing in the input would match, so nothing is missed.
            ("'**/*.md'", vec!["README.md"]),
        ] {
            assert_eq!(members(files).unwrap(), expected, "{files}");
        }
        for (files, why) in [
            ("'data/planted/*.csv'", "outside the Protocol's folder"),
            ("data/planted/a.csv", "outside the Protocol's folder"),
            ("'data/given/*.txt'", "b.txt' resolves to"),
            ("data/given", "data/given/**"),
            ("'*/*/*.csv'", "add `data/given/*.csv`"),
            (
                "'**/*.csv', '**/*.json', 'data/given/*.csv'",
                "put `data/given/**/*.json` and `data/more/**/*.json` in its place",
            ),
            // Each way to reach a folder is named once, and a hidden one only to a
            // pattern that names what is hidden.
            (
                "'**/**/*.json'",
                "put `data/given/**/*.json` and `data/given/**/**/*.json` and \
                 `data/more/**/*.json` and `data/more/**/**/*.json` in its place",
            ),
            ("'.*/*.json'", "put `.in/*.json` in its place"),
            (
                "'data/*/*.json'",
                "put `data/given/*.json` and `data/more/*.json` in its place",
            ),
        ] {
            let refused = members(files).unwrap_err();
            assert!(refused.contains(why), "{files}: {refused}");
        }

        std::fs::remove_dir_all(&parts).unwrap();
        assert_eq!(members("'*/*/*.csv'").unwrap(), ["out/deep/c.csv"]);
        assert_eq!(members("README.md").unwrap(), ["README.md"]);
    }

    #[cfg(unix)]
    #[test]
    fn a_link_out_of_the_folder_is_not_packed() {
        let outside = tempfile::NamedTempFile::new().unwrap();
        let dir = folder();
        std::os::unix::fs::symlink(outside.path(), dir.path().join("out/z.csv")).unwrap();
        let refused = parse("{files: ['out/*.csv'], dest: a.zip}")
            .unwrap()
            .members(dir.path(), &IndexMap::new())
            .unwrap_err()
            .to_string();
        assert!(refused.contains("outside the Protocol"), "{refused}");
    }

    #[test]
    fn the_same_files_give_the_same_bytes_whatever_their_dates() {
        let (one, two) = (folder(), folder());
        let old = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000_000);
        File::options()
            .write(true)
            .open(two.path().join("out/a.csv"))
            .unwrap()
            .set_modified(old)
            .unwrap();
        for format in [Format::Zip, Format::Tar, Format::TarGz] {
            let bytes = |dir: &Path| {
                let members = parse("{files: ['out/**'], dest: a.zip}")
                    .unwrap()
                    .members(dir, &IndexMap::new())
                    .unwrap();
                let out = dir.join("packed");
                pack(format, &members, File::create(&out).unwrap()).unwrap();
                std::fs::read(out).unwrap()
            };
            assert_eq!(bytes(one.path()), bytes(two.path()), "{format:?}");
        }
    }

    #[test]
    fn the_preview_lists_the_members_and_writes_nothing() {
        let dir = folder();
        let with = serde_yaml::from_str("{files: ['out/*'], dest: sent/a.zip}").unwrap();
        let sql = ArchiveCreate
            .preview_sql(&with, dir.path())
            .unwrap()
            .unwrap();
        let conn = crate::scratch_duckdb::open_in_memory().unwrap();
        let listed: String = conn
            .query_row(
                &format!("SELECT string_agg(name || ':' || bytes, ',') FROM ({sql})"),
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(listed, "out/a.csv:5,out/b.csv:5");
        assert!(!dir.path().join("sent").exists());
    }
}
