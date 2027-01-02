use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use crate::edit::{
    ATTRIBUTES_FILENAME, IGNORE_FILENAME, IgnoreList, MergeRule, write_ignore_list,
    write_merge_rule,
};
use crate::engine::{DuckDbEngine, Engine};
use crate::error::{Error, Result};
use crate::manifest::Manifest;
use crate::registry::transport::GitTarballTransport;
use crate::registry::{RunOptions, cache_root};
use crate::spec::{HistoryKind, HistoryWay, Landing, LocalHistory, PathPart, SpecEdit};
use crate::state::DuckDbStateBackend;
use crate::terminal::{self, VerbTone};

mod assets;
mod commands;
mod run;

pub use commands::{
    AssetsCmd, ChartCmd, ClearCategoryArg, Cli, Commands, DatabaseCmd, EditOp, ExtensionsCmd,
    HistoryCmd, LakeCmd, ObjectCmd, OperationCmd, OperatorCmd, ProtocolCmd, RegistryCmd, ReportCmd,
    RunsCmd, SecretsCmd, SkillsCmd, SqlCmd, StepCmd, StorageCmd, TableCmd, ThemeArg,
};

use assets::dispatch_assets;
use run::{
    PipelineRun, early_scrubber_for_run, enter_protocol_dir, print_preflight,
    run_pipeline_with_scrubber, run_registry_entry,
};

/// Default index URL — points to the (future) meridian-online/registry repo.
/// Override via `$ARCFORM_REGISTRY_INDEX` for testing or contributor mirrors.
const DEFAULT_INDEX_URL: &str =
    "https://raw.githubusercontent.com/meridian-online/registry/main/registry.yaml";

const INDEX_URL_ENV: &str = "ARCFORM_REGISTRY_INDEX";
const VERBOSE_ENV: &str = "ARCFORM_VERBOSE";

/// What [`create_protocol_files`] wrote: the manifest's path, and what became of the
/// ignore list and the attributes file beside it.
#[derive(Debug)]
pub(crate) struct CreatedProtocol {
    pub manifest: PathBuf,
    pub ignore: IgnoreList,
    pub merge_rule: MergeRule,
}

/// Write a new Protocol into `dir`: assemble the manifest value the arguments
/// describe and hand it to the library's creation path — the same gate and the
/// same atomic write every other caller gets. Nothing is written unless the
/// result loads; an existing spec is refused, never overwritten. Prints nothing,
/// so a caller whose standard output is a protocol channel (`arc mcp`) can use it.
pub(crate) fn create_protocol_files(
    dir: &Path,
    name: Option<String>,
    engine: Option<String>,
    db: Option<String>,
    history: &LocalHistory,
) -> Result<CreatedProtocol> {
    let name = match name {
        Some(name) => name,
        None => {
            let name = dir
                .file_name()
                .and_then(|n| n.to_str())
                .map(str::to_string)
                .ok_or_else(|| {
                    Error::ManifestValidation(
                        "cannot derive a protocol name from that directory; pass --name"
                            .to_string(),
                    )
                })?;
            // A name taken from the folder says so, and that --name sets another.
            crate::manifest::check_protocol_name(&name).map_err(|e| match e {
                Error::ManifestValidation(msg) => Error::ManifestValidation(format!(
                    "{msg}; the name was taken from the directory, so pass --name to set one"
                )),
                other => other,
            })?;
            name
        }
    };

    let mut manifest = Manifest::new_project(&name);
    if let Some(engine) = engine {
        manifest.engine = engine;
    }
    if let Some(db) = db {
        manifest.db = Some(db);
    }
    let validated = crate::spec::create_spec(dir, &manifest)?;

    // The new spec's first durable state enters local history at its save
    // boundary. Best-effort by design: the state is also the file itself, so
    // a store that cannot record costs nothing here — and creation, which
    // replaces nothing, must not fail on the safety net's account.
    let _ = history.record_save(dir, validated.text());

    // Written after the spec, so a refused or invalid manifest leaves nothing beside
    // it, and an ignore list the author wrote first is kept. The merge rule joins the
    // attributes file the author may have written first.
    let ignore = write_ignore_list(dir, manifest.db.as_deref(), &[])?;
    let merge_rule = write_merge_rule(dir)?;
    Ok(CreatedProtocol {
        manifest: dir.join(crate::spec::MANIFEST_FILENAME),
        ignore,
        merge_rule,
    })
}

/// Execute the `arc create-protocol` command: [`create_protocol_files`], then say
/// what it wrote.
pub fn create_protocol(
    dir: &Path,
    name: Option<String>,
    engine: Option<String>,
    db: Option<String>,
    history: &LocalHistory,
) -> Result<()> {
    let created = create_protocol_files(dir, name, engine, db, history)?;
    println!(
        "created {} — record steps with `arc sql record`, or edit it with `arc edit-protocol`",
        created.manifest.display()
    );
    if created.ignore == IgnoreList::Written {
        println!("created {}", dir.join(IGNORE_FILENAME).display());
    }
    match created.merge_rule {
        MergeRule::Written => println!("created {}", dir.join(ATTRIBUTES_FILENAME).display()),
        MergeRule::Added => println!(
            "added the log's merge rule to {}",
            dir.join(ATTRIBUTES_FILENAME).display()
        ),
        MergeRule::Kept => {}
    }
    Ok(())
}

/// Execute the `arc edit-protocol` command: turn the op into the library's
/// edit value and hand it to the whole write path on its checkpointed road —
/// apply, validate, checkpoint the state being replaced, write atomically.
/// The CLI's job ends at argument parsing; a refusal (an edit that does not
/// apply, a result the loader rejects, or a checkpoint that cannot land)
/// surfaces here as the error, before the file is touched.
pub fn edit_protocol(dir: &Path, op: EditOp, history: &LocalHistory) -> Result<()> {
    edit_protocol_files(dir, op, history)?;
    println!(
        "edited {}",
        dir.join(crate::spec::MANIFEST_FILENAME).display()
    );
    Ok(())
}

/// The write [`edit_protocol`] makes, without saying anything: a caller whose
/// standard output is a protocol channel (`arc mcp`) uses this one.
pub(crate) fn edit_protocol_files(dir: &Path, op: EditOp, history: &LocalHistory) -> Result<()> {
    let edit = spec_edit_of(op)?;
    crate::spec::edit_spec_with_history(dir, &[edit], history)?;
    Ok(())
}

/// The op as the library's edit value. Pure argument handling: PATH parsing
/// plus a field-for-field mapping — no edit logic lives on this side.
fn spec_edit_of(op: EditOp) -> Result<SpecEdit> {
    Ok(match op {
        EditOp::Replace { path, value } => SpecEdit::Replace {
            path: parse_path(&path)?,
            value,
        },
        EditOp::Rewrite { path, from, to } => SpecEdit::RewriteFragment {
            path: parse_path(&path)?,
            from,
            to,
        },
        EditOp::Add { path, key, value } => SpecEdit::Add {
            path: parse_path(&path)?,
            key,
            value,
        },
        EditOp::Append { path, item } => SpecEdit::Append {
            path: parse_path(&path)?,
            item,
        },
        EditOp::Delete { path } => SpecEdit::Delete {
            path: parse_path(&path)?,
        },
        EditOp::Reorder { path, from, to } => reorder_edit(parse_path(&path)?, &path, &from, &to)?,
        EditOp::SetPackPin {
            pack_id,
            rev,
            sha256,
        } => SpecEdit::SetPackPin {
            pack_id,
            rev,
            sha256,
        },
        EditOp::RemovePackPin { pack_id } => SpecEdit::RemovePackPin { pack_id },
    })
}

/// `reorder`'s FROM and TO as an edit: two indices make a
/// [`SpecEdit::Reorder`], `name=<name>` with `before=<name>` or `after=<name>`
/// a [`SpecEdit::Move`]. A name with an index is refused: an index destination
/// shifts when another writer moves a step, which naming the step to move was
/// meant to rule out, and an index to move cannot be pinned by a name.
fn reorder_edit(path: Vec<PathPart>, raw: &str, from: &str, to: &str) -> Result<SpecEdit> {
    let refused = |detail: String| Error::EditTarget {
        path: raw.to_string(),
        detail,
    };
    let named = |value: &str, prefix: &str| -> Result<Option<String>> {
        match value.strip_prefix(prefix) {
            Some("") => Err(refused(format!("`{prefix}` names no item"))),
            Some(name) => Ok(Some(name.to_string())),
            None => Ok(None),
        }
    };
    if let Some(name) = named(from, "name=")? {
        let landing = if let Some(anchor) = named(to, "before=")? {
            Landing::Before(anchor)
        } else if let Some(anchor) = named(to, "after=")? {
            Landing::After(anchor)
        } else {
            return Err(refused(format!(
                "a step moved by name lands `before=<name>` or `after=<name>`, not {to:?}"
            )));
        };
        return Ok(SpecEdit::Move {
            path,
            name,
            to: landing,
        });
    }
    let from = from.parse().map_err(|_| {
        refused(format!(
            "the item to move {from:?} is not an index or `name=<name>`"
        ))
    })?;
    let to = to.parse().map_err(|_| {
        refused(format!(
            "an item moved by index goes to an index, not {to:?}; name the item to move \
             (`name=<name>`) to place it `before=<name>` or `after=<name>`"
        ))
    })?;
    Ok(SpecEdit::Reorder { path, from, to })
}

/// `steps[2].command` → the write path's address parts; `.` alone is the
/// manifest root (an empty path — only `add` accepts one). `steps[name=load]`
/// is the step named `load`, whatever its index; the name runs to the first
/// `]`, so it may hold a `.`. A path whose syntax does not parse is refused
/// here, before any file is read.
fn parse_path(raw: &str) -> Result<Vec<PathPart>> {
    let syntax = |detail: String| Error::EditTarget {
        path: raw.to_string(),
        detail,
    };
    if raw == "." {
        return Ok(Vec::new());
    }
    if raw.is_empty() {
        return Err(syntax(
            "empty path (use `.` for the manifest root)".to_string(),
        ));
    }
    let mut parts = Vec::new();
    let mut rest = raw;
    loop {
        // One segment: a key, then any number of `[...]`, or brackets alone.
        let key_end = rest.find(['.', '[']).unwrap_or(rest.len());
        let key = &rest[..key_end];
        rest = &rest[key_end..];
        if !key.is_empty() {
            parts.push(PathPart::Key(key.to_string()));
        }
        let mut bracketed = false;
        while let Some(open) = rest.strip_prefix('[') {
            let (inside, tail) = open
                .split_once(']')
                .ok_or_else(|| syntax(format!("unclosed `[` in {rest:?}")))?;
            parts.push(match inside.strip_prefix("name=") {
                Some("") => return Err(syntax("`[name=]` names no item".to_string())),
                Some(name) => PathPart::Named(name.to_string()),
                None => PathPart::Index(inside.parse().map_err(|_| {
                    syntax(format!("index {inside:?} is not a number or `name=<name>`"))
                })?),
            });
            rest = tail;
            bracketed = true;
        }
        if key.is_empty() && !bracketed {
            return Err(syntax("empty path segment".to_string()));
        }
        if rest.is_empty() {
            break;
        }
        rest = rest
            .strip_prefix('.')
            .ok_or_else(|| syntax(format!("unexpected {rest:?} after `]`")))?;
    }
    Ok(parts)
}

/// The path `--file` names: a relative path read from the protocol directory,
/// the way `--dir` scopes everything else a history verb touches. A file outside
/// the Protocol's folder is refused: an absolute path, one with a `..`
/// component, and one that reaches out through a symbolic link.
fn history_file(dir: &Path, file: &Path) -> Result<PathBuf> {
    let outside = || {
        crate::record::refused(format!(
            "--file {} is outside the Protocol folder {}; name a file inside it",
            file.display(),
            dir.display()
        ))
    };
    if !crate::protocol_files::stays_inside_by_name(file) {
        return Err(outside());
    }
    let path = dir.join(file);
    if !crate::protocol_files::resolves_inside(dir, &path)? {
        return Err(outside());
    }
    Ok(path)
}

