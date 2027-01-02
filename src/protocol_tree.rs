//! Tree-wide Protocol checks and README step-block generation:
//!
//! - `arc protocol check`: load every `arcform.yaml` under one or more directories
//!   through `Manifest::load`, verify every carried-script step (`uv@1`, `bun@1`,
//!   `uvr@1`) against its script file and pinned `sha256`, and report each loaded
//!   manifest and every refusal.
//! - `arc protocol readme`: render each Protocol's step-list block (the shell-step
//!   summary sentence and step table with SHA-256 fingerprints for `command:` steps)
//!   and compare it byte for byte with the generated block in `README.md`, or rewrite
//!   each block in place with `--write`.

use std::collections::BTreeSet;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

use crate::error::{Error, Result};
use crate::manifest::{MANIFEST_FILENAME, Manifest, Step};
use crate::protocol_files::{replace_file, resolves_inside};

/// The opening marker `arc protocol readme --write` writes above the generated block.
pub(crate) const OPEN_MARKER: &str = "<!-- protocol-steps: generated from arcform.yaml by arc protocol readme - do not edit this block by hand -->";

/// The closing marker below the generated block.
pub(crate) const CLOSE_MARKER: &str = "<!-- /protocol-steps -->";

/// Lowercase hex characters of SHA-256 kept for a `command:` step's fingerprint.
const FINGERPRINT_LENGTH: usize = 12;

/// One root walked for manifests, with the minimum number of manifests it must hold.
#[derive(Debug, Clone, PartialEq, Eq)]
struct WalkRoot {
    dir: PathBuf,
    floor: usize,
    explicit_floor: bool,
}

/// The result of walking one or more roots for `arcform.yaml` files.
#[derive(Debug)]
struct CollectedTree {
    /// Every manifest found, deduplicated and sorted.
    manifests: Vec<PathBuf>,
    /// Per-root census: `(dir, count_in_root, floor, explicit_floor)`.
    census: Vec<(PathBuf, usize, usize, bool)>,
}

/// Parse a `--floor DIR=N` argument.
pub(crate) fn parse_floor(raw: &str) -> Result<(PathBuf, usize)> {
    let Some((dir, count)) = raw.rsplit_once('=') else {
        return Err(Error::ProtocolCheckFault(format!(
            "invalid --floor '{raw}': expected DIR=N (for example datasets=15)"
        )));
    };
    let dir = dir.trim();
    if dir.is_empty() {
        return Err(Error::ProtocolCheckFault(format!(
            "invalid --floor '{raw}': directory before '=' cannot be empty"
        )));
    }
    let min = count.trim().parse::<usize>().map_err(|_| {
        Error::ProtocolCheckFault(format!(
            "invalid --floor '{raw}': '{}' is not a positive integer",
            count.trim()
        ))
    })?;
    if min == 0 {
        return Err(Error::ProtocolCheckFault(format!(
            "invalid --floor '{raw}': floor must be at least 1"
        )));
    }
    Ok((PathBuf::from(dir), min))
}

/// Depth-first walk collecting regular files named `arcform.yaml`.
///
/// Once a directory holds `arcform.yaml`, its subdirectories (such as `build/` or
/// `testdata/`) are not descended into. Hidden entries (names starting with `.`)
/// and symlinked directories are skipped.
pub(crate) fn walk_dir(dir: &Path, out: &mut Vec<PathBuf>) -> std::io::Result<()> {
    let manifest = dir.join(MANIFEST_FILENAME);
    match fs::symlink_metadata(&manifest) {
        Ok(meta) if meta.is_file() => {
            out.push(manifest);
            return Ok(());
        }
        Ok(_) => {
            return Err(std::io::Error::other(format!(
                "{} is not a regular file",
                manifest.display()
            )));
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }

    let mut entries: Vec<_> = fs::read_dir(dir)?.collect::<std::io::Result<_>>()?;
    entries.sort_by_key(fs::DirEntry::path);
    for entry in entries {
        let path = entry.path();
        if path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.starts_with('.'))
        {
            continue;
        }
        let meta = fs::symlink_metadata(&path)?;
        if meta.is_dir() {
            walk_dir(&path, out)?;
        }
    }
    Ok(())
}

/// Walk `dirs` and `floors`, enforcing every per-root floor and optional `total_min`.
///
/// Every named root must exist as a directory and hold at least its floor (default 1),
/// so an absent or emptied tree never passes silently.
fn collect_with_floors(
    dirs: &[PathBuf],
    floors: &[(PathBuf, usize)],
    total_min: Option<usize>,
) -> Result<CollectedTree> {
    if total_min == Some(0) {
        return Err(Error::ProtocolCheckFault(
            "--min must be at least 1".to_string(),
        ));
    }

    let mut roots: Vec<WalkRoot> = Vec::new();
    for dir in dirs {
        if !roots.iter().any(|r| r.dir == *dir) {
            roots.push(WalkRoot {
                dir: dir.clone(),
                floor: 1,
                explicit_floor: false,
            });
        }
    }
    for (dir, floor) in floors {
        if let Some(existing) = roots.iter_mut().find(|r| r.dir == *dir) {
            if existing.explicit_floor {
                return Err(Error::ProtocolCheckFault(format!(
                    "duplicate --floor for '{}'",
                    dir.display()
                )));
            }
            existing.floor = *floor;
            existing.explicit_floor = true;
        } else {
            roots.push(WalkRoot {
                dir: dir.clone(),
                floor: *floor,
                explicit_floor: true,
            });
        }
    }
    if roots.is_empty() {
        roots.push(WalkRoot {
            dir: PathBuf::from("."),
            floor: 1,
            explicit_floor: false,
        });
    }

    let mut seen_canonical: BTreeSet<PathBuf> = BTreeSet::new();
    let mut manifests: Vec<PathBuf> = Vec::new();
    let mut census: Vec<(PathBuf, usize, usize, bool)> = Vec::new();

    for root in &roots {
        if !root.dir.is_dir() {
            return Err(Error::ProtocolCheckFault(format!(
                "walk refused: {} is not a directory",
                root.dir.display()
            )));
        }
        let mut found = Vec::new();
        walk_dir(&root.dir, &mut found).map_err(|e| {
            Error::ProtocolCheckFault(format!("walk refused: walking {}: {e}", root.dir.display()))
        })?;
        found.sort();
        if found.len() < root.floor {
            return Err(Error::ProtocolCheckFault(format!(
                "walk refused: {} holds {} {MANIFEST_FILENAME} file(s), floor is {}",
                root.dir.display(),
                found.len(),
                root.floor
            )));
        }
        census.push((
            root.dir.clone(),
            found.len(),
            root.floor,
            root.explicit_floor,
        ));
        for path in found {
            let key = fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
            if seen_canonical.insert(key) {
                manifests.push(path);
            }
        }
    }

    manifests.sort();

    if let Some(min) = total_min
        && manifests.len() < min
    {
        return Err(Error::ProtocolCheckFault(format!(
            "walk refused: {} {MANIFEST_FILENAME} file(s) found, minimum is {min}",
            manifests.len()
        )));
    }

    Ok(CollectedTree { manifests, census })
}