/// Execute `arc history list`: the recorded states of the spec in `dir`, or
/// given `file` of that one file, oldest first (the newest lands beside the
/// prompt), with the retention policy printed under the entries it governs —
/// a user should never have to hunt for the rules deciding what this command
/// shows. Each state's line ends with the way arc was reached when it was
/// written, or `not recorded` for a state written without one; last, so the
/// columns before it stand where they always have. The policy line says where
/// the snapshots are, and the line after it where the folder's log is.
pub fn history_list(
    dir: &Path,
    file: Option<&Path>,
    history: &LocalHistory,
    out: &mut impl Write,
) -> Result<()> {
    let (subject, noun, entries, restore) = match file {
        None => (
            dir.join(crate::spec::MANIFEST_FILENAME),
            "spec",
            history.entries(dir)?,
            "`arc history restore <id>`".to_string(),
        ),
        Some(file) => {
            let path = history_file(dir, file)?;
            let entries = history.entries_for_file(&path)?;
            let restore = format!("`arc history restore <id> --file {}`", file.display());
            (path, "file", entries, restore)
        }
    };
    if entries.is_empty() {
        writeln!(
            out,
            "no local history for {} yet — entries are recorded as the {noun} is saved or machine-edited",
            subject.display()
        )?;
    } else {
        for entry in &entries {
            writeln!(
                out,
                "{}  {:<10}  {}  {:>7} bytes  {}",
                entry.id,
                kind_word(entry.kind),
                humantime::format_rfc3339_seconds(entry.at),
                entry.bytes,
                entry
                    .way
                    .as_ref()
                    .map_or("not recorded", HistoryWay::as_str),
            )?;
        }
        writeln!(
            out,
            "({} recorded state(s), newest last — {restore} rolls back)",
            entries.len()
        )?;
    }
    writeln!(out, "{}", crate::history::policy_line(history.root()))?;
    writeln!(out, "{}", crate::history::log_place_line(&subject))?;
    Ok(())
}

/// The entries `arc history list --json` prints, and `arc mcp`'s `history_list`
/// returns: a JSON array, oldest first, of `id`, `kind`, `at` (RFC 3339),
/// `bytes` and `way` (`null` for a state written without one) — the spec's, or
/// given `file` that one file's.
pub(crate) fn history_entries_json(
    dir: &Path,
    file: Option<&Path>,
    history: &LocalHistory,
) -> Result<serde_json::Value> {
    let entries = match file {
        None => history.entries(dir)?,
        Some(file) => history.entries_for_file(&history_file(dir, file)?)?,
    };
    Ok(serde_json::Value::Array(
        entries
            .iter()
            .map(|entry| {
                serde_json::json!({
                    "id": entry.id,
                    "kind": kind_word(entry.kind),
                    "at": humantime::format_rfc3339_seconds(entry.at).to_string(),
                    "bytes": entry.bytes,
                    "way": entry.way.as_ref().map(HistoryWay::as_str),
                })
            })
            .collect(),
    ))
}

/// Execute `arc history show`: the exact recorded bytes and nothing else —
/// the output is the historical spec, or given `file` that file's historical
/// text, fit for a diff or a redirect.
pub fn history_show(
    dir: &Path,
    file: Option<&Path>,
    id: &str,
    history: &LocalHistory,
    out: &mut impl Write,
) -> Result<()> {
    let text = history_show_text(dir, file, id, history)?;
    write!(out, "{text}")?;
    Ok(())
}

/// The exact recorded text [`history_show`] prints, without writing to a
/// stream: `arc mcp`'s `history_show` reads through this one so both forms
/// enforce the same `--file` containment rules and entry lookup.
pub(crate) fn history_show_text(
    dir: &Path,
    file: Option<&Path>,
    id: &str,
    history: &LocalHistory,
) -> Result<String> {
    match file {
        None => history.read(dir, id),
        Some(file) => history.read_for_file(&history_file(dir, file)?, id),
    }
}

/// Execute `arc history restore`: roll the spec, or given `file` that one
/// file, back to a recorded state. The library checkpoints the state being
/// replaced first — a restore is a machine write like any other — and the
/// command says so only when there was a file to replace; restoring onto a
/// missing file says the file was created instead. Recovery is byte-faithful rather than gated, so the one thing left to
/// check is whether a restored spec still loads; when it does not, that is
/// said out loud instead of silently handing back a spec `arc run` will
/// refuse. A file that is not the spec is not a spec, and is not asked to
/// load as one.
pub fn history_restore(
    dir: &Path,
    file: Option<&Path>,
    id: &str,
    history: &LocalHistory,
    out: &mut impl Write,
) -> Result<()> {
    let restored = history_restore_files(dir, file, id, history)?;
    let what_happened = if restored.replaced {
        "the replaced state was checkpointed first"
    } else {
        "the file did not exist, so it was created and nothing was checkpointed"
    };
    writeln!(
        out,
        "restored {} to {id} — {what_happened}",
        restored.target.display()
    )?;
    if let Some(e) = restored.load_fault {
        writeln!(out, "note: the restored state does not load as a spec: {e}")?;
    }
    Ok(())
}

/// What [`history_restore_files`] wrote: the file, whether it replaced a file
/// already there (whose text the library checkpointed first), and for a spec
/// that no longer loads, why.
pub(crate) struct Restored {
    pub target: PathBuf,
    pub replaced: bool,
    pub load_fault: Option<Error>,
}

/// The write [`history_restore`] makes, without saying anything: a caller whose
/// standard output is a protocol channel (`arc mcp`) uses this one.
pub(crate) fn history_restore_files(
    dir: &Path,
    file: Option<&Path>,
    id: &str,
    history: &LocalHistory,
) -> Result<Restored> {
    let target = match file {
        None => dir.join(crate::spec::MANIFEST_FILENAME),
        Some(file) => history_file(dir, file)?,
    };
    // What the target holds is checkpointed only when it exists: a restore onto
    // a missing file (an unsaved entry makes that ordinary) replaces nothing.
    let (text, replaced) =
        crate::protocol_files::restore_file_with_history(dir, &target, id, history)?;
    let is_spec = target.file_name() == Some(crate::spec::MANIFEST_FILENAME.as_ref());
    let load_fault = if is_spec {
        Manifest::from_yaml_str(&text).err()
    } else {
        None
    };
    Ok(Restored {
        target,
        replaced,
        load_fault,
    })
}

fn kind_word(kind: HistoryKind) -> &'static str {
    match kind {
        HistoryKind::Save => "save",
        HistoryKind::Checkpoint => "checkpoint",
        HistoryKind::Unsaved => "unsaved",
    }
}

/// Execute the `arc init` command in the current directory.
pub fn init(name: &str) -> Result<()> {
    init_at(name, &PathBuf::from("."))
}

/// Execute the `arc init` command in a given base directory.
/// Separated from `init` for testability — tests pass a tempdir as `base`.
pub fn init_at(name: &str, base: &std::path::Path) -> Result<()> {
    crate::manifest::check_protocol_name(name)?;

    let project_dir = base.join(name);
    if project_dir.exists() {
        return Err(Error::ProjectExists(project_dir));
    }

    fs::create_dir_all(project_dir.join("models"))?;
    fs::create_dir_all(project_dir.join("sources"))?;

    let manifest = Manifest::new_project(name);
    let yaml = serde_yaml::to_string(&manifest).expect("failed to serialize manifest");
    fs::write(project_dir.join("arcform.yaml"), yaml)?;
    write_ignore_list(&project_dir, manifest.db.as_deref(), &[])?;
    write_merge_rule(&project_dir)?;

    println!("Initialized project '{}' with:", name);
    println!("  arcform.yaml");
    println!("  models/");
    println!("  sources/");
    println!("  {IGNORE_FILENAME}");
    println!("  {ATTRIBUTES_FILENAME}");
    println!();
    println!("For a complete, runnable example — SQL + command steps, preconditions,");
    println!("retries, and parameters — see examples/brewtrend in the arcform repo.");

    Ok(())
}

/// Execute `arc test`: run every test (or the one `name`), writing each result to `out` as it
/// finishes, and fail when any test failed.
fn test_protocol(
    dir: &Path,
    name: Option<&str>,
    junit: Option<&Path>,
    out: &mut impl Write,
) -> Result<()> {
    use crate::protocol_test::{Outcome, junit as junit_xml, print_result_styled, run_tests};
    let style = terminal::Style::stdout();
    let start = std::time::Instant::now();
    let mut written = Ok(());
    let (protocol, results) = run_tests(dir, name, |result| {
        if written.is_ok() {
            written = print_result_styled(out, style, result).and_then(|()| out.flush());
        }
    })?;
    written?;
    let failed = results
        .iter()
        .filter(|r| r.outcome != Outcome::Passed)
        .count();
    let passed = results.len() - failed;
    let total = results.len();
    let count_text = format!("{total} {}", if total == 1 { "test" } else { "tests" });
    let extra = format!("{passed} passed, {failed} failed");
    writeln!(
        out,
        "{}",
        terminal::format_summary_line(
            style,
            "Finished",
            &count_text,
            Some(&extra),
            start.elapsed()
        )
    )?;
    if let Some(path) = junit {
        std::fs::write(path, junit_xml(&protocol, &results)).map_err(|e| {
            std::io::Error::new(
                e.kind(),
                format!("cannot write the JUnit file {}: {e}", path.display()),
            )
        })?;
    }
    if failed > 0 {
        return Err(Error::TestsFailed {
            failed,
            total: results.len(),
        });
    }
    Ok(())
}

/// Execute `arc upgrade <name>`: refuse a name off the vetted list before DuckDB is asked
/// anything, check the engine's version as `arc run` does, install and load the build of
/// `name` the community registry serves, and write its SHA-256 as the pin for this DuckDB
/// version and platform through the checkpointed write path. Each refusal comes before the
/// write, so arcform.yaml is as it was; a pin that holds the hash already is not rewritten.
pub fn upgrade_extension(
    dir: &Path,
    name: &str,
    engine: &dyn Engine,
    history: &LocalHistory,
) -> Result<()> {
    let start = std::time::Instant::now();
    let manifest = Manifest::load(dir)?;
    let entry = crate::engine::vetted_extensions()
        .iter()
        .find(|entry| entry.name == name)
        .ok_or_else(|| Error::ExtensionNotVetted {
            name: name.to_string(),
        })?;
    let failed = |reason: String| Error::ExtensionUpgradeFailed {
        name: name.to_string(),
        reason,
    };
    let Some(found) = engine.preflight()?.version else {
        return Err(failed(
            "arc could not read this engine's DuckDB version, which a pin is for".to_string(),
        ));
    };
    let allow_untested = crate::engine::untested_engine_allowed();
    let warnings = crate::runner::check_engine_version(
        Some(&found),
        manifest.engine_version.as_deref(),
        allow_untested,
    )?;
    let vetted_on = crate::engine::unvetted_version_warning(entry, Some(&found));
    for warning in warnings.iter().chain(vetted_on.iter()) {
        terminal::eprintln_warning(warning);
    }
    let platform = engine
        .extension_platform()
        .map_err(|e| failed(e.to_string()))?;
    let served_by = entry.source.description();
    let path = engine
        .force_install_vetted_extension(name, entry.source)
        .map_err(|e| failed(e.to_string()))?
        .ok_or_else(|| {
            failed(format!(
                "DuckDB named no installed file for {name} after installing it"
            ))
        })?;
    let hash = crate::fetch_cache::hash_file(&path).map_err(|e| {
        failed(format!(
            "arc could not read the installed file {}: {e}",
            path.display()
        ))
    })?;

    let version = format!("v{found}");
    let at = format!("{name} on DuckDB {version}, {platform}");
    let spec = dir.join(crate::spec::MANIFEST_FILENAME);
    let old = manifest
        .extensions
        .get(name)
        .and_then(|versions| versions.get(&version))
        .and_then(|platforms| platforms.get(&platform));
    let style = terminal::Style::stdout();
    if old == Some(&hash) {
        let detail = format!(
            "pinned {hash} already, the build {served_by} serves; {} is unchanged",
            spec.display()
        );
        println!(
            "{}",
            terminal::format_verb_line(
                style,
                VerbTone::Skipped,
                "Kept",
                &at,
                Some(&detail),
                Some(start.elapsed()),
            )
        );
        return Ok(());
    }
    let text = fs::read_to_string(&spec).map_err(|e| Error::FileRead {
        path: spec.clone(),
        source: e,
    })?;
    let edits = crate::edit::scalar_edits(&text, &["extensions", name, &version, &platform], &hash);
    crate::spec::edit_spec_with_history(dir, &edits, history)?;
    let detail = match old {
        Some(old) => format!(
            "replaced the pin {old} with {hash}, the build {served_by} serves, in {}",
            spec.display()
        ),
        None => format!(
            "pinned {hash}, the build {served_by} serves, in {}",
            spec.display()
        ),
    };
    println!(
        "{}",
        terminal::format_verb_line(
            style,
            VerbTone::Done,
            "Pinned",
            &at,
            Some(&detail),
            Some(start.elapsed()),
        )
    );
    Ok(())
}