/// Counts, refusals and deferred notes from verifying every carried-script step
/// (`uv@1`, `bun@1`, `uvr@1`) declared by one loaded manifest (top-level steps and steps
/// inside blocks).
#[derive(Default)]
struct ScriptCheck {
    checked: usize,
    verified: usize,
    refusals: Vec<String>,
    /// Steps whose `script:` or `sha256:` depends on a runtime `table:` or `file:` list,
    /// formatted as `(step_name, list_source)`.
    deferred: Vec<(String, String)>,
}

/// Refuse any templated `script:` path filled from a `for_each` item that escapes `dir`
/// lexically or through a symbolic link, matching block preflight in `runner/block_run.rs`.
fn check_filled_script_containment(
    template: &Step,
    filled: &Step,
    dir: &Path,
) -> std::result::Result<(), String> {
    for (path, _) in crate::block::filled_non_asset_local_paths(template, filled) {
        if crate::block::leaves_the_folder(&path)
            || !resolves_inside(dir, &dir.join(&path)).unwrap_or(false)
        {
            return Err(format!(
                "filled script path '{path}' resolves outside the Protocol folder {}",
                dir.display()
            ));
        }
    }
    Ok(())
}

fn verify_manifest_carried_scripts(manifest: &Manifest, dir: &Path) -> ScriptCheck {
    let mut out = ScriptCheck::default();
    for step in manifest.leaves() {
        let Some(op_ref) = step.op.as_deref() else {
            continue;
        };
        let Ok(op) = crate::operator::resolve(op_ref) else {
            continue;
        };
        if !crate::operator::pinned_script::runs_a_carried_script(op.name()) {
            continue;
        }
        let step_name = step.name.trim();
        let with_map = step.with.as_ref().and_then(serde_yaml::Value::as_mapping);
        let raw_script = with_map
            .and_then(|m| m.get("script"))
            .and_then(serde_yaml::Value::as_str);
        let raw_sha = with_map
            .and_then(|m| m.get("sha256"))
            .and_then(serde_yaml::Value::as_str);
        let script_templated = raw_script.is_some_and(crate::block::has_placeholder);
        let sha_templated = raw_sha.is_some_and(crate::block::has_placeholder);

        let templated_list = if script_templated || sha_templated {
            manifest
                .block_of(&step.name)
                .and_then(|b| b.for_each.as_ref().map(|list| (b, list)))
        } else {
            None
        };

        let Some((block, list)) = templated_list else {
            // Static script and pin (top-level, `only_if:`, `retry:`, or `for_each:` with
            // static `script:` and `sha256:`): `stand_in` is a no-op outside a list and
            // stands in for `{{column}}` in other fields inside one while keeping
            // `script:` and `sha256:` verbatim.
            out.checked += 1;
            let stood = crate::block::stand_in(step).expect("validated on load");
            match crate::operator::pinned_script::verify_carried_script(
                op.name(),
                stood.with.as_ref(),
                dir,
            ) {
                Ok(()) => out.verified += 1,
                Err(why) => out.refusals.push(format!(
                    "step '{step_name}': {}",
                    crate::block::restore(&why)
                )),
            }
            continue;
        };

        if list.values.is_some() {
            match crate::block::read_list(block, dir, Path::new(""), &manifest.inputs) {
                Ok(items) => {
                    for item in &items {
                        out.checked += 1;
                        match crate::block::fill(step, item) {
                            Ok(filled) => {
                                if let Err(why) =
                                    check_filled_script_containment(step, &filled, dir)
                                {
                                    out.refusals.push(format!(
                                        "step '{step_name}' (item '{}'): {why}",
                                        item.key
                                    ));
                                    continue;
                                }
                                match crate::operator::pinned_script::verify_carried_script(
                                    op.name(),
                                    filled.with.as_ref(),
                                    dir,
                                ) {
                                    Ok(()) => out.verified += 1,
                                    Err(why) => out.refusals.push(format!(
                                        "step '{step_name}' (item '{}'): {why}",
                                        item.key
                                    )),
                                }
                            }
                            Err(error) => out
                                .refusals
                                .push(format!("step '{step_name}' (item '{}'): {error}", item.key)),
                        }
                    }
                }
                Err(error) => {
                    out.refusals.push(format!("step '{step_name}': {error}"));
                }
            }
        } else {
            // List is read from a `table:` or `file:` at run time: check a static
            // `script:` exists as a regular file now, and report the step as not
            // verifiable until run time so it is never passed over silently.
            if !script_templated
                && let Some(script) = raw_script
                && let Err(why) = crate::operator::pinned_script::verify_script_file_present(
                    op.name(),
                    script,
                    dir,
                )
            {
                out.refusals.push(format!("step '{step_name}': {why}"));
                continue;
            }
            let source = list
                .table
                .as_deref()
                .map(|t| format!("table '{t}'"))
                .or_else(|| list.file.as_deref().map(|f| format!("file '{f}'")))
                .unwrap_or_else(|| "runtime list".to_string());
            out.deferred.push((step_name.to_string(), source));
        }
    }
    out
}