/// The local-history store as every verb of the command line opens it: the
/// conventional root, reached by [`HistoryWay::TERMINAL`], or by the word in
/// `$ARCFORM_HISTORY_WAY` when a caller that runs `arc` sets one. Every version a
/// verb writes — `create-protocol`'s first save, `edit-protocol`'s and
/// `upgrade`'s checkpoint and save, a recording's two, and the checkpoint a
/// restore takes — carries the way from here, so none can name another.
///
/// The handle names the author [`HistoryAuthor::resolve`] finds, starting from the
/// `--author` this process was given. A verb that only reads opens the store with
/// [`open_history_to_read`], so an author setting arc cannot use stops no listing.
///
/// [`HistoryAuthor::resolve`]: crate::author::HistoryAuthor::resolve
fn open_history() -> Result<LocalHistory> {
    let history = open_history_to_read()?;
    Ok(
        match crate::author::HistoryAuthor::resolve(declared_author(), None)? {
            Some(author) => history.authored_by(author),
            None => history,
        },
    )
}

/// The store as [`open_history`] opens it, naming no author: for a verb that
/// writes no version.
fn open_history_to_read() -> Result<LocalHistory> {
    let way = match std::env::var(crate::history::HISTORY_WAY_ENV) {
        Ok(word) if !word.is_empty() => HistoryWay::new(&word).map_err(|e| match e {
            Error::HistoryWay { way, detail } => Error::HistoryWay {
                way,
                detail: format!("{} is set to it; {detail}", crate::history::HISTORY_WAY_ENV),
            },
            other => other,
        })?,
        _ => HistoryWay::TERMINAL,
    };
    Ok(LocalHistory::open_default()?.reached_by(way))
}

/// The `--author` this process was given, set once as [`dispatch`] starts.
static DECLARED_AUTHOR: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();

/// The name `--author` declared for this process, if it declared one.
pub(crate) fn declared_author() -> Option<&'static str> {
    DECLARED_AUTHOR.get().and_then(Option::as_deref)
}

/// CLI dispatch failure carrying an optional [`crate::secrets::SecretScrubber`] so
/// `cli_main` can scrub final terminal diagnostics and `ARC_ERROR_FILE`.
pub(crate) struct CliError {
    pub(crate) error: Error,
    pub(crate) scrubber: Option<crate::secrets::SecretScrubber>,
    pub(crate) exit_code_override: Option<i32>,
    /// True when the command already printed its structured error payload (for example
    /// `arc storage ls --json`) and `cli_main` should exit without printing a second
    /// diagnostic line on stderr.
    pub(crate) silent: bool,
}

/// Dispatch CLI commands.
pub(crate) fn dispatch(cli: Cli) -> std::result::Result<(), Box<CliError>> {
    let mut scrubber: Option<crate::secrets::SecretScrubber> = None;
    let mut exit_code_override: Option<i32> = None;
    let mut silent = false;
    dispatch_inner(cli, &mut scrubber, &mut exit_code_override, &mut silent).map_err(|error| {
        Box::new(CliError {
            error,
            scrubber,
            exit_code_override,
            silent,
        })
    })
}

fn dispatch_inner(
    cli: Cli,
    scrubber_out: &mut Option<crate::secrets::SecretScrubber>,
    exit_code_override: &mut Option<i32>,
    silent_out: &mut bool,
) -> Result<()> {
    let verbose = cli.verbose || std::env::var_os(VERBOSE_ENV).is_some();
    let _ = DECLARED_AUTHOR.set(cli.author.clone());
    match cli.command {
        Commands::Shell {
            command,
            readonly_vars,
        } => std::process::exit(crate::shell::run(&command, &readonly_vars)),
        Commands::Init {
            name,
            from_descriptor,
        } => match from_descriptor {
            Some(path) => crate::bridge::init_from_descriptor(&name, &path),
            None => init(&name),
        },
        Commands::CreateProtocol {
            dir,
            name,
            engine,
            db,
        } => create_protocol(&dir, name, engine, db, &open_history()?),
        Commands::EditProtocol { dir, op } => edit_protocol(&dir, op, &open_history()?),
        Commands::History { cmd } => dispatch_history(cmd),
        Commands::Run {
            dir,
            force,
            params,
            publish,
            target,
            fail_on_warn,
            preflight_assets,
            json,
            download_assets,
            no_download_assets,
            offline,
            verify_assets,
            inputs,
            no_publish,
            no_notify,
            source_dir,
            db,
            secrets_stdin,
            secrets_file,
            secret_updates,
            forwarded_secrets,
            read_only,
            protocol_ref,
        } => {
            if preflight_assets {
                let cli_params = crate::runner::parse_params(&params)?;
                let target = crate::manifest::chosen_target(target);
                enter_protocol_dir(&dir)?;
                let dir = std::env::current_dir()?;
                let report = crate::runner::preflight_assets(
                    &dir,
                    force,
                    &cli_params,
                    target.as_deref(),
                    &read_only,
                )?;
                print_preflight(&report, json, &mut std::io::stdout())
            } else {
                // Read explicit secrets BEFORE `enter_protocol_dir` changes cwd, so a relative
                // `--secrets-file` path resolves from the caller's working directory.
                let secrets_input = if secrets_stdin {
                    Some(crate::secrets::SecretInput::from_stdin()?)
                } else if let Some(ref path) = secrets_file {
                    Some(crate::secrets::SecretInput::from_file(path)?)
                } else {
                    None
                };
                if let Some(ref input) = secrets_input {
                    *scrubber_out = Some(early_scrubber_for_run(input, &forwarded_secrets));
                }
                let assets = crate::runner::AssetRunOptions {
                    download_assets,
                    no_download: no_download_assets || offline,
                    offline,
                    verify_assets,
                };
                let target = crate::manifest::chosen_target(target);
                let overrides = crate::runner::RunOverrides {
                    inputs: Vec::new(),
                    no_publish,
                    no_notify,
                    source_dir,
                    db_override: db,
                    forwarded_secret_names: forwarded_secrets,
                    read_only_connections: read_only,
                    reference: protocol_ref,
                    secret_updates,
                };
                run_pipeline_with_scrubber(
                    &dir,
                    PipelineRun {
                        force,
                        publish,
                        fail_on_warn,
                        raw_params: &params,
                        assets,
                        target: target.as_deref(),
                        raw_inputs: &inputs,
                        overrides,
                        secrets_input,
                    },
                    Some(scrubber_out),
                )
            }
        }
        Commands::Runs { cmd } => dispatch_runs(cmd, &mut std::io::stdout()),
        Commands::Test { name, dir, junit } => test_protocol(
            &dir,
            name.as_deref(),
            junit.as_deref(),
            &mut std::io::stdout(),
        ),
        Commands::Upgrade { name, dir } => {
            upgrade_extension(&dir, &name, &DuckDbEngine, &open_history()?)
        }
        Commands::Registry { cmd } => dispatch_registry(cmd, verbose),
        Commands::Lake { cmd } => dispatch_lake(cmd, &mut std::io::stdout()),
        Commands::Object { cmd } => dispatch_object(cmd, &mut std::io::stdout()),
        Commands::Operation { cmd } => dispatch_operation(cmd, &mut std::io::stdout()),
        Commands::Operator { cmd } => dispatch_operator(cmd, &mut std::io::stdout()),
        Commands::Step { cmd } => dispatch_step(cmd, &mut std::io::stdout()),
        Commands::Sql { cmd } => dispatch_sql(cmd, &mut std::io::stdout()),
        #[cfg(feature = "mcp")]
        Commands::Mcp => crate::mcp::serve(),
        Commands::Protocol { cmd } => {
            dispatch_protocol(cmd, &mut std::io::stdin(), &mut std::io::stdout())
        }
        Commands::Chart { cmd } => dispatch_chart(cmd, &mut std::io::stdout()),
        Commands::Report { cmd } => {
            dispatch_report(cmd, &mut std::io::stdin(), &mut std::io::stdout())
        }
        Commands::Table { cmd } => dispatch_table(cmd, &mut std::io::stdout()),
        Commands::Skills { cmd } => dispatch_skills(cmd, &mut std::io::stdout()),
        Commands::Assets { cmd } => dispatch_assets(cmd, &mut std::io::stdout()),
        Commands::Secrets { cmd } => dispatch_secrets(cmd, &mut std::io::stdout()),
        Commands::Extensions { cmd } => {
            dispatch_extensions(cmd, &mut std::io::stdout(), exit_code_override)
        }
        Commands::Storage { cmd } => dispatch_storage(
            cmd,
            &mut std::io::stdout(),
            scrubber_out,
            exit_code_override,
            silent_out,
        ),
        Commands::Database { cmd } => {
            dispatch_database(cmd, &mut std::io::stdout(), exit_code_override, silent_out)
        }
    }
}

/// Execute an `arc database` verb. An error is exit 1: printed as JSON on stdout
/// under `--json`, and on stderr otherwise. Its message is already scrubbed of
/// every credential.
fn dispatch_database(
    cmd: DatabaseCmd,
    out: &mut impl Write,
    exit_code_override: &mut Option<i32>,
    silent_out: &mut bool,
) -> Result<()> {
    use crate::database::{DatabaseError, DatabaseErrorCode, Limits, QueryIn, Remote, TableRef};

    if let DatabaseCmd::Serve { dir } = cmd {
        return match crate::database::serve::run(dir.as_deref(), out) {
            Ok(()) => Ok(()),
            Err(message) => {
                *exit_code_override = Some(1);
                *silent_out = true;
                Err(Error::Io(std::io::Error::other(message)))
            }
        };
    }

    let (verb, target) = match &cmd {
        DatabaseCmd::Tables { target } => ("tables", target),
        DatabaseCmd::Describe { target, .. } => ("describe", target),
        DatabaseCmd::Sample { target, .. } => ("sample", target),
        DatabaseCmd::Query { target, .. } => ("query", target),
        DatabaseCmd::Serve { .. } => unreachable!(),
    };
    let json = target.json;
    let table = |text: &str| {
        text.parse::<TableRef>()
            .map_err(|reason| DatabaseError::new(DatabaseErrorCode::Refused, reason))
    };
    let answer = (|| -> std::result::Result<String, DatabaseError> {
        // Read before anything else, so the secrets never wait in the pipe.
        let secrets = if target.secrets_stdin {
            Some(
                crate::secrets::SecretInput::from_stdin()
                    .map_err(|e| DatabaseError::new(DatabaseErrorCode::Refused, e.to_string()))?,
            )
        } else {
            None
        };
        // A name arc cannot read is refused before any database is reached for.
        let (asked, also) = match &cmd {
            DatabaseCmd::Tables { .. } | DatabaseCmd::Query { .. } => (None, Vec::new()),
            DatabaseCmd::Describe { table: name, .. } => (Some(table(name)?), Vec::new()),
            DatabaseCmd::Sample {
                table: name, also, ..
            } => (
                Some(table(name)?),
                also.iter()
                    .map(|name| table(name))
                    .collect::<std::result::Result<Vec<_>, _>>()?,
            ),
            DatabaseCmd::Serve { .. } => unreachable!(),
        };
        let opened = crate::database::open_target_with(
            target.connection.as_deref(),
            target.connection_json.as_deref(),
            target.dir.as_deref(),
            secrets,
            match &cmd {
                DatabaseCmd::Sample { seconds, .. } | DatabaseCmd::Query { seconds, .. } => {
                    *seconds
                }
                _ => Limits::default().seconds,
            },
            crate::database::OpenTargetOptions {
                secret_updates: target.secret_updates.as_deref(),
                allow_env_set: true,
                warn_on_rotation: target.secret_updates.is_none(),
                rotated_secret_out: None,
                #[cfg(test)]
                snowflake_oauth_base: None,
                #[cfg(test)]
                assume_snowflake_driver_ready: false,
                #[cfg(test)]
                skip_extension_install: false,
            },
        )?;
        let encode = |value: serde_json::Value| format!("{value:#}");
        let encoded = |value: serde_json::Result<serde_json::Value>| {
            value
                .map(encode)
                .map_err(|e| DatabaseError::new(DatabaseErrorCode::Failed, e.to_string()))
        };
        match (&cmd, asked) {
            (DatabaseCmd::Describe { .. }, Some(asked)) => {
                let described = opened.attached.describe(&asked)?;
                if json {
                    encoded(serde_json::to_value(&described))
                } else {
                    Ok(database_description_text(&described))
                }
            }
            (
                DatabaseCmd::Sample {
                    into,
                    rows,
                    seconds,
                    bytes,
                    ..
                },
                Some(asked),
            ) => {
                let limits = Limits {
                    rows: *rows,
                    seconds: *seconds,
                    bytes: *bytes,
                };
                let sample = opened.attached.sample(&asked, &also, into, &limits)?;
                if json {
                    encoded(serde_json::to_value(&sample))
                } else {
                    Ok(database_sample_text(&sample))
                }
            }
            (
                DatabaseCmd::Query {
                    sql,
                    into,
                    query_in,
                    rows,
                    seconds,
                    bytes,
                    ..
                },
                _,
            ) => {
                let limits = Limits {
                    rows: *rows,
                    seconds: *seconds,
                    bytes: *bytes,
                };
                let sample = match query_in {
                    QueryIn::Database => opened.attached.query(sql, into, &limits)?,
                    QueryIn::DuckDb => opened.attached.query_duckdb(
                        sql,
                        opened.protocol_db.as_deref(),
                        into,
                        &limits,
                    )?,
                };
                if json {
                    encoded(serde_json::to_value(&sample))
                } else {
                    Ok(database_sample_text(&sample))
                }
            }
            _ => {
                let tables = opened.attached.tables()?;
                if json {
                    encoded(serde_json::to_value(&tables).map(|t| serde_json::json!({"tables": t})))
                } else {
                    Ok(database_tables_text(&tables))
                }
            }
        }
    })();
    match answer {
        Ok(text) => {
            writeln!(out, "{}", text.trim_end())?;
            let _ = out.flush();
            Ok(())
        }
        Err(error) => {
            *exit_code_override = Some(1);
            if json {
                // The error as its type writes itself, so a tool reads it back as one.
                let payload = serde_json::to_string(&error)
                    .map_err(|e| Error::Io(std::io::Error::other(e)))?;
                writeln!(out, "{payload}")?;
                let _ = out.flush();
                *silent_out = true;
            }
            Err(Error::Io(std::io::Error::other(format!(
                "database {verb} ({}): {}",
                error.code.as_str(),
                escape_terminal_control(&error.message),
            ))))
        }
    }
}

/// `arc database tables` for a reader: one line a table, its kind, then its row count
/// and size where the database gave them.
fn database_tables_text(tables: &[crate::database::TableEntry]) -> String {
    use crate::database::{TableKind, TableRef};

    if tables.is_empty() {
        return "(no tables)".to_string();
    }
    let names: Vec<String> = tables
        .iter()
        .map(|t| escape_terminal_control(&TableRef::new(t.schema.as_deref(), &t.name).to_string()))
        .collect();
    let width = names.iter().map(|n| n.chars().count()).max().unwrap_or(0);
    let mut out = String::new();
    for (entry, name) in tables.iter().zip(&names) {
        let kind = match entry.kind {
            TableKind::Table => "table",
            TableKind::View => "view",
            TableKind::Collection => "collection",
        };
        let mut line = format!("{name:<width$}  {kind}");
        if let Some(rows) = entry.estimated_rows {
            line.push_str(&format!("  ~{rows} rows"));
        }
        if let Some(bytes) = entry.estimated_bytes {
            line.push_str(&format!("  {}", crate::local_assets::format_bytes(bytes)));
        }
        out.push_str(line.trim_end());
        out.push('\n');
    }
    out
}

/// `arc database describe` for a reader: the columns, then the keys, links and triggers
/// the table has.
fn database_description_text(described: &crate::database::TableDescription) -> String {
    use crate::database::TableRef;

    let safe = |text: &str| escape_terminal_control(text);
    let list = |names: &[String]| names.iter().map(|n| safe(n)).collect::<Vec<_>>().join(", ");
    let percent = |share: f64| format!("{:.0}%", share * 100.0);
    let mut out = format!(
        "{}\n",
        safe(&TableRef::new(described.schema.as_deref(), &described.name).to_string())
    );
    let name_width = described
        .columns
        .iter()
        .map(|c| safe(&c.name).chars().count())
        .max()
        .unwrap_or(0);
    let type_width = described
        .columns
        .iter()
        .map(|c| safe(&c.r#type).chars().count())
        .max()
        .unwrap_or(0);
    for column in &described.columns {
        let mut notes: Vec<String> = Vec::new();
        if column.nullable == Some(false) {
            notes.push("not null".to_string());
        }
        if column.as_text {
            notes.push("read as text".to_string());
        }
        if let Some(stats) = &column.stats {
            if let Some(share) = stats.empty_share {
                notes.push(format!("{} empty", percent(share)));
            }
            if let Some(distinct) = stats.distinct {
                notes.push(format!("~{distinct:.0} distinct"));
            }
            if !stats.common.is_empty() {
                let common: Vec<String> = stats
                    .common
                    .iter()
                    .take(3)
                    .map(|(value, share)| format!("{} {}", safe(value), percent(*share)))
                    .collect();
                notes.push(format!("most common: {}", common.join(", ")));
            }
            if let (Some(min), Some(max)) = (&stats.min, &stats.max) {
                notes.push(format!("from {} to {}", safe(min), safe(max)));
            }
        }
        let line = format!(
            "  {:<name_width$}  {:<type_width$}  {}",
            safe(&column.name),
            safe(&column.r#type),
            notes.join("; ")
        );
        out.push_str(line.trim_end());
        out.push('\n');
    }
    if !described.primary_key.is_empty() {
        out.push_str(&format!("primary key: {}\n", list(&described.primary_key)));
    }
    for key in &described.unique_keys {
        out.push_str(&format!("unique: {}\n", list(key)));
    }
    for key in &described.foreign_keys {
        out.push_str(&format!(
            "points at: {} ({} -> {})\n",
            safe(&key.to),
            list(&key.columns),
            list(&key.references)
        ));
    }
    for key in &described.referenced_by {
        out.push_str(&format!(
            "pointed at by: {} ({} -> {})\n",
            safe(&key.from),
            list(&key.columns),
            list(&key.references)
        ));
    }
    if !described.triggers.is_empty() {
        out.push_str(&format!("triggers: {}\n", list(&described.triggers)));
    }
    if !described.transactional {
        out.push_str("a write to this table cannot be rolled back\n");
    }
    out
}

/// `arc database sample` for a reader: one line a file written, then the limit that
/// stopped the sample, if one did.
fn database_sample_text(sample: &crate::database::Sample) -> String {
    use crate::database::Limit;

    let mut out = String::new();
    for file in &sample.files {
        let how = match &file.parents_of {
            Some(child) => format!(
                "parents of {} by {}",
                escape_terminal_control(child),
                escape_terminal_control(&file.columns.join(", "))
            ),
            None => sample.method.clone(),
        };
        out.push_str(&format!(
            "{} rows of {} -> {} ({how})\n",
            file.rows,
            escape_terminal_control(&file.table),
            escape_terminal_control(&file.path.display().to_string()),
        ));
    }
    match sample.stopped_by {
        Some(Limit::Time) => out.push_str("stopped by the time limit\n"),
        Some(Limit::Bytes) => out.push_str("stopped by the byte limit\n"),
        None => {}
    }
    out
}

/// Execute an `arc storage` verb.
fn dispatch_storage(
    cmd: StorageCmd,
    out: &mut impl Write,
    scrubber_out: &mut Option<crate::secrets::SecretScrubber>,
    exit_code_override: &mut Option<i32>,
    silent_out: &mut bool,
) -> Result<()> {
    match cmd {
        StorageCmd::Ls {
            uri,
            dir,
            credential_json,
            secrets_stdin,
            limit,
            cursor,
            json,
        } => {
            let secrets_input = if secrets_stdin {
                match crate::secrets::SecretInput::from_stdin() {
                    Ok(input) => Some(input),
                    Err(err) => {
                        *exit_code_override = Some(1);
                        if json {
                            let payload = crate::storage::StorageError::new(
                                crate::storage::StorageErrorCode::StorageError,
                                err.to_string(),
                            );
                            let encoded =
                                serde_json::to_string(&payload).map_err(std::io::Error::other)?;
                            writeln!(out, "{encoded}")?;
                            let _ = out.flush();
                            *silent_out = true;
                        }
                        return Err(err);
                    }
                }
            } else {
                None
            };

            let req = crate::storage::StorageLsRequest {
                uri,
                dir,
                credential_json,
                secrets_input,
                limit,
                cursor,
            };
            match crate::storage::list_storage(req) {
                Ok(result) => {
                    if json {
                        let encoded =
                            serde_json::to_string_pretty(&result).map_err(std::io::Error::other)?;
                        writeln!(out, "{encoded}")?;
                    } else if result.entries.is_empty() {
                        writeln!(out, "(empty)")?;
                    } else {
                        for entry in &result.entries {
                            let safe_name = escape_terminal_control(&entry.name);
                            match entry.kind {
                                crate::storage::StorageEntryKind::Dir => {
                                    writeln!(out, "dir   {safe_name}")?;
                                }
                                crate::storage::StorageEntryKind::File => {
                                    let size = entry
                                        .size
                                        .map(|s| s.to_string())
                                        .unwrap_or_else(|| "-".to_string());
                                    let lm = entry.last_modified.as_deref().unwrap_or("-");
                                    writeln!(out, "file  {safe_name}  {size}  {lm}")?;
                                }
                            }
                        }
                        if let Some(ref next) = result.next_cursor {
                            writeln!(out, "(truncated; pass --cursor {next} for more)")?;
                        } else if result.truncated {
                            writeln!(out, "(truncated at listing cap)")?;
                        }
                    }
                    let _ = out.flush();
                    Ok(())
                }
                Err((storage_err, scrubber)) => {
                    *scrubber_out = Some(scrubber);
                    *exit_code_override = Some(1);
                    if json {
                        let encoded =
                            serde_json::to_string(&storage_err).map_err(std::io::Error::other)?;
                        writeln!(out, "{encoded}")?;
                        let _ = out.flush();
                        *silent_out = true;
                    }
                    Err(Error::Io(std::io::Error::other(format!(
                        "storage ls ({}): {}",
                        storage_err.error.as_str(),
                        escape_terminal_control(&storage_err.message),
                    ))))
                }
            }
        }
    }
}

/// Escape ASCII and Unicode control characters when printing untrusted remote
/// object names to a terminal so remote keys cannot inject ANSI escape sequences.
fn escape_terminal_control(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        if ch.is_control() {
            for escaped in ch.escape_default() {
                out.push(escaped);
            }
        } else {
            out.push(ch);
        }
    }
    out
}

/// Execute an `arc extensions` verb.
fn dispatch_extensions(
    cmd: ExtensionsCmd,
    out: &mut impl Write,
    exit_code_override: &mut Option<i32>,
) -> Result<()> {
    match cmd {
        ExtensionsCmd::Ensure {
            dir,
            ext,
            offline,
            json,
        } => {
            let result =
                ensure_extensions_inner(dir.as_deref(), &ext, offline, json, &DuckDbEngine, out);
            match result {
                Ok(()) => {
                    if json {
                        emit_ensure_done(out, true);
                    }
                    Ok(())
                }
                Err(err) => {
                    if json {
                        emit_ensure_done(out, false);
                    }
                    *exit_code_override = Some(match &err {
                        Error::ExtensionRefused { .. } | Error::ExtensionPinRefused { .. } => 2,
                        _ => 1,
                    });
                    Err(err)
                }
            }
        }
    }
}

fn ensure_extensions_inner(
    dir: Option<&Path>,
    ext: &[String],
    offline: bool,
    json: bool,
    engine: &dyn Engine,
    out: &mut impl Write,
) -> Result<()> {
    let (manifest, requested) = if ext.is_empty() {
        let target_dir = dir.unwrap_or_else(|| Path::new("."));
        let manifest = Manifest::load(target_dir)?;
        let declared = crate::manifest::protocol_declared_extensions(&manifest);
        (Some(manifest), declared)
    } else {
        let manifest = match dir {
            Some(target_dir) => {
                if !target_dir.is_dir() {
                    return Err(Error::FileRead {
                        path: target_dir.to_path_buf(),
                        source: std::io::Error::new(
                            std::io::ErrorKind::NotFound,
                            "protocol directory not found",
                        ),
                    });
                }
                match Manifest::load(target_dir) {
                    Ok(m) => Some(m),
                    Err(Error::ManifestNotFound) => None,
                    Err(e) => return Err(e),
                }
            }
            None => None,
        };
        (manifest, ext.to_vec())
    };

    if requested.is_empty() {
        if !json {
            writeln!(out, "No DuckDB extensions declared.")?;
        }
        return Ok(());
    }

    let info = engine.preflight()?;
    let allow_untested = crate::engine::untested_engine_allowed();
    let version_warnings = crate::runner::check_engine_version(
        info.version.as_ref(),
        manifest.as_ref().and_then(|m| m.engine_version.as_deref()),
        allow_untested,
    )?;
    for warning in &version_warnings {
        terminal::eprintln_warning(warning);
    }

    let empty_pins = crate::engine::ExtensionPins::new();
    let pins = manifest
        .as_ref()
        .map(|m| &m.extensions)
        .unwrap_or(&empty_pins);
    let extensions_offline = offline || crate::local_assets::run_plan::offline_from_env();
    let style = terminal::Style::stdout();
    let mut attempted_third_party_install = false;

    let ensured = crate::engine::ensure_declared_extensions(
        engine,
        &requested,
        pins,
        info.version.as_ref(),
        extensions_offline,
        |event| {
            if let crate::engine::EnsureEvent::Installing { source, .. } = &event
                && *source != crate::extension_meta::ExtensionSource::Core
            {
                attempted_third_party_install = true;
            }
            if let crate::engine::EnsureEvent::Ready(outcome) = &event {
                for warning in &outcome.warnings {
                    terminal::eprintln_warning(warning);
                }
            }
            if json {
                emit_ensure_event_json(out, &event);
            } else {
                emit_ensure_event_plain(out, style, &event);
            }
        },
    );

    if let Some(dev_build) = &info.dev_build
        && attempted_third_party_install
    {
        terminal::eprintln_warning(format!(
            "this DuckDB build ({dev_build}) cannot download community extensions, and \
             DuckDB's own release build can. {}",
            crate::engine::release_install_fix()
        ));
    }

    let (_outcomes, _pinned, _warnings) = ensured?;
    Ok(())
}

fn emit_ensure_event_json(out: &mut dyn Write, event: &crate::engine::EnsureEvent) {
    let payload = match event {
        crate::engine::EnsureEvent::Checking { extension, source } => serde_json::json!({
            "event": "checking",
            "extension": extension,
            "source": source.alias(),
        }),
        crate::engine::EnsureEvent::Installing { extension, source } => serde_json::json!({
            "event": "installing",
            "extension": extension,
            "source": source.alias(),
        }),
        crate::engine::EnsureEvent::Ready(outcome) => {
            let status = match outcome.status {
                crate::engine::ExtensionEnsureStatus::AlreadyInstalled => "already_installed",
                crate::engine::ExtensionEnsureStatus::Installed => "installed",
                crate::engine::ExtensionEnsureStatus::StaticallyLinked => "statically_linked",
            };
            let install_path = outcome
                .install_path
                .as_ref()
                .map(|p| p.to_string_lossy().into_owned());
            serde_json::json!({
                "event": "ready",
                "extension": outcome.name,
                "source": outcome.source.alias(),
                "status": status,
                "install_path": install_path,
                "pinned": outcome.pinned,
                "sha256": outcome.sha256,
            })
        }
        crate::engine::EnsureEvent::Refused {
            extension,
            code,
            message,
        } => {
            let code = match code {
                crate::engine::EnsureRefusalCode::Unvetted => "unvetted",
                crate::engine::EnsureRefusalCode::PinMismatch => "pin_mismatch",
                crate::engine::EnsureRefusalCode::InstallFailed => "install_failed",
                crate::engine::EnsureRefusalCode::OfflineMissing => "offline_missing",
            };
            serde_json::json!({
                "event": "refused",
                "extension": extension,
                "code": code,
                "message": message,
            })
        }
    };
    if let Ok(line) = serde_json::to_string(&payload) {
        let _ = writeln!(out, "{line}");
        let _ = out.flush();
    }
}

fn emit_ensure_done(out: &mut dyn Write, ok: bool) {
    let payload = serde_json::json!({
        "event": "done",
        "ok": ok,
    });
    if let Ok(line) = serde_json::to_string(&payload) {
        let _ = writeln!(out, "{line}");
        let _ = out.flush();
    }
}

fn emit_ensure_event_plain(
    out: &mut dyn Write,
    style: terminal::Style,
    event: &crate::engine::EnsureEvent,
) {
    if let crate::engine::EnsureEvent::Ready(outcome) = event {
        let (tone, verb, status) = match outcome.status {
            crate::engine::ExtensionEnsureStatus::StaticallyLinked => {
                (VerbTone::Skipped, "Ready", "statically linked")
            }
            crate::engine::ExtensionEnsureStatus::AlreadyInstalled => {
                (VerbTone::Skipped, "Ready", "already installed")
            }
            crate::engine::ExtensionEnsureStatus::Installed => {
                (VerbTone::Done, "Installed", "installed")
            }
        };
        let detail = if outcome.pinned {
            format!("({status}, {}, pinned)", outcome.source.alias())
        } else {
            format!("({status}, {})", outcome.source.alias())
        };
        let _ = writeln!(
            out,
            "{}",
            terminal::format_verb_line(style, tone, verb, &outcome.name, Some(&detail), None)
        );
        let _ = out.flush();
    }
}

/// Execute an `arc secrets` verb.
fn dispatch_secrets(cmd: SecretsCmd, out: &mut impl Write) -> Result<()> {
    match cmd {
        SecretsCmd::Check {
            dir,
            target,
            params,
            publish,
            runnable,
            force,
            json,
        } => {
            let cli_params = crate::runner::parse_params(&params)?;
            let target = crate::manifest::chosen_target(target);
            enter_protocol_dir(&dir)?;
            let dir = std::env::current_dir()?;
            let report = crate::runner::check_secrets(
                &dir,
                target.as_deref(),
                &cli_params,
                publish,
                runnable,
                force,
            )?;
            if json {
                let encoded =
                    serde_json::to_string_pretty(&report).map_err(std::io::Error::other)?;
                writeln!(out, "{encoded}")?;
            } else if report.secrets.is_empty() {
                writeln!(out, "No secrets declared in arcform.yaml.")?;
            } else {
                for entry in &report.secrets {
                    let status = if entry.present {
                        let source = match entry.source {
                            Some(crate::secrets::SecretSourceKind::ProcessEnv) => "process_env",
                            Some(crate::secrets::SecretSourceKind::SecretsStdin) => "secrets_stdin",
                            Some(crate::secrets::SecretSourceKind::SecretsFile) => "secrets_file",
                            Some(crate::secrets::SecretSourceKind::Dotenv) => "dotenv",
                            None => "set",
                        };
                        format!("ok ({source})")
                    } else if entry.required {
                        "MISSING (required)".to_string()
                    } else {
                        "unset (optional)".to_string()
                    };
                    let where_list: Vec<&str> = entry
                        .consumers
                        .iter()
                        .map(|c| c.where_used.as_str())
                        .collect();
                    writeln!(
                        out,
                        "  {}  {}  [{}]",
                        entry.env_var,
                        status,
                        where_list.join(", ")
                    )?;
                }
            }
            if !report.missing_required.is_empty() {
                let missing = report
                    .secrets
                    .iter()
                    .filter(|s| s.required && !s.present)
                    .map(|s| {
                        let consumers: Vec<&str> =
                            s.consumers.iter().map(|c| c.where_used.as_str()).collect();
                        if consumers.is_empty() {
                            s.env_var.clone()
                        } else {
                            format!("{} (needed by {})", s.env_var, consumers.join(", "))
                        }
                    })
                    .collect();
                return Err(Error::MissingSecrets { missing });
            }
            Ok(())
        }
    }
}

/// Execute an `arc runs` verb.
fn dispatch_runs(cmd: RunsCmd, out: &mut impl Write) -> Result<()> {
    match cmd {
        RunsCmd::Show {
            run,
            dir,
            checks,
            json,
            target,
        } => {
            let target = crate::manifest::chosen_target(target);
            let contract = crate::contract::load_contract(&dir, run.as_deref(), target.as_deref())?;
            if json {
                let text = serde_json::to_string_pretty(&crate::notify::checks_json(&contract))
                    .map_err(std::io::Error::other)?;
                writeln!(out, "{text}")?;
            } else {
                crate::notify::write_run(out, &contract, checks)?;
            }
            Ok(())
        }
    }
}

/// Execute an `arc lake` verb.
fn dispatch_lake(cmd: LakeCmd, out: &mut impl Write) -> Result<()> {
    use crate::lake::rebase;
    match cmd {
        LakeCmd::Rebase {
            from,
            out: catalogue,
            data_path,
            upload,
            bucket,
            credential_env,
        } => {
            // Everything the upload needs is checked before the long rebase.
            if let Some(url) = &upload {
                rebase::upload_key(url)?;
            }
            let store = match (&upload, &bucket, &credential_env) {
                (Some(_), Some(bucket), Some(spec)) => {
                    Some(rebase::store_from_env(bucket, spec, &|name| {
                        std::env::var(name).ok()
                    })?)
                }
                _ => None,
            };
            let report = rebase::rebase(&from, &catalogue, &data_path)?;
            for (table, files) in &report.tables {
                writeln!(out, "table {table}: {files} files")?;
            }
            for view in &report.views {
                writeln!(out, "view {view}")?;
            }
            writeln!(
                out,
                "{} tables, {} views -> {}",
                report.tables.len(),
                report.views.len(),
                catalogue.display()
            )?;
            if let (Some(url), Some(store)) = (upload, store) {
                let key = rebase::upload_catalogue(&catalogue, &url, &store)?;
                writeln!(out, "uploaded {key}")?;
            }
            Ok(())
        }
        LakeCmd::Descriptor {
            table,
            all: _,
            catalog,
            out: file,
        } => {
            use crate::lake::descriptor;
            let found = descriptor::descriptors(&catalog, table.as_deref())?;
            let value = match table {
                Some(t) => found[&t].clone(),
                None => serde_json::Value::Object(found.into_iter().collect()),
            };
            let text = descriptor::encode(&value);
            match file {
                Some(path) => std::fs::write(&path, text)?,
                None => out.write_all(text.as_bytes())?,
            }
            Ok(())
        }
        LakeCmd::Check {
            catalog,
            protocols,
            readme,
            json,
            alert,
            report,
        } => crate::lake::check::run(
            &crate::lake::check::Options {
                catalog,
                protocols,
                readme,
                json,
                alert,
                report,
                // On GitHub Actions the summary is also the job's own summary page.
                step_summary: std::env::var_os("GITHUB_STEP_SUMMARY")
                    .filter(|p| !p.is_empty())
                    .map(PathBuf::from),
            },
            out,
        ),
        LakeCmd::RowCounts {
            catalog,
            readme,
            write,
        } => crate::lake::check::row_counts_command(&catalog, &readme, write, out),
        LakeCmd::EdgeCheck {
            addresses,
            lake,
            catalog,
            reference_index,
            within,
            interval,
            timeout,
            max_age,
        } => crate::lake::edge_check::run(
            &crate::lake::edge_check::Options {
                addresses,
                lake,
                catalog,
                reference_index,
                within,
                interval,
                timeout,
                max_age,
            },
            out,
        ),
        LakeCmd::ReferenceIndex { cmd } => match cmd {
            commands::ReferenceIndexCmd::Build {
                catalog,
                out: out_path,
                config,
                bypass_edge,
                generated_at,
                quiet,
            } => crate::lake::reference_index::run_build(
                &catalog,
                &out_path,
                config.as_deref(),
                bypass_edge,
                generated_at,
                quiet,
                out,
            ),
            commands::ReferenceIndexCmd::Publish {
                catalog,
                bucket,
                key,
                credential_env,
                config,
                no_bypass_edge,
                out: out_path,
                dry_run,
                force,
                generated_at,
                quiet,
            } => crate::lake::reference_index::run_publish(
                &catalog,
                bucket.as_deref(),
                key.as_deref(),
                credential_env.as_deref(),
                config.as_deref(),
                no_bypass_edge,
                out_path.as_deref(),
                dry_run,
                force,
                generated_at,
                quiet,
                out,
            ),
            commands::ReferenceIndexCmd::Verify {
                catalog,
                url,
                file,
                config,
                bypass_edge,
            } => crate::lake::reference_index::run_verify(
                &catalog,
                url.as_deref(),
                file.as_deref(),
                config.as_deref(),
                bypass_edge,
                out,
            ),
        },
    }
}

/// Execute an `arc object` verb.
fn dispatch_object(cmd: ObjectCmd, out: &mut impl Write) -> Result<()> {
    use crate::object::{self, Declared};
    match cmd {
        ObjectCmd::Verify {
            url,
            descriptor,
            catalog,
        } => {
            let from = match (&descriptor, &catalog) {
                (Some(d), _) => Declared::Descriptor(d),
                (None, Some(c)) => Declared::Catalog(c),
                (None, None) => unreachable!("clap requires one of --descriptor and --catalog"),
            };
            object::verify(&url, &from, out)
        }
        ObjectCmd::Trace { url, catalog } => object::trace(&url, &catalog, out),
        ObjectCmd::Descriptor { url } => object::descriptor(&url, out),
    }
}

/// Execute an `arc skills` verb.
fn dispatch_skills(cmd: SkillsCmd, out: &mut impl Write) -> Result<()> {
    match cmd {
        SkillsCmd::List => {
            for (name, version) in crate::skills::list() {
                writeln!(out, "{name:<34} arc {version}")?;
            }
            Ok(())
        }
        SkillsCmd::Install { agents, target } => {
            let home = dirs::home_dir();
            let mut targets = Vec::new();
            if !agents.is_empty() || target.is_none() {
                let home = home.as_deref().ok_or_else(|| {
                    Error::Io(std::io::Error::other(
                        "skills: no home directory to find agents in; name a folder with --target",
                    ))
                })?;
                if agents.is_empty() {
                    targets = crate::skills::agent_targets(home);
                    if targets.is_empty() {
                        return Err(Error::Io(std::io::Error::other(
                            crate::skills::no_agent_message(home),
                        )));
                    }
                } else {
                    targets = crate::skills::named_targets(home, &agents)?;
                }
            }
            if let Some(dir) = target {
                targets.push(crate::skills::AgentTarget {
                    agent: "target",
                    skills_dir: dir,
                });
            }
            let style = terminal::Style::stdout();
            let start = std::time::Instant::now();
            let outcome = crate::skills::install(&targets);
            for i in &outcome.installed {
                let detail = match &i.replaced {
                    Some(v) => format!(
                        "{} {}",
                        i.path.display(),
                        style.dimmed(format!("(replaced arc {v})"))
                    ),
                    None => i.path.display().to_string(),
                };
                writeln!(
                    out,
                    "{}",
                    terminal::format_verb_line(
                        style,
                        VerbTone::Done,
                        "Installed",
                        &format!("{:<12}", i.agent),
                        Some(&detail),
                        None,
                    )
                )?;
            }
            let n = outcome.installed.len();
            if n > 0 {
                let count_text = format!(
                    "{n} skill folder{} at arc {}",
                    if n == 1 { "" } else { "s" },
                    env!("CARGO_PKG_VERSION")
                );
                writeln!(
                    out,
                    "{}",
                    terminal::format_summary_line(
                        style,
                        "Installed",
                        &count_text,
                        None,
                        start.elapsed(),
                    )
                )?;
            }
            if outcome.refused.is_empty() && outcome.failed.is_empty() {
                return Ok(());
            }
            let mut problems = Vec::new();
            if !outcome.refused.is_empty() {
                problems.push(
                    "arc does not overwrite a folder it did not write, so nothing was installed \
                     into the skills folder of each of these:"
                        .to_string(),
                );
                for r in &outcome.refused {
                    problems.push(format!(
                        "  {:<12} {}: {}",
                        r.agent,
                        r.path.display(),
                        r.reason
                    ));
                }
            }
            if !outcome.failed.is_empty() {
                problems.push(
                    "these skills folders could not be written (each line says what went wrong, \
                     and where an earlier install was left when it could not be put back):"
                        .to_string(),
                );
            }
            for (target, e) in &outcome.failed {
                problems.push(format!(
                    "  {:<12} {}: {e}",
                    target.agent,
                    target.skills_dir.display()
                ));
            }
            Err(Error::Io(std::io::Error::other(format!(
                "skills: {}",
                problems.join("\n")
            ))))
        }
    }
}

/// Execute an `arc chart` verb. `check` prints each finding on its own line and
/// errs when there is any, with a note on standard error for each file of an
/// old `panels/` folder; `render` prints each picture's path; `move-panels`
/// prints each move.
fn dispatch_chart(cmd: ChartCmd, out: &mut impl Write) -> Result<()> {
    match cmd {
        ChartCmd::Check { dir, target } => {
            let target = crate::manifest::chosen_target(target);
            let mut found = 0;
            let mut old = Vec::new();
            for (file, findings) in
                crate::chart_check::check_charts_for_target(&dir, target.as_deref())?.1
            {
                for finding in &findings {
                    writeln!(out, "{}: {finding}", file.display())?;
                }
                found += findings.len();
                if file.starts_with(crate::chart_check::PANELS_DIR) {
                    old.push(file);
                }
            }
            for file in &old {
                eprintln!(
                    "note: {} is read as a dashboard; `arc chart move-panels` moves it to {}, \
                     which Brightfield draws from its first release after v0.1.9 (earlier \
                     releases draw only panels/)",
                    file.display(),
                    crate::chart_check::dashboard_for_panel(file).display()
                );
            }
            if found == 0 {
                Ok(())
            } else {
                Err(Error::Io(std::io::Error::other(format!(
                    "{found} thing{} in the charts and dashboards the protocol does not make",
                    if found == 1 { "" } else { "s" }
                ))))
            }
        }
        ChartCmd::Render { file, dir, theme } => {
            use crate::chart_render::{Theme, render_chart};
            let themes = match theme {
                None => Theme::ALL.to_vec(),
                Some(ThemeArg::Light) => vec![Theme::Light],
                Some(ThemeArg::Dark) => vec![Theme::Dark],
            };
            let rendered = render_chart(&dir, &file, &themes)?;
            for warning in &rendered.warnings {
                eprintln!("warning: {warning}");
            }
            let paths: String = rendered
                .pictures
                .iter()
                .map(|(_, path)| format!("{}\n", path.display()))
                .collect();
            out.write_all(paths.as_bytes()).map_err(Error::Io)
        }
        ChartCmd::MovePanels { dir } => {
            let moves = crate::protocol_files::move_panels(&dir, &open_history()?)?;
            if moves.is_empty() {
                writeln!(out, "{} has no files under panels/ to move", dir.display())?;
            }
            for (from, to) in moves {
                writeln!(out, "moved {} to {}", from.display(), to.display())?;
            }
            Ok(())
        }
    }
}

/// Execute an `arc protocol` verb: `read` inspects the protocol without running
/// anything, and `write-file` reads the file's content from `input` whole.
fn dispatch_protocol(
    cmd: ProtocolCmd,
    input: &mut impl std::io::Read,
    out: &mut impl Write,
) -> Result<()> {
    match cmd {
        ProtocolCmd::Read { dir, json } => protocol_read(&dir, json, out),
        ProtocolCmd::Spec { dir, models, json } => protocol_spec(&dir, models, json, out),
        ProtocolCmd::Check { dirs, min, floors } => crate::protocol_tree::run_protocol_check(
            &dirs,
            &floors,
            min,
            out,
            &mut std::io::stderr(),
        ),
        ProtocolCmd::Readme { dirs, write, min } => crate::protocol_tree::run_protocol_readme(
            &dirs,
            write,
            min,
            out,
            &mut std::io::stderr(),
        ),
        ProtocolCmd::WriteFile { path, dir } => {
            let mut content = String::new();
            input.read_to_string(&mut content)?;
            let written = crate::protocol_files::write_protocol_file(
                &dir,
                &path,
                &content,
                &open_history()?,
            )?;
            writeln!(
                out,
                "wrote {} as a {} in {}",
                written.path.display(),
                written.kind.word(),
                dir.display()
            )?;
            for warning in &written.warnings {
                writeln!(out, "warning: {warning}")?;
            }
            Ok(())
        }
    }
}

/// Execute `arc protocol read`: read the protocol in `dir` without running it
/// and write either JSON (`--json`) or a plain-text summary to `out`.
fn protocol_read(dir: &Path, json: bool, out: &mut impl Write) -> Result<()> {
    let reading = crate::protocol_reading::read_protocol(
        dir,
        &crate::protocol_reading::ReadOptions::default(),
    )?;
    if json {
        writeln!(out, "{:#}", serde_json::json!(reading))?;
    } else {
        write!(out, "{}", format_protocol_reading_summary(&reading))?;
    }
    Ok(())
}

/// Execute `arc protocol spec`: print `arcform.yaml` (and optionally its referenced SQL
/// models) without opening a database or running any step.
fn protocol_spec(dir: &Path, models: bool, json: bool, out: &mut impl Write) -> Result<()> {
    let spec = crate::protocol_reading::read_protocol_spec(dir, models)?;
    if json {
        writeln!(out, "{:#}", serde_json::json!(spec))?;
    } else {
        write!(out, "{}", spec.yaml)?;
        if models {
            if !spec.yaml.is_empty() && !spec.yaml.ends_with('\n') {
                writeln!(out)?;
            }
            if let Some(err) = &spec.error {
                writeln!(out, "\n# --- models unavailable (error: {err}) ---")?;
            }
            if let Some(files) = &spec.models {
                for (path, content) in files {
                    writeln!(out, "\n# --- {path} ---")?;
                    write!(out, "{content}")?;
                    if !content.is_empty() && !content.ends_with('\n') {
                        writeln!(out)?;
                    }
                }
            }
            for (path, err) in &spec.model_errors {
                writeln!(out, "\n# --- {path} (error: {err}) ---")?;
            }
        }
    }
    Ok(())
}

fn format_declared(label: &str, declared: &crate::protocol_reading::Declared) -> Option<String> {
    use crate::protocol_reading::Declared;

    match declared {
        Declared::Absent => None,
        Declared::Empty => Some(format!("{label} []")),
        Declared::Names(names) => Some(format!("{label} {}", names.join(", "))),
    }
}

fn format_protocol_reading_summary(reading: &crate::protocol_reading::ProtocolReading) -> String {
    use std::fmt::Write as _;

    use crate::protocol_reading::StepKind;

    let mut out = String::new();
    let _ = writeln!(out, "protocol: {}", reading.name);
    let _ = writeln!(out, "steps ({}):", reading.steps.len());
    for step in &reading.steps {
        let kind = match step.kind {
            StepKind::Sql => "sql",
            StepKind::Op => "op",
            StepKind::Command => "command",
            StepKind::Check => "check",
            StepKind::Measure => "measure",
            StepKind::Block => "block",
            StepKind::Wait => "wait",
            StepKind::Hook => "hook",
        };
        // A step inside a block sits under its block's line.
        let indent = if step.block.is_some() { "    " } else { "  " };
        let mut details = Vec::new();
        if let Some(op) = &step.operator {
            details.push(format!("{}@{}", op.name, op.version));
        }
        if let Some(connection) = &step.connection {
            details.push(format!("on {connection}"));
        }
        if !step.statements.is_empty() {
            let suffix = if step.statements.len() == 1 { "" } else { "s" };
            details.push(format!("{} statement{suffix}", step.statements.len()));
        }
        if !step.reads.is_empty() {
            details.push(format!("reads {}", step.reads.join(", ")));
        }
        if !step.creates.is_empty() {
            details.push(format!("creates {}", step.creates.join(", ")));
        }
        if !step.changes.is_empty() {
            details.push(format!("changes {}", step.changes.join(", ")));
        }
        if let Some(deps) = format_declared("depends_on", &step.depends_on) {
            details.push(deps);
        }
        if let Some(prod) = format_declared("produces", &step.produces) {
            details.push(prod);
        }
        if details.is_empty() {
            let _ = writeln!(out, "{indent}{} [{}]", step.name, kind);
        } else {
            let _ = writeln!(
                out,
                "{indent}{} [{}]: {}",
                step.name,
                kind,
                details.join("; ")
            );
        }
    }
    if !reading.connections.is_empty() {
        let _ = writeln!(out, "connections ({}):", reading.connections.len());
        for connection in &reading.connections {
            let access = if connection.read_only {
                "read-only"
            } else {
                "read-write"
            };
            let _ = writeln!(
                out,
                "  {} ({}, {access})",
                connection.name,
                connection.r#type.canonical_name()
            );
        }
    }
    if !reading.assets.is_empty() {
        let _ = writeln!(out, "assets ({}):", reading.assets.len());
        for asset in &reading.assets {
            let mut parts = Vec::new();
            if !asset.created_by.is_empty() {
                parts.push(format!("created by {}", asset.created_by.join(", ")));
            }
            if !asset.changed_by.is_empty() {
                parts.push(format!("changed by {}", asset.changed_by.join(", ")));
            }
            if parts.is_empty() {
                let _ = writeln!(out, "  {} ({})", asset.name, asset.kind);
            } else {
                let _ = writeln!(
                    out,
                    "  {} ({}): {}",
                    asset.name,
                    asset.kind,
                    parts.join("; ")
                );
            }
        }
    }
    for warning in &reading.warnings {
        let _ = writeln!(out, "warning: {warning}");
    }
    out
}

/// Execute an `arc report` verb: `write` reads bound Markdown from `--file`,
/// `--prose`, or `input` whole, validates it, and writes it with nothing
/// appended; `check` validates the configured report on disk.
fn dispatch_report(
    cmd: ReportCmd,
    input: &mut impl std::io::Read,
    out: &mut impl Write,
) -> Result<()> {
    match cmd {
        ReportCmd::Write {
            dir,
            file,
            prose,
            target,
        } => {
            let target = crate::manifest::chosen_target(target);
            let markdown = if let Some(path) = file {
                fs::read_to_string(&path).map_err(|e| Error::FileRead { path, source: e })?
            } else if let Some(text) = prose {
                text
            } else {
                let mut buf = String::new();
                input.read_to_string(&mut buf)?;
                buf
            };
            let written =
                crate::report::write_report(&dir, &markdown, target.as_deref(), &open_history()?)?;
            writeln!(out, "wrote {} in {}", written.path.display(), dir.display())?;
            for warning in &written.warnings {
                writeln!(out, "warning: {warning}")?;
            }
            Ok(())
        }
        ReportCmd::Check { dir, target } => {
            let target = crate::manifest::chosen_target(target);
            let result = crate::report_resolve::check_report_for_target(&dir, target.as_deref())?;
            let noun = |n: usize, one: &str, many: &str| {
                if n == 1 {
                    format!("{n} {one}")
                } else {
                    format!("{n} {many}")
                }
            };
            writeln!(
                out,
                "checked {}, {}, {}",
                noun(result.bindings_checked, "binding", "bindings"),
                noun(result.charts_checked, "chart", "charts"),
                noun(result.guards_checked, "guard", "guards"),
            )?;
            for diag in &result.diagnostics {
                let label = match diag.severity {
                    crate::report_resolve::DiagnosticSeverity::Error => "error",
                    crate::report_resolve::DiagnosticSeverity::Warning => "warning",
                };
                writeln!(out, "{label}: {}", crate::report::format_diagnostic(diag))?;
            }
            if !result.has_errors() {
                return Ok(());
            }
            let error_count = result
                .diagnostics
                .iter()
                .filter(|d| d.severity == crate::report_resolve::DiagnosticSeverity::Error)
                .count();
            let guard_names: Vec<&str> = result
                .failed_guards
                .iter()
                .filter_map(|g| match g {
                    crate::report_resolve::GuardStatus::Passed => None,
                    crate::report_resolve::GuardStatus::Failed { name, .. }
                    | crate::report_resolve::GuardStatus::NotRun { name } => Some(name.as_str()),
                })
                .collect();
            if !guard_names.is_empty() {
                writeln!(out, "failed guards: {}", guard_names.join(", "))?;
            }
            let mut parts = Vec::new();
            if error_count > 0 {
                parts.push(noun(error_count, "error", "errors"));
            }
            if !guard_names.is_empty() {
                parts.push(format!(
                    "{} ({})",
                    noun(guard_names.len(), "failed guard", "failed guards"),
                    guard_names.join(", ")
                ));
            }
            Err(Error::Io(std::io::Error::other(format!(
                "report check failed: {}",
                parts.join(" and ")
            ))))
        }
    }
}

/// Execute an `arc table` verb, writing its JSON to `out`. A write that fails is
/// the error, not a silent success.
fn dispatch_table(cmd: TableCmd, out: &mut impl Write) -> Result<()> {
    match cmd {
        TableCmd::Describe { table, dir, target } => {
            let target = crate::manifest::chosen_target(target);
            let described = crate::inspect::describe_table(&dir, &table, target.as_deref())?;
            writeln!(out, "{described:#}")?;
            Ok(())
        }
        TableCmd::Profile {
            table,
            format,
            sample_size,
            dir,
            target,
        } => {
            let target = crate::manifest::chosen_target(target);
            let profile = crate::inspect::profile_table(
                &dir,
                &table,
                format.into(),
                sample_size,
                target.as_deref(),
            )?;
            writeln!(out, "{profile:#}")?;
            Ok(())
        }
        TableCmd::Validate {
            table,
            schema,
            dir,
            target,
        } => {
            let target = crate::manifest::chosen_target(target);
            let report = crate::inspect::validate_table(&dir, &table, &schema, target.as_deref())?;
            writeln!(out, "{report:#}")?;
            if report["valid"] == true {
                Ok(())
            } else {
                Err(Error::Io(std::io::Error::other(format!(
                    "{table} has rows that {} rejects",
                    schema.display()
                ))))
            }
        }
    }
}

/// Execute an `arc operation` verb. `list`, `describe` and `search` read no protocol and
/// open no database: the answer comes from the catalogue arc holds. `record`
/// writes a step into a protocol and opens no protocol's database: DuckDB parses
/// its condition or its order on an empty in-memory one.
fn dispatch_operation(cmd: OperationCmd, out: &mut impl Write) -> Result<()> {
    match cmd {
        OperationCmd::List { json } => operation_list(json, out),
        OperationCmd::Describe { long_name } => operation_describe(&long_name, out),
        OperationCmd::Search { text, json } => operation_search(&text, json, out),
        OperationCmd::Record {
            long_name,
            on,
            reads,
            name,
            args,
            description,
            stage,
            group,
            tags,
            secrets,
            dir,
            json,
        } => {
            // `--arg` gives strings; an argument the operation types `integer`
            // is turned into one here, as `arc mcp`'s JSON gives it. `--read`
            // gives a role's tables one at a time; a list role's are gathered
            // into a list here, as `arc mcp`'s JSON gives them.
            let arguments =
                crate::record::typed_arguments(&long_name, operation_arguments(&args)?)?;
            let reads = crate::record::typed_reads(&long_name, &operation_reads(&reads)?);
            let history = open_history()?;
            let request = crate::record::OperationRequest {
                long_name: &long_name,
                on: on.as_deref(),
                reads: &reads,
                name: &name,
                arguments: &arguments,
                description: description.as_deref(),
                stage: stage.as_deref(),
                group: group.as_deref(),
                tags: &tags,
                secrets: &secrets,
                connection: None,
            };
            operation_record(&dir, &request, &history, json, out)
        }
        OperationCmd::Update {
            step,
            operation,
            on,
            reads,
            args,
            secrets,
            clear_secrets,
            description,
            clear_description,
            dir,
            json,
        } => {
            if description.is_some() && clear_description {
                return Err(Error::Io(std::io::Error::other(
                    "`--description` and `--clear-description` cannot be used together",
                )));
            }
            if !secrets.is_empty() && clear_secrets {
                return Err(Error::Io(std::io::Error::other(
                    "`--secret` and `--clear-secrets` cannot be used together",
                )));
            }
            let (arguments, typed_reads) = if args.is_empty() && reads.is_empty() {
                (serde_json::Map::new(), serde_json::Map::new())
            } else {
                let target_op = match operation.as_deref() {
                    Some(op) => op.to_string(),
                    None => crate::record::recorded_operation_for_update(&dir, &step)?,
                };
                let arguments =
                    crate::record::typed_arguments(&target_op, operation_arguments(&args)?)?;
                let typed_reads = crate::record::typed_reads(&target_op, &operation_reads(&reads)?);
                (arguments, typed_reads)
            };
            let secrets_update = match (secrets.is_empty(), clear_secrets) {
                (false, false) => crate::record::SecretsUpdate::Set(&secrets),
                (true, true) => crate::record::SecretsUpdate::Clear,
                (true, false) => crate::record::SecretsUpdate::Keep,
                (false, true) => unreachable!("checked above"),
            };
            let description_update = match (description.as_deref(), clear_description) {
                (Some(d), false) => crate::record::DescriptionUpdate::Set(d),
                (None, true) => crate::record::DescriptionUpdate::Clear,
                (None, false) => crate::record::DescriptionUpdate::Keep,
                (Some(_), true) => unreachable!("checked above"),
            };
            let history = open_history()?;
            let request = crate::record::OperationUpdateRequest {
                step: &step,
                long_name: operation.as_deref(),
                on: on.as_deref(),
                reads: &typed_reads,
                arguments: &arguments,
                secrets: secrets_update,
                description: description_update,
            };
            operation_update(&dir, &request, &history, json, out)
        }
        OperationCmd::Read { step, dir } => {
            let answer = crate::record::read_step(&dir, &step)?;
            writeln!(out, "{answer:#}")?;
            Ok(())
        }
    }
}

/// Execute an `arc step` verb. `describe` prints its answer whole, or nothing
/// when it is refused.
fn dispatch_step(cmd: StepCmd, out: &mut impl Write) -> Result<()> {
    match cmd {
        StepCmd::Describe { step, dir, target } => {
            let target = crate::manifest::chosen_target(target);
            let answer = crate::step_describe::step_describe(&dir, &step, target.as_deref())?;
            writeln!(out, "{answer:#}")?;
            Ok(())
        }
    }
}

/// Execute an `arc operator` verb. `record` writes a step into a protocol and
/// runs nothing. A refusal is the error, with nothing written to the protocol or
/// to `out`.
fn dispatch_operator(cmd: OperatorCmd, out: &mut impl Write) -> Result<()> {
    match cmd {
        OperatorCmd::Describe { operator } => operator_describe(operator.as_deref(), out),
        OperatorCmd::Check {
            operator,
            with,
            json,
        } => {
            let with: serde_json::Value = serde_json::from_str(&with).map_err(|e| {
                Error::Io(std::io::Error::other(format!("`--with` is not JSON: {e}")))
            })?;
            operator_check(&operator, &with, json, out)
        }
        OperatorCmd::Record {
            operator,
            name,
            with,
            description,
            stage,
            group,
            tags,
            dir,
        } => {
            let with: serde_json::Value = serde_json::from_str(&with).map_err(|e| {
                Error::Io(std::io::Error::other(format!("`--with` is not JSON: {e}")))
            })?;
            let history = open_history()?;
            let request = crate::record::OperatorRequest {
                operator: &operator,
                name: &name,
                with: &with,
                description: description.as_deref(),
                stage: stage.as_deref(),
                group: group.as_deref(),
                tags: &tags,
            };
            operator_record(&dir, &request, &history, out)
        }
        OperatorCmd::Update {
            step,
            with,
            description,
            clear_description,
            dir,
        } => {
            if description.is_some() && clear_description {
                return Err(Error::Io(std::io::Error::other(
                    "`--description` and `--clear-description` cannot be used together",
                )));
            }
            let with: serde_json::Value = serde_json::from_str(&with).map_err(|e| {
                Error::Io(std::io::Error::other(format!("`--with` is not JSON: {e}")))
            })?;
            let description_update = match (description.as_deref(), clear_description) {
                (Some(d), false) => crate::record::DescriptionUpdate::Set(d),
                (None, true) => crate::record::DescriptionUpdate::Clear,
                (None, false) => crate::record::DescriptionUpdate::Keep,
                (Some(_), true) => unreachable!("checked above"),
            };
            let history = open_history()?;
            let request = crate::record::OperatorUpdateRequest {
                step: &step,
                with: &with,
                description: description_update,
            };
            operator_update(&dir, &request, &history, out)
        }
    }
}

/// Execute `arc operator check`: validate `with` against the operator's JSON Schema
/// and typed config parser without touching disk or running anything. Prints the
/// result as JSON or plain text, exiting 0 when valid and 1 when invalid.
fn operator_check(
    operator: &str,
    with: &serde_json::Value,
    json: bool,
    out: &mut impl Write,
) -> Result<()> {
    let result = crate::operator::check_with_full(operator, with)?;
    if json {
        let encoded = serde_json::to_value(&result).map_err(std::io::Error::other)?;
        writeln!(out, "{encoded:#}")?;
    } else if result.valid {
        writeln!(out, "ok: {operator}")?;
        if let Some(assets) = &result.assets {
            let fmt_list = |items: &[crate::spec::OperatorStepAsset]| -> String {
                if items.is_empty() {
                    "none".to_string()
                } else {
                    items
                        .iter()
                        .map(|a| format!("{} ({})", a.name, a.kind))
                        .collect::<Vec<_>>()
                        .join(", ")
                }
            };
            writeln!(out, "  reads: {}", fmt_list(&assets.reads))?;
            writeln!(out, "  produces: {}", fmt_list(&assets.produces))?;
        }
    } else {
        for fault in &result.faults {
            writeln!(out, "fault: {}", fault.message)?;
        }
    }
    if result.valid {
        Ok(())
    } else {
        let count = result.faults.len();
        Err(Error::ManifestValidation(format!(
            "`{operator}` `with:` failed validation with {count} fault{}",
            if count == 1 { "" } else { "s" }
        )))
    }
}

/// Execute `arc operator describe`: with no operator, the names of the operators
/// this build holds as `{"operators": [...]}`; with one, its `with:` JSON Schema.
/// A name the build does not hold is refused with nothing written to `out`.
fn operator_describe(operator: Option<&str>, out: &mut impl Write) -> Result<()> {
    let answer = match operator {
        None => serde_json::json!({ "operators": crate::operator::catalog_names() }),
        Some(name) => crate::operator::with_schema(name).ok_or_else(|| {
            Error::Io(std::io::Error::other(format!(
                "no operator called `{name}` — `arc operator describe` with no operator prints the operators arc holds"
            )))
        })?,
    };
    writeln!(out, "{answer:#}")?;
    Ok(())
}

/// Execute `arc operator record`: hand the request to the record path, which
/// checks `with` against the operator's schema and writes the step. A refusal is
/// the error, with nothing written to the protocol or to `out`.
fn operator_record(
    dir: &Path,
    request: &crate::record::OperatorRequest,
    history: &LocalHistory,
    out: &mut impl Write,
) -> Result<()> {
    crate::record::record_operator(dir, request, history)?;
    writeln!(
        out,
        "recorded step {} as {} in {} — `arc run` runs it",
        request.name,
        request.operator,
        dir.join(crate::spec::MANIFEST_FILENAME).display()
    )?;
    Ok(())
}

/// Execute `arc operator update`: hand the request to the update path, which
/// validates `with` against the step's operator and splices the updated block
/// in place. A refusal is the error, with nothing written to the protocol or
/// to `out`.
fn operator_update(
    dir: &Path,
    request: &crate::record::OperatorUpdateRequest,
    history: &LocalHistory,
    out: &mut impl Write,
) -> Result<()> {
    let updated = crate::record::update_operator(dir, request, history)?;
    writeln!(
        out,
        "updated step {} ({}) in {} — `arc run` runs it",
        request.step,
        updated.operator,
        dir.join(crate::spec::MANIFEST_FILENAME).display()
    )?;
    Ok(())
}

/// Execute an `arc sql` verb. `recognise` prints what arc reads a statement as,
/// read by DuckDB's parse alone: it reads no protocol and writes no file.
/// `record` writes a step into a protocol, and runs nothing. `query` runs SELECTs
/// on the protocol's database, opened read-only. A refusal is the error, with
/// nothing written to `out`.
fn dispatch_sql(cmd: SqlCmd, out: &mut impl Write) -> Result<()> {
    match cmd {
        SqlCmd::Recognise { sql } => {
            let reading = crate::record::recognise(&sql)?;
            writeln!(out, "{reading:#}")?;
            Ok(())
        }
        SqlCmd::Record {
            sql,
            name,
            description,
            stage,
            group,
            tags,
            dir,
        } => {
            let history = open_history()?;
            let request = crate::record::SqlRequest {
                sql: &sql,
                name: &name,
                description: description.as_deref(),
                stage: stage.as_deref(),
                group: group.as_deref(),
                tags: &tags,
            };
            sql_record(&dir, &request, &history, out)
        }
        SqlCmd::Rewrite { sql, step, dir } => {
            let history = open_history()?;
            sql_rewrite(&dir, &step, &sql, &history, out)
        }
        SqlCmd::Query {
            sql,
            dir,
            limit,
            target,
        } => {
            let target = crate::manifest::chosen_target(target);
            let answer = crate::inspect::query(&dir, &sql, limit, target.as_deref())?;
            writeln!(out, "{answer:#}")?;
            let failed = crate::inspect::failed_statements(&answer);
            if failed.is_empty() {
                return Ok(());
            }
            let numbers: Vec<String> = failed.iter().map(u64::to_string).collect();
            Err(Error::Io(std::io::Error::other(format!(
                "statement {} failed while running; its error is in the results",
                numbers.join(", ")
            ))))
        }
    }
}

/// Execute `arc sql record`: hand the request to the record path, which reads
/// the statement as arc reads it and writes the step. The line says which it
/// was recorded as, so a person who typed a filter sees that arc wrote the
/// operation's step and not their text. A refusal is the error, with nothing
/// written to the protocol or to `out`.
fn sql_record(
    dir: &Path,
    request: &crate::record::SqlRequest,
    history: &LocalHistory,
    out: &mut impl Write,
) -> Result<()> {
    let recorded = crate::record::record_sql(dir, request, history)?;
    let kind = match &recorded.operation {
        Some((operation, on)) => format!("{operation} on {on}"),
        None => "a SQL step".to_string(),
    };
    writeln!(
        out,
        "recorded step {} as {} in {}, as {kind} — `arc run` runs it",
        request.name,
        recorded.model.display(),
        dir.join(crate::spec::MANIFEST_FILENAME).display()
    )?;
    Ok(())
}

/// Execute `arc sql rewrite`: hand the SQL to the rewrite path, which writes the
/// step's model in place. The line says what the model now is, so a person who
/// edited a generated step past its operation sees that it is now their own SQL.
/// A refusal is the error, with nothing written to the protocol or to `out`.
fn sql_rewrite(
    dir: &Path,
    step: &str,
    sql: &str,
    history: &LocalHistory,
    out: &mut impl Write,
) -> Result<()> {
    let rewritten = crate::record::rewrite_sql(dir, step, sql, history)?;
    let kind = match &rewritten.operation {
        Some((operation, Some(on))) => format!("{operation} on {on}"),
        Some((operation, None)) => (*operation).to_string(),
        None => match rewritten.query_kind {
            Some(query_kind) => format!("its {query_kind} query"),
            None => "a SQL step of your own".to_string(),
        },
    };
    if rewritten.changed {
        writeln!(
            out,
            "rewrote step {step} in {} as {kind} — `arc run` runs it",
            dir.join(&rewritten.model).display()
        )?;
    } else {
        writeln!(
            out,
            "step {step} in {} already holds this SQL, as {kind}; nothing written",
            dir.join(&rewritten.model).display()
        )?;
    }
    Ok(())
}

/// Execute `arc operation list`: each SQL operation and explorer-facing operator
/// long name with the one line saying what it does, or the same as a JSON array
/// carrying `kind` (`"operation"` or `"operator"`), `summary`, `stage`, `title`,
/// `sentence`, and `aliases`.
fn operation_list(json: bool, out: &mut impl Write) -> Result<()> {
    if json {
        let entries = crate::record::catalogue_listing_json();
        writeln!(out, "{:#}", serde_json::Value::Array(entries))?;
        return Ok(());
    }
    let entries = crate::record::catalogue_listing_text();
    let width = entries
        .iter()
        .map(|(name, _)| name.len())
        .max()
        .unwrap_or(0);
    for (name, summary) in entries {
        writeln!(out, "{name:<width$}  {summary}")?;
    }
    Ok(())
}

/// Execute `arc operation describe`: the description of the operation or the
/// operator called `name`, as JSON. A name the build holds neither of is refused
/// with nothing written to `out`.
fn operation_describe(name: &str, out: &mut impl Write) -> Result<()> {
    let Some(description) = crate::record::describe(name) else {
        return Err(Error::Io(std::io::Error::other(format!(
            "no operation or operator called `{name}` — `arc operation list` prints the operations arc holds"
        ))));
    };
    writeln!(out, "{description:#}")?;
    Ok(())
}

/// Execute `arc operation search`: each SQL operation or explorer-facing
/// operator `text` finds, best first, as one line of its title and how it
/// matched, or as the JSON array `words::search_json` gives (carrying each
/// hit's `kind`). A text that finds nothing prints no line, or `[]`, and
/// succeeds.
fn operation_search(text: &str, json: bool, out: &mut impl Write) -> Result<()> {
    if json {
        writeln!(out, "{:#}", crate::words::search_json(text))?;
        return Ok(());
    }
    for hit in crate::words::search(text) {
        writeln!(out, "{}  {}", hit.title, hit.detail())?;
    }
    Ok(())
}

/// Execute `arc operation record`: hand the request to the record path, which
/// writes the step's SQL from the operation's catalogue entry. Nothing here
/// names an operation or an argument. A refusal is the error, with nothing
/// written to the protocol or to `out`. What the operation says of the
/// recording goes to stderr after the line on `out`, one `note:` line each.
fn operation_record(
    dir: &Path,
    request: &crate::record::OperationRequest,
    history: &LocalHistory,
    json: bool,
    out: &mut impl Write,
) -> Result<()> {
    let recorded = crate::record::record_operation(dir, request, history)?;
    if json {
        writeln!(out, "{:#}", recorded.to_json(request.name))?;
        return Ok(());
    }
    writeln!(
        out,
        "recorded step {} as {} in {} — `arc run` runs it",
        request.name,
        recorded.model.display(),
        dir.join(crate::spec::MANIFEST_FILENAME).display()
    )?;
    for note in &recorded.notes {
        eprintln!("note: {note}");
    }
    Ok(())
}

/// Execute `arc operation update`: update an existing generated SQL operation
/// step in place, rewriting its model file and updating `extensions:`,
/// `secrets:`, and `description:` in `arcform.yaml` while preserving comments.
fn operation_update(
    dir: &Path,
    request: &crate::record::OperationUpdateRequest,
    history: &LocalHistory,
    json: bool,
    out: &mut impl Write,
) -> Result<()> {
    let updated = crate::record::update_operation(dir, request, history)?;
    if json {
        writeln!(out, "{:#}", updated.to_json(request.step))?;
        return Ok(());
    }
    if updated.changed {
        writeln!(
            out,
            "updated step {} ({}) in {} — `arc run` runs it",
            request.step,
            updated.operation,
            dir.join(&updated.model).display()
        )?;
    } else {
        writeln!(
            out,
            "step {} ({}) already matches; nothing written",
            request.step, updated.operation
        )?;
    }
    for note in &updated.notes {
        eprintln!("note: {note}");
    }
    Ok(())
}

/// The `--read ROLE=TABLE` values as pairs, in the order given, which
/// [`crate::record::typed_reads`] then gathers by role. An entry without `=` is
/// refused, as `--arg`'s is.
fn operation_reads(reads: &[String]) -> Result<Vec<(String, String)>> {
    reads
        .iter()
        .map(|entry| {
            entry
                .split_once('=')
                .map(|(role, table)| (role.to_string(), table.to_string()))
                .ok_or_else(|| {
                    Error::Io(std::io::Error::other(format!(
                        "`--read {entry}` must be ROLE=TABLE"
                    )))
                })
        })
        .collect()
}

/// The `--arg KEY=VALUE` values as the operation's arguments, each a string,
/// which [`crate::record::typed_arguments`] then types. An entry without `=` is
/// refused, and so is a key given twice, rather than one value silently winning.
fn operation_arguments(args: &[String]) -> Result<serde_json::Map<String, serde_json::Value>> {
    let mut arguments = serde_json::Map::new();
    for entry in args {
        let Some((key, value)) = entry.split_once('=') else {
            return Err(Error::Io(std::io::Error::other(format!(
                "`--arg {entry}` must be KEY=VALUE"
            ))));
        };
        if arguments
            .insert(
                key.to_string(),
                serde_json::Value::String(value.to_string()),
            )
            .is_some()
        {
            return Err(Error::Io(std::io::Error::other(format!(
                "`--arg {key}` is given more than once"
            ))));
        }
    }
    Ok(arguments)
}

fn dispatch_history(cmd: HistoryCmd) -> Result<()> {
    // Only a restore writes a version, so only a restore needs an author.
    let history = match cmd {
        HistoryCmd::Restore { .. } => open_history()?,
        HistoryCmd::List { .. } | HistoryCmd::Show { .. } => open_history_to_read()?,
    };
    let mut stdout = std::io::stdout();
    match cmd {
        HistoryCmd::List {
            dir,
            file,
            json: true,
        } => {
            let entries = history_entries_json(&dir, file.as_deref(), &history)?;
            writeln!(stdout, "{entries}")?;
            Ok(())
        }
        HistoryCmd::List { dir, file, .. } => {
            history_list(&dir, file.as_deref(), &history, &mut stdout)
        }
        HistoryCmd::Show { id, dir, file } => {
            history_show(&dir, file.as_deref(), &id, &history, &mut stdout)
        }
        HistoryCmd::Restore { id, dir, file } => {
            history_restore(&dir, file.as_deref(), &id, &history, &mut stdout)
        }
    }
}

fn index_url() -> String {
    std::env::var(INDEX_URL_ENV).unwrap_or_else(|_| DEFAULT_INDEX_URL.to_string())
}

fn dispatch_registry(cmd: RegistryCmd, verbose: bool) -> Result<()> {
    let root = cache_root()?;
    let url = index_url();
    let transport = GitTarballTransport;

    match cmd {
        RegistryCmd::List { refresh } => {
            let opts = RunOptions {
                transport: &transport,
                cache_root: root,
                index_url: url,
                refresh,
                verbose,
            };
            let mut stdout = std::io::stdout();
            crate::registry::handle_list(&opts, &mut stdout)
        }
        RegistryCmd::Show { name, refresh } => {
            let opts = RunOptions {
                transport: &transport,
                cache_root: root,
                index_url: url,
                refresh,
                verbose,
            };
            let mut stdout = std::io::stdout();
            crate::registry::handle_show(&opts, &name, &mut stdout)
        }
        RegistryCmd::Fetch {
            name,
            version,
            latest,
            refresh,
        } => {
            let opts = RunOptions {
                transport: &transport,
                cache_root: root,
                index_url: url,
                refresh,
                verbose,
            };
            let mut stdout = std::io::stdout();
            let mut stderr = std::io::stderr();
            crate::registry::handle_fetch(
                &opts,
                &name,
                version,
                latest,
                &mut stdout,
                &mut stderr,
                terminal::Style::stdout(),
            )
        }
        RegistryCmd::Run {
            name,
            version,
            latest,
            refresh,
            force,
            params,
        } => {
            let opts = RunOptions {
                transport: &transport,
                cache_root: root,
                index_url: url,
                refresh,
                verbose,
            };
            let prepared = crate::registry::prepare_run(&opts, &name, version, latest, &params)?;
            run_registry_entry(&prepared, force, &mut std::io::stdout())
        }
    }
}

#[cfg(test)]
mod tests;