/// Run `arc protocol check`: load every manifest found under `dirs` and `floors`
/// through `Manifest::load`, verify every carried-script step's `sha256` pin against its
/// script file on disk, and print each verdict and a summary census.
pub(crate) fn run_protocol_check(
    dirs: &[PathBuf],
    floors: &[String],
    min: Option<usize>,
    out: &mut impl Write,
    err_out: &mut impl Write,
) -> Result<()> {
    let parsed_floors: Vec<(PathBuf, usize)> = floors
        .iter()
        .map(|raw| parse_floor(raw))
        .collect::<Result<_>>()?;
    let collected = collect_with_floors(dirs, &parsed_floors, min)?;

    let mut refused = 0usize;
    let mut checked_scripts = 0usize;
    let mut verified_scripts = 0usize;
    let mut deferred_scripts = 0usize;
    for path in &collected.manifests {
        let dir = path
            .parent()
            .expect("a manifest path always has a parent directory");
        match Manifest::load(dir) {
            Ok(manifest) => {
                let scripts = verify_manifest_carried_scripts(&manifest, dir);
                checked_scripts += scripts.checked;
                verified_scripts += scripts.verified;
                deferred_scripts += scripts.deferred.len();
                if !scripts.refusals.is_empty() {
                    refused += 1;
                    for refusal in &scripts.refusals {
                        writeln!(err_out, "REFUSED {}: {refusal}", path.display())?;
                    }
                } else {
                    // The steps that run something, those inside a block among them.
                    writeln!(
                        out,
                        "loaded  {} ({} step(s))",
                        path.display(),
                        manifest.leaves().len()
                    )?;
                    for block in manifest.blocks() {
                        writeln!(
                            out,
                            "        block '{}': {}",
                            block.name.trim(),
                            block_sentence(block)
                        )?;
                    }
                }
                for (step_name, source) in &scripts.deferred {
                    let prefix = if scripts.refusals.is_empty() {
                        "       ".to_string()
                    } else {
                        format!("deferred {}:", path.display())
                    };
                    writeln!(
                        out,
                        "{prefix} step '{step_name}': pinned script not verifiable until run time (depends on {source})"
                    )?;
                }
            }
            Err(error) => {
                refused += 1;
                writeln!(err_out, "REFUSED {}: {error}", path.display())?;
            }
        }
    }

    let total = collected.manifests.len();
    let loaded = total - refused;
    let show_census =
        collected.census.len() > 1 || collected.census.iter().any(|(_, _, _, exp)| *exp);
    let mut summary =
        format!("protocol check: {loaded} of {total} manifest(s) loaded, {refused} refused");
    if show_census {
        let parts: Vec<String> = collected
            .census
            .iter()
            .map(|(dir, count, floor, _)| format!("{} {count} (floor {floor})", dir.display()))
            .collect();
        summary.push_str("; ");
        summary.push_str(&parts.join(", "));
    }
    if let Some(min) = min {
        summary.push_str(&format!("; min {min}"));
    }
    if checked_scripts > 0 {
        summary.push_str(&format!(
            "; {verified_scripts} of {checked_scripts} pinned script(s) verified"
        ));
    }
    if deferred_scripts > 0 {
        summary.push_str(&format!(
            "; {deferred_scripts} not verifiable until run time"
        ));
    }
    writeln!(out, "{summary}")?;

    if refused > 0 {
        return Err(Error::ProtocolCheckFailed(format!(
            "{refused} of {total} manifest(s) refused"
        )));
    }
    Ok(())
}

/// Whether `line` (without its line ending) is an opening `<!-- protocol-steps... -->` marker.
fn is_open_marker(line: &str) -> bool {
    let line = line.strip_suffix('\r').unwrap_or(line);
    let valid_prefix =
        line == "<!-- protocol-steps -->" || line.starts_with("<!-- protocol-steps:");
    valid_prefix && line.ends_with(" -->") && !line[4..line.len() - 4].contains("-->")
}

/// Whether `line` (without its line ending) is the closing `<!-- /protocol-steps -->` marker.
fn is_close_marker(line: &str) -> bool {
    line.strip_suffix('\r').unwrap_or(line) == CLOSE_MARKER
}

/// Locate the `(start, end)` byte range of the generated step block in `text`,
/// markers included.
///
/// With `create == true`, a README carrying neither marker returns `(text.len(), text.len())`
/// so the caller appends a new block under `## The step list`. Ambiguous layouts (two
/// openers, a stray closer, or a closer before its opener) are always refused.
fn locate_block(
    readme_path: &Path,
    text: &str,
    create: bool,
) -> std::result::Result<(usize, usize), String> {
    let mut opens: Vec<(usize, usize)> = Vec::new();
    let mut closes: Vec<(usize, usize)> = Vec::new();

    let mut offset = 0usize;
    for segment in text.split_inclusive('\n') {
        let content = segment.strip_suffix('\n').unwrap_or(segment);
        let content_no_cr = content.strip_suffix('\r').unwrap_or(content);
        let end = offset + content_no_cr.len();
        if is_open_marker(content_no_cr) {
            opens.push((offset, end));
        }
        if is_close_marker(content_no_cr) {
            closes.push((offset, end));
        }
        offset += segment.len();
    }

    if create && opens.is_empty() && closes.is_empty() {
        return Ok((text.len(), text.len()));
    }
    if opens.len() != 1 || closes.len() != 1 {
        let remedy = if opens.is_empty() && closes.is_empty() {
            "Add one with `arc protocol readme --write`"
        } else {
            "Delete the extra marker(s) and leave exactly one pair"
        };
        return Err(format!(
            "{}: needs exactly one generated step block - found {} opening marker(s) and {} \
             closing marker(s). {remedy} (the opening marker is a single line: {OPEN_MARKER})",
            readme_path.display(),
            opens.len(),
            closes.len()
        ));
    }

    let start = opens[0].0;
    let end = closes[0].1;
    if end <= start {
        return Err(format!(
            "{}: the closing marker comes before the opening one",
            readme_path.display()
        ));
    }
    Ok((start, end))
}

/// SHA-256 fingerprint for a `command:` step, taking the first [`FINGERPRINT_LENGTH`]
/// lowercase hex characters of the decoded YAML command string's UTF-8 bytes.
fn command_fingerprint(command: &str) -> String {
    let digest = Sha256::digest(command.as_bytes());
    let mut hex = String::with_capacity(FINGERPRINT_LENGTH);
    for byte in &digest[..FINGERPRINT_LENGTH / 2] {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    hex
}

/// Format the "How it runs" cell for one validated step.
fn step_kind_cell(step: &Step) -> String {
    if let Some(sql) = &step.sql {
        format!("`sql: {}`", sql.trim())
    } else if let Some(check) = &step.check {
        format!("`check: {}`", check.trim())
    } else if let Some(measure) = &step.measure {
        format!("`measure: {}`", measure.trim())
    } else if let Some(op) = &step.op {
        format!("`op: {}`", op.trim())
    } else if let Some(command) = &step.command {
        format!(
            "`command:` (shell, sha256 `{}`)",
            command_fingerprint(command)
        )
    } else if step.wait.is_some() {
        "`wait:`".to_string()
    } else {
        // A block: it runs nothing itself, and holds the steps that do.
        format!("`steps:` {}", block_sentence(step).replace('|', "\\|"))
    }
}

/// When a block's steps run, in words, on one line: its list, its condition and its
/// retry. A list read from a table or a file and a condition's answer are not known
/// before the run, and the sentence says so.
fn block_sentence(block: &Step) -> String {
    let one_line = |text: &str| text.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut parts = Vec::new();
    if let Some(query) = &block.only_if {
        parts.push(format!(
            "only if: {}, asked when the run reaches it",
            one_line(query).trim_end_matches(';')
        ));
    }
    if let Some(list) = &block.for_each {
        if let Some(values) = &list.values {
            let word = if values.len() == 1 { "value" } else { "values" };
            parts.push(format!("for each of {} {word}", values.len()));
        } else if let Some(source) = list.table.as_deref().or(list.file.as_deref()) {
            parts.push(format!(
                "for each row of {}, read when the run reaches it",
                one_line(source)
            ));
        }
    }
    if let Some(retry) = &block.retry {
        parts.push(format!(
            "tried up to {} times while a check inside fails",
            retry.max_attempts
        ));
    }
    parts.join("; ")
}

/// Lifecycle hooks declared on `manifest`, in execution order.
fn declared_hooks(manifest: &Manifest) -> Vec<(&'static str, &Step)> {
    [
        ("on_init", manifest.hooks.on_init.as_ref()),
        ("on_success", manifest.hooks.on_success.as_ref()),
        ("on_failure", manifest.hooks.on_failure.as_ref()),
        ("on_exit", manifest.hooks.on_exit.as_ref()),
    ]
    .into_iter()
    .filter_map(|(label, opt)| opt.map(|step| (label, step)))
    .collect()
}

/// The derived summary sentence stating whether the Protocol runs any `command:` steps
/// or lifecycle hooks.
fn shell_step_sentence(manifest: &Manifest) -> String {
    // Each step that runs something, so a `command:` inside a block is counted and named.
    let steps = manifest.leaves();
    let hooks = declared_hooks(manifest);
    let total = steps.len();
    let hook_count = hooks.len();
    if total == 0 && hook_count == 0 {
        return "This Protocol declares no steps.".to_string();
    }
    let mut shells: Vec<String> = steps
        .iter()
        .filter(|s| s.command.is_some())
        .map(|s| format!("`{}`", s.name.trim()))
        .collect();
    for (label, hook) in &hooks {
        if hook.command.is_some() {
            shells.push(format!("`{}` (`hooks.{label}`)", hook.name.trim()));
        }
    }
    let hook_note = match hook_count {
        0 => String::new(),
        1 => " (plus 1 lifecycle hook)".to_string(),
        n => format!(" (plus {n} lifecycle hooks)"),
    };
    if shells.is_empty() {
        let has_checks_or_measures = steps.iter().any(|s| s.is_check() || s.is_measure());
        let waits = steps.iter().filter(|s| s.wait.is_some()).count();
        if waits > 0 {
            let step_word = if total == 1 { "step" } else { "steps" };
            let wait_word = if waits == 1 {
                "is a `wait:`"
            } else {
                "are `wait:` steps"
            };
            return format!(
                "This Protocol has {total} {step_word}{hook_note}, of which {waits} \
                 {wait_word}. This Protocol runs no opaque `command:`/shell step."
            );
        }
        if total == 0 {
            return format!(
                "This Protocol declares no pipeline steps{hook_note}. This Protocol runs no \
                 opaque `command:`/shell step."
            );
        }
        if total == 1 {
            if has_checks_or_measures {
                return format!(
                    "This Protocol has 1 step{hook_note}, a `check:` or `measure:` step. This \
                     Protocol runs no opaque `command:`/shell step."
                );
            }
            return format!(
                "This Protocol has 1 step{hook_note}, a `sql:` model or typed `op:` operator \
                 from the arcform catalog. This Protocol runs no opaque `command:`/shell step."
            );
        }
        if has_checks_or_measures {
            return format!(
                "All {total} steps{hook_note} are `sql:` models, `check:` or `measure:` steps, \
                 or typed `op:` operators from the arcform catalog. This Protocol runs no \
                 opaque `command:`/shell step."
            );
        }
        return format!(
            "All {total} steps{hook_note} are `sql:` models or typed `op:` operators from the \
             arcform catalog. This Protocol runs no opaque `command:`/shell step."
        );
    }
    let named = shells.join(", ");
    let lead = if total == 1 && hook_count == 0 {
        format!("1 step, which runs through an opaque `command:`/shell step: {named}.")
    } else {
        let step_word = if total == 1 { "step" } else { "steps" };
        let verb = if shells.len() == 1 { "runs" } else { "run" };
        format!(
            "{total} {step_word}{hook_note}, of which {} {verb} through an opaque \
             `command:`/shell step: {named}.",
            shells.len()
        )
    };
    format!(
        "{lead} A shell step is invisible to the engine's staleness model and carries \
         its interpreter and dependency pins inline, so what this Protocol guarantees \
         stops short of it. Each shell step's row carries a fingerprint of its command \
         line, so an edit to the line changes this block without the line being printed here."
    )
}

/// Render the full generated step block, markers included.
pub(crate) fn render_step_block(manifest: &Manifest) -> String {
    let hooks = declared_hooks(manifest);
    let mut lines = vec![
        OPEN_MARKER.to_string(),
        String::new(),
        shell_step_sentence(manifest),
    ];
    // top level: the table numbers the entries as written, and a block's steps under it.
    let entries = manifest.top_level_steps();
    if !entries.is_empty() || !hooks.is_empty() {
        lines.push(String::new());
        lines.push("| # | Step | How it runs |".to_string());
        lines.push("|---|---|---|".to_string());
        for (index, step) in entries.iter().enumerate() {
            lines.push(format!(
                "| {} | `{}` | {} |",
                index + 1,
                step.name.trim(),
                step_kind_cell(step)
            ));
            // A block's steps follow it, numbered under it, so a `command:` inside
            // one has its row and its fingerprint.
            for (inner_index, inner) in step.steps.iter().flatten().enumerate() {
                lines.push(format!(
                    "| {}.{} | `{}` | {} |",
                    index + 1,
                    inner_index + 1,
                    inner.name.trim(),
                    step_kind_cell(inner)
                ));
            }
        }
        for (label, hook) in &hooks {
            lines.push(format!(
                "| hook ({label}) | `{}` | {} |",
                hook.name.trim(),
                step_kind_cell(hook)
            ));
        }
    }
    lines.push(String::new());
    lines.push(CLOSE_MARKER.to_string());
    lines.join("\n")
}

/// Produce a readable line-by-line diff between `found` and `wanted`.
fn line_diff(readme_path: &Path, found: &str, wanted: &str) -> Vec<String> {
    let old: Vec<&str> = found.lines().collect();
    let new: Vec<&str> = wanted.lines().collect();
    let n = old.len();
    let m = new.len();

    // Standard LCS table; step blocks are small (tens to low hundreds of lines).
    let mut dp = vec![vec![0usize; m + 1]; n + 1];
    for i in (0..n).rev() {
        for j in (0..m).rev() {
            dp[i][j] = if old[i] == new[j] {
                dp[i + 1][j + 1] + 1
            } else {
                dp[i + 1][j].max(dp[i][j + 1])
            };
        }
    }

    let mut out = vec![
        format!("  --- {} (as written)", readme_path.display()),
        format!("  +++ {} (as the manifest declares)", readme_path.display()),
    ];
    let (mut i, mut j) = (0usize, 0usize);
    while i < n && j < m {
        if old[i] == new[j] {
            i += 1;
            j += 1;
        } else if dp[i + 1][j] >= dp[i][j + 1] {
            out.push(format!("  -{}", old[i]));
            i += 1;
        } else {
            out.push(format!("  +{}", new[j]));
            j += 1;
        }
    }
    while i < n {
        out.push(format!("  -{}", old[i]));
        i += 1;
    }
    while j < m {
        out.push(format!("  +{}", new[j]));
        j += 1;
    }
    out
}

/// Run `arc protocol readme`: check or rewrite each Protocol's README step block.
pub(crate) fn run_protocol_readme(
    dirs: &[PathBuf],
    write: bool,
    min: Option<usize>,
    out: &mut impl Write,
    err_out: &mut impl Write,
) -> Result<()> {
    let collected = collect_with_floors(dirs, &[], min)?;

    let mut disagreements: Vec<String> = Vec::new();
    let mut faults: Vec<String> = Vec::new();
    let mut written: Vec<PathBuf> = Vec::new();
    let mut examined = 0usize;

    for manifest_path in &collected.manifests {
        let dir = manifest_path
            .parent()
            .expect("a manifest path always has a parent directory");
        let readme_path = dir.join("README.md");

        if !readme_path.is_file() {
            faults.push(format!(
                "{} has no README.md beside it. Every Protocol describes itself to a reader; \
                 a manifest with no README is not skipped, it is a failure",
                manifest_path.display()
            ));
            continue;
        }
        match resolves_inside(dir, &readme_path) {
            Ok(true) => {}
            Ok(false) => {
                faults.push(format!(
                    "{} resolves outside the Protocol folder {}",
                    readme_path.display(),
                    dir.display()
                ));
                continue;
            }
            Err(error) => {
                faults.push(format!("{}: {error}", readme_path.display()));
                continue;
            }
        }

        let manifest = match Manifest::load(dir) {
            Ok(m) => m,
            Err(error) => {
                faults.push(format!("{}: {error}", manifest_path.display()));
                continue;
            }
        };

        let text = match fs::read_to_string(&readme_path) {
            Ok(t) => t,
            Err(error) => {
                faults.push(format!(
                    "{}: cannot read README.md: {error}",
                    readme_path.display()
                ));
                continue;
            }
        };

        let (start, end) = match locate_block(&readme_path, &text, write) {
            Ok(bounds) => bounds,
            Err(reason) => {
                faults.push(reason);
                continue;
            }
        };

        let eol = if text.contains("\r\n") { "\r\n" } else { "\n" };
        let wanted = render_step_block(&manifest);
        let found = &text[start..end];
        let found_norm = found.replace("\r\n", "\n");
        examined += 1;

        if write {
            if found_norm != wanted {
                let wanted_eol = if eol == "\r\n" {
                    wanted.replace('\n', "\r\n")
                } else {
                    wanted
                };
                let updated = if start == end {
                    let trimmed = text.trim_end_matches(['\r', '\n']);
                    if trimmed.is_empty() {
                        format!("## The step list{eol}{eol}{wanted_eol}{eol}")
                    } else {
                        format!("{trimmed}{eol}{eol}## The step list{eol}{eol}{wanted_eol}{eol}")
                    }
                } else {
                    format!("{}{}{}", &text[..start], wanted_eol, &text[end..])
                };
                let write_target = match fs::canonicalize(&readme_path) {
                    Ok(target) => target,
                    Err(error) => {
                        faults.push(format!(
                            "{}: cannot resolve README.md: {error}",
                            readme_path.display()
                        ));
                        continue;
                    }
                };
                if let Err(error) = replace_file(dir, &write_target, updated.as_bytes()) {
                    faults.push(format!(
                        "{}: cannot write README.md: {error}",
                        readme_path.display()
                    ));
                    continue;
                }
                written.push(readme_path);
            }
            continue;
        }

        if found_norm != wanted {
            disagreements.push(format!(
                "{}: its step block is not the step list {} declares",
                readme_path.display(),
                manifest_path.display()
            ));
            disagreements.extend(line_diff(&readme_path, &found_norm, &wanted));
        }
    }

    let total = collected.manifests.len();
    writeln!(
        out,
        "protocol readme: examined {examined} manifest(s) of {total} found"
    )?;
    for manifest_path in &collected.manifests {
        writeln!(out, "  {}", manifest_path.display())?;
    }

    if write && !written.is_empty() {
        writeln!(out, "\nprotocol readme: rewrote {} block(s)", written.len())?;
        for path in &written {
            writeln!(out, "  wrote {}", path.display())?;
        }
    }

    if !disagreements.is_empty() {
        writeln!(err_out)?;
        for line in &disagreements {
            writeln!(err_out, "{line}")?;
        }
    }

    if !faults.is_empty() {
        writeln!(
            err_out,
            "\nprotocol readme: {} of {total} manifest(s) could not be held to a README at all\n",
            faults.len()
        )?;
        for fault in &faults {
            writeln!(err_out, "  {fault}")?;
        }
        return Err(Error::ProtocolCheckFault(format!(
            "{} of {total} manifest(s) could not be checked against a README",
            faults.len()
        )));
    }

    if write {
        if written.is_empty() {
            writeln!(
                out,
                "\nprotocol readme: every block was already what the manifest declares"
            )?;
        }
        return Ok(());
    }

    if !disagreements.is_empty() {
        return Err(Error::ProtocolCheckFailed(format!(
            "{examined} manifest(s) checked, and a README does not match the Protocol it \
             describes; regenerate with `arc protocol readme --write`"
        )));
    }

    writeln!(
        out,
        "\nprotocol readme: every README's step list is its manifest's step list"
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_floor_accepts_dir_eq_n_and_refuses_bad_shapes() {
        assert_eq!(
            parse_floor("datasets=15").unwrap(),
            (PathBuf::from("datasets"), 15)
        );
        assert_eq!(
            parse_floor(" path/to/dir = 3 ").unwrap(),
            (PathBuf::from("path/to/dir"), 3)
        );
        for bad in [
            "datasets",
            "=5",
            "datasets=0",
            "datasets=abc",
            "datasets=-1",
        ] {
            let err = parse_floor(bad).unwrap_err();
            assert_eq!(err.exit_code(), 2, "{bad}: {err}");
        }
    }

    #[test]
    fn marker_detection_accepts_own_and_legacy_openers_and_ignores_inline_prose() {
        assert!(is_open_marker(OPEN_MARKER));
        assert!(is_open_marker(
            "<!-- protocol-steps: generated from arcform.yaml by scripts/check_protocol_readme.py — do not edit this block by hand -->"
        ));
        assert!(is_open_marker("<!-- protocol-steps -->"));
        assert!(!is_open_marker("<!-- protocol-steps-extra -->"));
        assert!(!is_open_marker("prose <!-- protocol-steps -->"));
        assert!(!is_open_marker("<!-- protocol-steps: a --> <!-- b -->"));
        assert!(is_close_marker(CLOSE_MARKER));
        assert!(is_close_marker(&format!("{CLOSE_MARKER}\r")));
        assert!(!is_close_marker("prose <!-- /protocol-steps -->"));
    }

    #[test]
    fn command_fingerprint_matches_sha256_prefix() {
        let cmd = "curl -o build/beta.zip https://example.invalid/beta.zip";
        let expected = format!("{:x}", Sha256::digest(cmd.as_bytes()));
        assert_eq!(command_fingerprint(cmd), expected[..12]);
        assert_ne!(
            command_fingerprint(cmd),
            command_fingerprint("curl -o build/beta.zip https://example.invalid/beta.tgz")
        );
    }

    #[test]
    fn a_wait_is_not_called_a_model_or_an_operator() {
        let manifest = Manifest::from_yaml_str(
            "name: p\nsteps:\n  - name: s\n    sql: s.sql\n  - name: w\n    wait:\n      for: { sec: 1 }\n",
        )
        .unwrap();
        let rendered = render_step_block(&manifest);
        assert!(
            rendered.contains(
                "This Protocol has 2 steps, of which 1 is a `wait:`. This Protocol runs no opaque `command:`/shell step."
            ),
            "{rendered}"
        );
        assert!(rendered.contains("| 2 | `w` | `wait:` |"), "{rendered}");
    }

    #[test]
    fn a_shell_step_inside_a_block_is_named_and_fingerprinted() {
        let with = |command: &str| {
            Manifest::from_yaml_str(&format!(
                "name: p\nsteps:\n  - name: b\n    only_if: \"SELECT true\"\n    steps:\n      - name: fetch\n        command: {command}\n"
            ))
            .unwrap()
        };
        let rendered = render_step_block(&with("./run.sh"));
        assert!(
            rendered
                .contains("1 step, which runs through an opaque `command:`/shell step: `fetch`."),
            "{rendered}"
        );
        assert!(!rendered.contains("runs no opaque"), "{rendered}");
        assert!(
            rendered.contains(&format!(
                "| 1.1 | `fetch` | {} |",
                step_kind_cell(
                    &with("./run.sh").top_level_steps()[0]
                        .steps
                        .as_ref()
                        .unwrap()[0]
                )
            )),
            "{rendered}"
        );
        assert!(
            rendered.contains(&command_fingerprint("./run.sh")),
            "{rendered}"
        );
        assert_ne!(rendered, render_step_block(&with("./other.sh")));
    }

    #[test]
    fn render_step_block_handles_empty_ops_checks_shells_and_hooks() {
        let empty_manifest = Manifest::from_yaml_str("name: empty\nsteps: []\n").unwrap();
        let empty = render_step_block(&empty_manifest);
        assert!(
            empty.contains("This Protocol declares no steps."),
            "{empty}"
        );
        assert!(!empty.contains("| # |"), "{empty}");

        let ops_only = Manifest::from_yaml_str(
            "\
name: alpha
steps:
  - name: fetch
    op: http_fetch@1
    with:
      url: https://example.invalid/a.csv
      out: build/a.csv
  - name: load
    sql: models/load.sql
",
        )
        .unwrap();
        let rendered_ops = render_step_block(&ops_only);
        assert!(
            rendered_ops.contains(
                "All 2 steps are `sql:` models or typed `op:` operators from the arcform catalog."
            ),
            "{rendered_ops}"
        );
        assert!(rendered_ops.contains("| 1 | `fetch` | `op: http_fetch@1` |"));
        assert!(rendered_ops.contains("| 2 | `load` | `sql: models/load.sql` |"));

        let with_check = Manifest::from_yaml_str(
            "\
name: beta
steps:
  - name: load
    sql: models/load.sql
  - name: gate
    check: checks/gate.sql
    risk: bad rows ship
  - name: count
    measure: measures/count.sql
",
        )
        .unwrap();
        let rendered_check = render_step_block(&with_check);
        assert!(
            rendered_check.contains(
                "All 3 steps are `sql:` models, `check:` or `measure:` steps, or typed `op:` operators"
            ),
            "{rendered_check}"
        );
        assert!(rendered_check.contains("| 2 | `gate` | `check: checks/gate.sql` |"));
        assert!(rendered_check.contains("| 3 | `count` | `measure: measures/count.sql` |"));

        let one_sql = Manifest::from_yaml_str(
            "\
name: solo_sql
steps:
  - name: load
    sql: models/load.sql
",
        )
        .unwrap();
        let rendered_solo_sql = render_step_block(&one_sql);
        assert!(
            rendered_solo_sql.contains(
                "This Protocol has 1 step, a `sql:` model or typed `op:` operator from the arcform catalog."
            ),
            "{rendered_solo_sql}"
        );

        let one_check = Manifest::from_yaml_str(
            "\
name: solo_check
steps:
  - name: gate
    check: checks/gate.sql
    risk: bad rows ship
",
        )
        .unwrap();
        let rendered_solo_check = render_step_block(&one_check);
        assert!(
            rendered_solo_check
                .contains("This Protocol has 1 step, a `check:` or `measure:` step."),
            "{rendered_solo_check}"
        );

        let one_shell = Manifest::from_yaml_str(
            "\
name: gamma
steps:
  - name: run_sh
    command: \"echo hi\"
",
        )
        .unwrap();
        let rendered_one = render_step_block(&one_shell);
        assert!(
            rendered_one
                .contains("1 step, which runs through an opaque `command:`/shell step: `run_sh`."),
            "{rendered_one}"
        );

        let two_steps_one_shell = Manifest::from_yaml_str(
            "\
name: gamma2
steps:
  - name: load
    sql: models/load.sql
  - name: run_sh
    command: \"echo hi\"
",
        )
        .unwrap();
        let rendered_two_one_shell = render_step_block(&two_steps_one_shell);
        assert!(
            rendered_two_one_shell.contains(
                "2 steps, of which 1 runs through an opaque `command:`/shell step: `run_sh`."
            ),
            "{rendered_two_one_shell}"
        );
        assert!(
            rendered_one.contains(&format!(
                "| 1 | `run_sh` | `command:` (shell, sha256 `{}`) |",
                command_fingerprint("echo hi")
            )),
            "{rendered_one}"
        );

        let two_shells = Manifest::from_yaml_str(
            "\
name: delta
steps:
  - name: first
    command: \"echo one\"
  - name: second
    command: \"echo two\"
",
        )
        .unwrap();
        let rendered_two = render_step_block(&two_shells);
        assert!(
            rendered_two.contains(
                "2 steps, of which 2 run through an opaque `command:`/shell step: `first`, `second`."
            ),
            "{rendered_two}"
        );

        let sql_with_shell_hook = Manifest::from_yaml_str(
            "\
name: hooked
steps:
  - name: load
    sql: models/load.sql
hooks:
  on_success:
    name: notify
    command: \"echo ok\"
",
        )
        .unwrap();
        let rendered_hooked = render_step_block(&sql_with_shell_hook);
        assert!(
            rendered_hooked.contains(
                "1 step (plus 1 lifecycle hook), of which 1 runs through an opaque `command:`/shell step: `notify` (`hooks.on_success`)."
            ),
            "{rendered_hooked}"
        );
        assert!(
            rendered_hooked.contains(&format!(
                "| hook (on_success) | `notify` | `command:` (shell, sha256 `{}`) |",
                command_fingerprint("echo ok")
            )),
            "{rendered_hooked}"
        );

        let only_sql_hooks = Manifest::from_yaml_str(
            "\
name: sql_hooks
steps: []
hooks:
  on_init:
    name: setup
    sql: hooks/setup.sql
  on_exit:
    name: cleanup
    sql: hooks/cleanup.sql
",
        )
        .unwrap();
        let rendered_sql_hooks = render_step_block(&only_sql_hooks);
        assert!(
            rendered_sql_hooks.contains(
                "This Protocol declares no pipeline steps (plus 2 lifecycle hooks). This Protocol runs no opaque `command:`/shell step."
            ),
            "{rendered_sql_hooks}"
        );
        assert!(
            rendered_sql_hooks.contains("| hook (on_init) | `setup` | `sql: hooks/setup.sql` |")
        );
        assert!(
            rendered_sql_hooks
                .contains("| hook (on_exit) | `cleanup` | `sql: hooks/cleanup.sql` |")
        );
    }

    #[test]
    fn line_diff_marks_removed_and_added_lines() {
        let diff = line_diff(Path::new("README.md"), "a\nb\nc\ne", "a\nB\nc\nd");
        assert!(diff.iter().any(|l| l == "  --- README.md (as written)"));
        assert!(
            diff.iter()
                .any(|l| l == "  +++ README.md (as the manifest declares)")
        );
        assert!(diff.iter().any(|l| l == "  -b"));
        assert!(diff.iter().any(|l| l == "  +B"));
        assert!(diff.iter().any(|l| l == "  -e"));
        assert!(diff.iter().any(|l| l == "  +d"));

        let trailing_removed = line_diff(Path::new("README.md"), "a\nb\n", "a\n");
        assert!(trailing_removed.iter().any(|l| l == "  -b"));
    }

    #[test]
    fn run_protocol_check_propagates_io_errors_on_refusal_and_deferred_notes() {
        struct FailAfter {
            allow_writes: usize,
        }
        impl Write for FailAfter {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                if self.allow_writes == 0 {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::BrokenPipe,
                        "write failed",
                    ));
                }
                self.allow_writes -= 1;
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let tmp = tempfile::tempdir().unwrap();
        // Refused carried-script step: failing err_out must return Err(Error::Io).
        let refused_dir = tmp.path().join("refused");
        fs::create_dir_all(&refused_dir).unwrap();
        fs::write(
            refused_dir.join("arcform.yaml"),
            format!(
                "name: r\nsteps:\n  - name: s\n    op: uv@1\n    with:\n      script: missing.py\n      sha256: \"{}\"\n      reads: [in.csv]\n      produces: [out.csv]\n",
                "0".repeat(64)
            ),
        )
        .unwrap();
        let mut out = Vec::new();
        let mut err_out = FailAfter { allow_writes: 0 };
        let err = run_protocol_check(&[refused_dir], &[], None, &mut out, &mut err_out)
            .expect_err("failing err_out must propagate Io error");
        assert!(matches!(err, Error::Io(_)), "expected Error::Io, got {err}");

        // Deferred runtime-list step: failing out on the deferred line must return Err(Error::Io).
        let deferred_dir = tmp.path().join("deferred");
        fs::create_dir_all(&deferred_dir).unwrap();
        fs::write(
            deferred_dir.join("arcform.yaml"),
            format!(
                "name: d\nsteps:\n  - name: listed\n    sql: listed.sql\n  - name: b\n    for_each: {{ table: listed, key: id }}\n    steps:\n      - name: s\n        op: uv@1\n        with:\n          script: \"scripts/{{{{f}}}}\"\n          sha256: \"{}\"\n          reads: [\"in/{{{{id}}}}.csv\"]\n          produces: [\"out/{{{{id}}}}.csv\"]\n",
                "0".repeat(64)
            ),
        )
        .unwrap();
        // First measure how many write() calls precede the deferred line by running once
        // against a counting sink, then fail specifically on the deferred line's write.
        let mut full_out = Vec::new();
        let mut full_err = Vec::new();
        run_protocol_check(
            std::slice::from_ref(&deferred_dir),
            &[],
            None,
            &mut full_out,
            &mut full_err,
        )
        .unwrap();
        let text = String::from_utf8(full_out).unwrap();
        assert!(text.contains("step 's': pinned script not verifiable until run time"));
        assert!(text.contains("1 not verifiable until run time"));
        // Fail on the write immediately after `loaded` + `block` lines (each writeln! does
        // one or more write calls; failing when `allow_writes` drops to 0 right after the
        // `block` line hits the deferred writeln!).
        struct FailOnDeferred;
        impl Write for FailOnDeferred {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                if std::str::from_utf8(buf)
                    .is_ok_and(|s| s.contains("not verifiable until run time"))
                {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::BrokenPipe,
                        "deferred write failed",
                    ));
                }
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let mut err_buf = Vec::new();
        let err = run_protocol_check(
            &[deferred_dir],
            &[],
            None,
            &mut FailOnDeferred,
            &mut err_buf,
        )
        .expect_err("failing out on deferred line must propagate Io error");
        assert!(matches!(err, Error::Io(_)), "expected Error::Io, got {err}");

        // Failing `loaded` and `block` writes must also propagate Io errors.
        struct FailOnContains(&'static str);
        impl Write for FailOnContains {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                if std::str::from_utf8(buf).is_ok_and(|s| s.contains(self.0)) {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::BrokenPipe,
                        "write failed",
                    ));
                }
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        for marker in ["loaded", "block", "not verifiable until run time"] {
            let err = run_protocol_check(
                &[tmp.path().join("deferred")],
                &[],
                None,
                &mut FailOnContains(marker),
                &mut Vec::new(),
            )
            .expect_err("failing out must propagate Io error");
            assert!(
                matches!(err, Error::Io(_)),
                "marker {marker}: expected Error::Io, got {err}"
            );
        }
    }

    #[test]
    fn check_filled_script_containment_fails_closed_when_root_missing() {
        let template_manifest = Manifest::from_yaml_str(&format!(
            "name: p\nsteps:\n  - name: b\n    for_each: {{ key: id, values: [{{ id: a, f: a.py }}] }}\n    steps:\n      - name: s\n        op: uv@1\n        with:\n          script: \"scripts/{{{{f}}}}\"\n          sha256: \"{}\"\n          reads: [\"in/{{{{id}}}}.csv\"]\n          produces: [\"out/{{{{id}}}}.csv\"]\n",
            "0".repeat(64)
        ))
        .unwrap();
        let step = template_manifest.leaves()[0];
        let block = template_manifest.block_of("s").unwrap();
        let items = crate::block::read_list(
            block,
            Path::new("."),
            Path::new(""),
            &template_manifest.inputs,
        )
        .unwrap();
        let filled = crate::block::fill(step, &items[0]).unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let missing_dir = tmp.path().join("does_not_exist");
        let err = check_filled_script_containment(step, &filled, &missing_dir)
            .expect_err("missing root dir must fail closed");
        assert!(
            err.contains("resolves outside the Protocol folder"),
            "{err}"
        );
    }
}
