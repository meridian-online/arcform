//! Recording an exploration as a step: the promotion half of the write path.
//!
//! # What this is for
//!
//! A viewer sitting on top of a protocol lets a person *explore* — filter,
//! select, derive — as transient queries over tables the pipeline has already
//! materialised. Exploration is free precisely because it is not durable.
//! The moment the person decides an exploration should become part of the
//! protocol, something has to translate it into the durable document: a SQL
//! file under `models/` and a step in `arcform.yaml` that names it. That
//! translation is [`record_step`], and it lives here — beside the splice
//! machinery in [`edit`](crate::edit) — so every tool records the same way
//! `arc` itself would.
//!
//! **Recording never runs anything.** What the person saw while exploring was
//! a query; what they recorded is a promise; only `arc run` makes the promise
//! true. This module writes files and returns — it opens no protocol's
//! database, runs none of a step's SQL, and fabricates no run state. The one
//! database it opens is an empty in-memory one, on which DuckDB parses a value
//! or a statement and runs none of it: see `duckdb_statement_count` and
//! [`recognise`]. A freshly recorded step is a step that has never run, and any
//! tool showing run state must say so.
//!
//! # Ownership: the marker is the license to regenerate
//!
//! A hand-written model carries authorship — comments, formatting, reasoning —
//! that a machine rewrite would destroy. A machine-written model carries none.
//! The line between them is drawn in the file itself: every file this module
//! writes opens with the one-line [`GENERATED_MARKER`] header, and only a file
//! that carries the header may be rewritten by [`amend_step_sql`]. A file
//! without it is refused with [`Error::HandAuthoredSql`], and the refusal
//! offers the remedy: record a *new* step downstream instead of rewriting
//! bytes this tool did not author. The manifest side needs no marker, because
//! manifest edits go through the splice path, which never rewrites untargeted
//! bytes in the first place.
//!
//! That same line settles what local history owes a regenerated model:
//! nothing, and permanently nothing. The marker marks the *absence* of
//! authorship, so the bytes an amend replaces carry none to lose, and they
//! are recoverable without a snapshot — a generated model is a function of
//! the manifest step that names it and the exploration it was recorded from.
//! Local history therefore snapshots the authored artifact, the manifest; a
//! generated model under `models/` is a recorded non-goal for that store, not
//! a gap in it. Whole-tree history is version control's tier, which the
//! [`history`](crate::history) store deliberately does not duplicate — the
//! internal `checkpoint` seam carries the full rationale.
//!
//! # Refusal discipline
//!
//! Every refusal leaves the protocol directory untouched, byte for byte. The
//! step name, provenance note and description are gated first — each is
//! spliced into durable text, so a name or note that would not read back as
//! itself (a newline, a `#`, a `:`), and a description that is empty or spans
//! lines, is refused before anything else happens, and the reloaded document
//! is checked to carry exactly the step that was asked for, its description
//! included.
//! The manifest splice is applied and gated **in memory first**; the generated
//! model is written only where no file exists; the manifest write is atomic;
//! and if a write fails partway, the just-written model — and `models/`
//! itself, when this promotion created it — is removed so no orphan survives
//! a failed promotion.

use std::cmp::Ordering;
use std::path::{Path, PathBuf};

use crate::edit::{
    PathPart, SpecEdit, ValidatedSpec, apply_edits, sequence_item_indent, write_atomic,
};
use crate::error::{Error, Result};
use crate::manifest::{MANIFEST_FILENAME, Manifest};
use crate::words::Stage;

mod table_ops;

/// The one-line header every generated model file opens with. The text after
/// the marker is the caller's provenance note — which tool wrote the file and
/// what interaction it captured. Presence of the marker on the first line is
/// what licenses [`amend_step_sql`] to rewrite the file; see the module docs.
pub const GENERATED_MARKER: &str = "-- generated:";

/// Whether `sql` carries the [`GENERATED_MARKER`] on its first line — i.e.
/// whether the record path is licensed to rewrite it. Leading whitespace on
/// the marker line is tolerated; a marker anywhere past the first line is not
/// a marker, it is a comment.
#[must_use]
pub fn sql_is_generated(sql: &str) -> bool {
    sql.lines()
        .next()
        .is_some_and(|line| line.trim_start().starts_with(GENERATED_MARKER))
}

/// An exploration ready to become a step — plain data, inspectable before it
/// touches any file, like [`SpecEdit`] before it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordedStep {
    /// The step's name in the manifest. Must be unique among the steps; the
    /// spec gate refuses a duplicate before anything is written. It is spliced
    /// into the manifest as a plain, unquoted YAML scalar, so it must read
    /// back as exactly itself: names carrying newlines or other control
    /// characters, `#`, `:`, surrounding whitespace, or a leading YAML
    /// indicator are refused up front — see [`record_step`].
    pub name: String,

    /// The SQL body the exploration compiled to. Written verbatim under the
    /// marker line; a missing final newline is added, nothing else is touched.
    pub sql: String,

    /// A one-line note of where this came from — tool, verb, target — recorded
    /// after the marker. Refused if it spans lines, because the marker header
    /// is one line by contract.
    pub provenance: String,

    /// The step's `description:` — one line saying what it does and why — or
    /// `None` for a step with none, which is spliced exactly as before the field
    /// existed. Written after `sql:`, as a plain scalar where that reads back as
    /// exactly itself and single-quoted where it would not. Refused if it is
    /// empty, spans lines or holds another control character.
    pub description: Option<String>,
}

/// Promote an exploration into the protocol at `dir`: write its SQL as a new
/// numbered model and splice a step naming it onto the end of `steps`.
///
/// The generated model lands at `models/NN_<name>.sql`, where `NN` continues
/// the highest number-prefixed model already present (a hand-authored,
/// unnumbered model neither collides nor moves). The spliced step carries
/// `name:` and `sql:`, then `description:` when the step has one, and nothing
/// else — inputs and outputs are discovered
/// from the SQL itself at load, exactly as they are for a hand-written step,
/// so the recorded step is indistinguishable in shape from one typed in an
/// editor.
///
/// Order of operations is refusal-first: the splice is applied and gated in
/// memory before any write, the model is written only where no file exists,
/// and the manifest write is atomic — with the model removed again if that
/// last write fails. A refusal at any point leaves the directory untouched.
///
/// Returns the model's path relative to `dir` (as the manifest cites it) and
/// the validated spec now on disk.
///
/// # Errors
///
/// [`Error::ManifestNotFound`] when `dir` has no spec;
/// [`Error::EditTarget`] when the step name would not splice faithfully
/// (empty, control characters, `#`, `:`, surrounding whitespace, a leading
/// YAML indicator — or, as the structural backstop, any name the reloaded
/// document does not read back verbatim), when `steps` is missing, when the
/// provenance note spans lines, or when the description
/// is empty, spans lines, holds another control character or does not read
/// back verbatim;
/// [`Error::GeneratedSqlExists`] when the model path is already occupied; the
/// loader's own error when the spliced result would not load — a duplicate
/// step name, most commonly.
pub fn record_step(dir: &Path, step: &RecordedStep) -> Result<(PathBuf, ValidatedSpec)> {
    valid_step_name(&step.name)?;
    one_line(&step.provenance)?;
    if let Some(description) = &step.description {
        valid_description(description)?;
    }
    record_gated(dir, step)
}

/// [`record_step`] past its gates on the name, the provenance note and the
/// description: the splice, the read-back check and the writes. The gates
/// refuse every value they can name, so a test reaches the read-back check
/// only by calling this with a value they would have refused.
fn record_gated(dir: &Path, step: &RecordedStep) -> Result<(PathBuf, ValidatedSpec)> {
    write_recorded(dir, step, &model_contents(&step.provenance, &step.sql))
}

/// [`record_gated`]'s order — the splice applied and checked in memory, the
/// model written where no file exists, the manifest written atomically, the
/// model removed if that write fails — with the bytes of the model given as
/// `contents`. Of `step` it reads the name and the description: its `sql` and
/// `provenance` are not written, so a caller that writes other bytes than
/// [`model_contents`] makes puts them in `contents` and leaves those two empty.
fn write_recorded(
    dir: &Path,
    step: &RecordedStep,
    contents: &str,
) -> Result<(PathBuf, ValidatedSpec)> {
    let manifest_path = dir.join(MANIFEST_FILENAME);
    if !manifest_path.exists() {
        return Err(Error::ManifestNotFound);
    }
    let original = std::fs::read_to_string(&manifest_path).map_err(|e| Error::FileRead {
        path: manifest_path.clone(),
        source: e,
    })?;
    // A manifest that does not load is refused for that first, before the
    // model's path is looked at; `spliced` loads it again to count its steps.
    Manifest::from_yaml_str(&original)?;

    // Where the model will land. Create mode: an occupied path is refused,
    // never overwritten — an existing file may carry authorship.
    let models_abs = dir.join("models");
    let filename = format!(
        "{:02}_{}.sql",
        next_model_number(&models_abs),
        filename_slug(&step.name)
    );
    let sql_cited = format!("models/{filename}");
    let sql_rel = Path::new("models").join(&filename);
    let sql_abs = models_abs.join(&filename);
    if sql_abs.exists() {
        return Err(Error::GeneratedSqlExists(sql_abs));
    }

    // The manifest splice, applied and gated in memory FIRST: a refusal here
    // means nothing has touched the disk.
    let validated = spliced(&original, step, &sql_cited)?;

    // Both writes are now committed to. The checkpoint seam fires before the
    // first byte changes on disk.
    checkpoint(dir);

    let models_dir_created = !models_abs.exists();
    std::fs::create_dir_all(&models_abs)?;
    if let Err(e) = write_atomic(&sql_abs, contents.as_bytes()) {
        remove_orphan_model(&sql_abs, &models_abs, models_dir_created);
        return Err(e);
    }

    if let Err(e) = validated.write_to(dir) {
        // Take the model back out: a failed promotion leaves no orphan.
        remove_orphan_model(&sql_abs, &models_abs, models_dir_created);
        return Err(e);
    }
    Ok((sql_rel, validated))
}

/// `original`, a manifest's text, with a step named `step.name` citing
/// `sql_cited` spliced onto the end of its `steps`, `step.description` as its
/// `description:` when it has one, gated and read back in memory: what
/// [`write_recorded`] writes, before it writes anything. The new item copies the
/// indentation of the last existing step, so the appended lines match the
/// document's own convention. Of `step` it reads the name and the description.
fn spliced(original: &str, step: &RecordedStep, sql_cited: &str) -> Result<ValidatedSpec> {
    let steps_before = Manifest::from_yaml_str(original)?.steps.len();
    let steps_path = vec![PathPart::Key("steps".to_string())];
    let item = |indent: &str| {
        let mut item = format!(
            "{indent}- name: {}\n{indent}  sql: {sql_cited}\n",
            step.name
        );
        if let Some(description) = &step.description {
            item.push_str(&format!(
                "{indent}  description: {}\n",
                description_scalar(description)
            ));
        }
        item
    };
    // A Protocol with no steps yet, as `arc create-protocol` writes it
    // (`steps: []`), has no step to copy the indentation of: its empty value is
    // replaced by a block sequence holding the new step, indented two spaces.
    // A manifest with no `steps` key at all is refused by the splice.
    let edit = if steps_before == 0 {
        SpecEdit::Replace {
            path: steps_path,
            value: format!("\n{}", item("  ").trim_end_matches('\n')),
        }
    } else {
        SpecEdit::Append {
            item: item(&sequence_item_indent(original, &steps_path)?),
            path: steps_path,
        }
    };
    let validated = apply_edits(original, &[edit])?;

    // The reloaded document is the arbiter: see [`reads_back`].
    reads_back(validated.manifest(), steps_before, step, sql_cited)?;
    Ok(validated)
}

/// Rewrite the SQL of the recorded step named `step_name` — permitted only
/// when the file on disk carries the [`GENERATED_MARKER`], which is the
/// license to regenerate. The file is replaced wholesale (marker line with the
/// new provenance, then the new body): a generated file has no authorship to
/// preserve, so there is nothing to splice around.
///
/// The manifest is not touched — the step still names the same file. Manifest-
/// side amendments (rename, reorder, delete, preconditions) are [`SpecEdit`]s
/// and go through the splice path as ever.
///
/// Returns the rewritten model's path relative to `dir`.
///
/// # Errors
///
/// [`Error::EditTarget`] when no step has that name, when the step is a
/// `command:`/`op:` step (no SQL to amend — record a new downstream step
/// instead), or when the provenance note spans lines;
/// [`Error::SqlFileNotFound`] when the manifest cites a file that is not
/// there; [`Error::HandAuthoredSql`] when the file lacks the marker — the
/// ownership refusal, with the downstream-step remedy in its message.
pub fn amend_step_sql(dir: &Path, step_name: &str, sql: &str, provenance: &str) -> Result<PathBuf> {
    one_line(provenance)?;

    let manifest = Manifest::load(dir)?;
    let Some(step) = manifest.steps.iter().find(|s| s.name == step_name) else {
        return Err(Error::EditTarget {
            path: "steps".to_string(),
            detail: format!("no step named '{step_name}'"),
        });
    };
    let Some(sql_rel) = step.sql.as_deref() else {
        return Err(Error::EditTarget {
            path: format!("steps.{step_name}"),
            detail: format!(
                "step '{step_name}' has no sql: file — its recipe was not machine-generated; \
                 record a new step downstream of it instead"
            ),
        });
    };

    let sql_abs = dir.join(sql_rel);
    let current = std::fs::read_to_string(&sql_abs).map_err(|_| Error::SqlFileNotFound {
        step: step_name.to_string(),
        path: sql_abs.clone(),
    })?;
    if !sql_is_generated(&current) {
        return Err(Error::HandAuthoredSql {
            step: step_name.to_string(),
            path: sql_abs,
        });
    }

    checkpoint(dir);
    write_atomic(&sql_abs, model_contents(provenance, sql).as_bytes())?;
    Ok(PathBuf::from(sql_rel))
}

// ------------------------------------------------------------------ internals

/// The seam every durable write passes through first. The local-history
/// store plugs in **above** this line, not inside it:
/// [`record_step_with_history`](crate::history::record_step_with_history)
/// snapshots the manifest before calling in here, refusing the write when
/// the snapshot cannot land. The bare road keeps this a no-op so the
/// ordering stays visible — the hook fires before the first byte moves —
/// and stays history-free on purpose for callers that bring their own net.
///
/// **Regenerating a model is outside that net, and permanently so.** The
/// rewrite in [`amend_step_sql`] passes through here too and takes no
/// snapshot of the bytes it replaces — by decision, not by omission. Three
/// facts settle it as a non-goal rather than a gap:
///
/// - Amend only ever rewrites a file carrying the [`GENERATED_MARKER`]; a
///   hand-authored model is refused with [`Error::HandAuthoredSql`]. So the
///   bytes it replaces hold no human authorship — no comments, reasoning or
///   formatting — and there is nothing irreplaceable for a snapshot to keep.
/// - A generated model is a *derivative*: it is a function of the manifest
///   step that names it and the exploration it was recorded from. The net
///   already snapshots the authored artifact — the manifest — and a manifest
///   restore brings the step back; the model regenerates from there. A model
///   snapshot would be a second copy of what the first already determines.
/// - Whole-tree history — every `models/*.sql` beside the spec — is version
///   control's tier, the one the local-history store deliberately does not
///   duplicate or automate (see the tiers in [`history`](crate::history)).
///   Bending a single-spec store into a working-tree mirror would erase the
///   line those tiers are drawn along.
///
/// Amend also leaves the manifest untouched — the step still names the same
/// file — so there is no manifest state for it to checkpoint either. Hence
/// `amend_step_sql` takes no history handle and there is no
/// `amend_step_sql_with_history` road; the frozen public surface in
/// `tests/public_surface.rs` is what holds it that way.
fn checkpoint(_dir: &Path) {}

/// Marker line plus body, with the single permitted normalisation: a missing
/// final newline is added.
fn model_contents(provenance: &str, sql: &str) -> String {
    let mut contents = format!("{GENERATED_MARKER} {provenance}\n{sql}");
    if !contents.ends_with('\n') {
        contents.push('\n');
    }
    contents
}

/// Characters YAML reserves as indicators: a plain scalar cannot open with
/// one, so a name that does would not read back as itself.
const YAML_INDICATORS: &str = "-?:,[]{}#&*!|>'\"%@`";

/// The step name is spliced into the manifest as a plain, unquoted YAML
/// scalar, so only a name YAML reads back exactly as written may pass —
/// anything else could smuggle structure into the durable document: a newline
/// injects manifest fields or whole steps, a `#` silently truncates the name
/// into a comment, a `:` opens a mapping. The refusals here are the clear,
/// named ones; the faithfulness check after the splice is the structural
/// backstop for anything not enumerated.
fn valid_step_name(name: &str) -> Result<()> {
    let refuse = |detail: String| {
        Err(Error::EditTarget {
            path: "(name)".to_string(),
            detail,
        })
    };
    if name.is_empty() {
        return refuse("the step name is empty".to_string());
    }
    if name.chars().any(char::is_control) {
        return refuse(format!(
            "the step name {name:?} contains a control character — a newline here would \
             inject fields or steps into the manifest"
        ));
    }
    if name != name.trim() {
        return refuse(format!(
            "the step name {name:?} has leading or trailing whitespace, which YAML would \
             silently drop"
        ));
    }
    if name.contains('#') {
        return refuse(format!(
            "the step name {name:?} contains '#', which YAML reads as a comment — the \
             recorded name would be silently truncated"
        ));
    }
    if name.contains(':') {
        return refuse(format!(
            "the step name {name:?} contains ':', which YAML reads as a mapping"
        ));
    }
    if name.starts_with(|c: char| YAML_INDICATORS.contains(c)) {
        return refuse(format!(
            "the step name {name:?} opens with a YAML indicator character, so it would \
             not read back as itself"
        ));
    }
    Ok(())
}

/// Take back the model-side writes of a promotion whose later write failed:
/// the just-written model is removed, and `models/` itself is removed when
/// this promotion created it — but only when nothing else has since landed in
/// it (removing a non-empty directory fails, and that failure is deliberately
/// ignored). A failed promotion thereby leaves the directory as it found it.
fn remove_orphan_model(sql_abs: &Path, models_abs: &Path, models_dir_created: bool) {
    let _ = std::fs::remove_file(sql_abs);
    if models_dir_created {
        let _ = std::fs::remove_dir(models_abs);
    }
}

/// The provenance note becomes the marker line, and the marker line is one
/// line; a note that spans lines would smuggle its tail into the SQL body.
fn one_line(provenance: &str) -> Result<()> {
    if provenance.contains('\n') || provenance.contains('\r') {
        return Err(Error::EditTarget {
            path: "(provenance)".to_string(),
            detail: "the provenance note must be a single line — it becomes the generated \
                     file's marker header"
                .to_string(),
        });
    }
    Ok(())
}

/// Whether `manifest`, reloaded from the spliced text, carries exactly the step
/// that was asked for: one step more than the `steps_before` it had, the last
/// of them named `step.name`, citing `sql_cited` and carrying `step.description`.
/// The name and description gates refuse the constructions they can name; this
/// refuses the ones they cannot — any value that parses but records something
/// other than itself.
fn reads_back(
    manifest: &Manifest,
    steps_before: usize,
    step: &RecordedStep,
    sql_cited: &str,
) -> Result<()> {
    let last = manifest.steps.last();
    let faithful = manifest.steps.len() == steps_before + 1
        && last
            .is_some_and(|last| last.name == step.name && last.sql.as_deref() == Some(sql_cited));
    if !faithful {
        return Err(Error::EditTarget {
            path: "(name)".to_string(),
            detail: format!(
                "the step name {:?} does not record faithfully — spliced into the manifest \
                 it reads back as something other than itself; use a plain single-line name",
                step.name
            ),
        });
    }
    if last.and_then(|last| last.description.as_deref()) != step.description.as_deref() {
        return Err(Error::EditTarget {
            path: "(description)".to_string(),
            detail: format!(
                "the description {:?} does not record faithfully — spliced into the manifest \
                 it reads back as something other than itself",
                step.description.as_deref().unwrap_or_default()
            ),
        });
    }
    Ok(())
}

/// Refuse a description that is not one line of text: empty or blank, holding
/// a line break — which YAML also reads in `\u{85}`, `\u{2028}` and
/// `\u{2029}` — or holding another control character. Each refusal names why.
fn valid_description(description: &str) -> Result<()> {
    let refuse = |detail: String| {
        Err(Error::EditTarget {
            path: "(description)".to_string(),
            detail,
        })
    };
    if description.trim().is_empty() {
        return refuse(
            "the description is empty — give one line saying what the step does and why, \
             or leave it out"
                .to_string(),
        );
    }
    if description
        .chars()
        .any(|c| matches!(c, '\n' | '\r' | '\u{85}' | '\u{2028}' | '\u{2029}'))
    {
        return refuse(format!(
            "the description {description:?} spans lines — a step's description is one line"
        ));
    }
    if description.chars().any(char::is_control) {
        return refuse(format!(
            "the description {description:?} contains a control character — a step's \
             description is one line of text"
        ));
    }
    Ok(())
}

/// `description` as the YAML scalar a step's `description:` is written with: the
/// text itself where YAML reads it back as exactly that string, and otherwise
/// single-quoted, its own `'` doubled — so a `:`, a `#`, a quote, a leading
/// indicator, surrounding spaces or a word YAML reads as another type (`true`,
/// `~`, `12`) read back as written.
fn description_scalar(description: &str) -> String {
    let plain = serde_yaml::from_str::<serde_yaml::Value>(&format!("d: {description}\n"))
        .ok()
        .and_then(|doc| doc.get("d").cloned());
    if plain == Some(serde_yaml::Value::String(description.to_string())) {
        description.to_string()
    } else {
        format!("'{}'", description.replace('\'', "''"))
    }
}

/// The step name, made safe for a filename: anything outside `[A-Za-z0-9_-]`
/// becomes `_`. The manifest keeps the real name; only the file on disk is
/// slugged. A name with nothing usable in it degrades to `step`.
fn filename_slug(name: &str) -> String {
    let slug: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if slug.chars().all(|c| c == '_') {
        "step".to_string()
    } else {
        slug
    }
}

/// One past the highest `NN_`-prefixed model in `models_dir` — `1` when the
/// directory is empty, absent, or holds only unnumbered (hand-named) models.
/// Numbering continues rather than fills gaps, so a deleted recording's number
/// is never silently reused.
fn next_model_number(models_dir: &Path) -> u32 {
    let mut max = 0;
    if let Ok(entries) = std::fs::read_dir(models_dir) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            let digits: String = name.chars().take_while(char::is_ascii_digit).collect();
            if !digits.is_empty()
                && name[digits.len()..].starts_with('_')
                && let Ok(n) = digits.parse::<u32>()
            {
                max = max.max(n);
            }
        }
    }
    max + 1
}

// ------------------------------------------------------------ the catalogue

/// The long name of the filter operation. The one place the name is written, so
/// renaming the operation is a change to this line alone.
const FILTER_ROWS: &str = "filter-rows";

/// The long name of the sort operation. The one place the name is written, as
/// [`FILTER_ROWS`] is. The operation is called `sort-rows` though its argument's
/// field reads `order by`: the verb comes first, the clause is what it writes.
const SORT_ROWS: &str = "sort-rows";

/// The long name of the operation that hides a column, written once as
/// [`FILTER_ROWS`] is.
const HIDE_COLUMN: &str = "hide-column";

/// The long name of the operation that renames a column, written once as
/// [`FILTER_ROWS`] is.
const RENAME_COLUMN: &str = "rename-column";

/// The long name of the operation that adds a column computed from a SQL
/// expression, written once as [`FILTER_ROWS`] is.
const DERIVE_COLUMN: &str = "derive-column";

/// The long name of the operation that converts a column to another type,
/// written once as [`FILTER_ROWS`] is.
const CAST_COLUMN: &str = "cast-column";

/// The long name of the operation that summarises the rows of a table, in groups
/// or as a whole, written once as [`FILTER_ROWS`] is.
const SUMMARISE_ROWS: &str = "summarise-rows";

/// The long name of the operation that keeps one row of each set of duplicates,
/// written once as [`FILTER_ROWS`] is.
const DEDUPE_ROWS: &str = "dedupe-rows";

/// The long name of the operation that keeps a given number of a table's rows,
/// the first in an order or as they come, written once as [`FILTER_ROWS`] is.
const LIMIT_ROWS: &str = "limit-rows";

/// The long name of the operation that samples rows or labels a train/test
/// split, written once as [`FILTER_ROWS`] is.
const SAMPLE_ROWS: &str = "sample-rows";

/// The long name of the operation that numbers or ranks rows, written once as
/// [`FILTER_ROWS`] is.
const NUMBER_ROWS: &str = "number-rows";

/// The long name of the operation that fills missing values down or up across
/// rows (or blanks out repeated values), written once as [`FILTER_ROWS`] is.
const FILL_ROWS: &str = "fill-rows";

/// The long name of the operation that expands each row into several rows from
/// a list column, delimited text or a range, written once as [`FILTER_ROWS`] is.
const EXPAND_ROWS: &str = "expand-rows";

/// The long name of the operation that applies a patch table joined on key
/// columns, written once as [`FILTER_ROWS`] is.
const PATCH_ROWS: &str = "patch-rows";

/// The long name of the operation that fills a column's missing values, written
/// once as [`FILTER_ROWS`] is.
const FILL_NULLS: &str = "fill-nulls";

/// The long name of the operation that joins a table to another, written once
/// as [`FILTER_ROWS`] is.
const JOIN_TABLES: &str = "join-tables";

/// The long name of the operation that stacks other tables' rows under a
/// table's, written once as [`FILTER_ROWS`] is.
const APPEND_ROWS: &str = "append-rows";

/// The long name of the operation that makes a table from a file, a glob of
/// files or a URL, written once as [`FILTER_ROWS`] is.
const READ_FILE: &str = "read-file";

/// The long name of the operation that places named columns first, keeping or
/// dropping the rest, written once as [`FILTER_ROWS`] is.
const REORDER_COLUMNS: &str = "reorder-columns";

/// The long name of the operation that splits one column into new columns or a
/// list column, written once as [`FILTER_ROWS`] is.
const SPLIT_COLUMN: &str = "split-column";

/// The long name of the operation that promotes a row to column headers,
/// demotes headers to a row, or cleans column names, written once as
/// [`FILTER_ROWS`] is.
const PROMOTE_HEADERS: &str = "promote-headers";

/// The long name of the operation that attaches structured metadata or a role
/// to a column as a DuckDB column comment, written once as [`FILTER_ROWS`] is.
const SET_COLUMN_METADATA: &str = "set-column-metadata";

/// The long name of the operation that encodes categorical values as numbers
/// or collapses indicator columns, written once as [`FILTER_ROWS`] is.
const ENCODE_COLUMN: &str = "encode-column";

/// The long name of the operation that rescales a numeric column, written once
/// as [`FILTER_ROWS`] is.
const SCALE_COLUMN: &str = "scale-column";

/// The long name of the operation that fits columns to a target schema,
/// written once as [`FILTER_ROWS`] is.
const MAP_SCHEMA: &str = "map-schema";

/// The long name of the operation that clusters near-duplicate text values,
/// written once as [`FILTER_ROWS`] is.
const CLUSTER_VALUES: &str = "cluster-values";

/// One SQL operation arc holds: what it is called, what it does, what it reads
/// and writes, and what it takes — described so that it can be recorded as a
/// step by name. The catalogue holds the description and nothing that runs.
pub(crate) struct Operation {
    /// The operation's identity: lower case, hyphenated, the verb first.
    pub(crate) long_name: &'static str,
    /// The stage of the analyst's work the operation belongs to.
    pub(crate) stage: Stage,
    /// One sentence saying what the operation does.
    pub(crate) summary: &'static str,
    /// Each thing the operation reads, in the order a caller names them:
    /// nothing, or one required table called `table` first, which a request's
    /// `on` fills.
    reads: &'static [Role],
    /// Each thing the operation's step writes.
    writes: &'static [Role],
    /// The operation's arguments as a JSON Schema.
    parameters: fn() -> serde_json::Value,
    /// The step's SQL, written from a recording whose arguments `parameters`
    /// has already admitted.
    sql: fn(&Recording) -> String,
    /// How a SQL statement is read as the operation, or `None` when the
    /// statement is not it. `None` in place of the reader for an operation no
    /// statement is read as yet.
    recognised: Option<fn(&Statement) -> Option<Reading>>,
    /// A check of the arguments taken together, run by [`Operation::admit`] once
    /// each value has passed its own, or `None` when each value checked alone is
    /// enough. It is for a gate no one value can be held to: [`DEDUPE_ROWS`]'
    /// `key` and `order_by` are written into one window, and are probed there
    /// together, and [`LIMIT_ROWS`]' `order_by` is followed by the step's
    /// `LIMIT`, and is probed with it.
    checks: Option<Checks>,
    /// A check of the tables read taken together, run by the record path once
    /// [`Operation::admit_reads`] has admitted them, or `None` when each role
    /// admitted alone is enough. [`JOIN_TABLES`] refuses one table in both its
    /// roles.
    reads_checks: Option<fn(&Reads) -> Result<()>>,
    /// What a person is told once the step is recorded, a sentence each, from
    /// the arguments it was recorded with, or `None` for an operation that has
    /// nothing to say. A note is not a refusal: the step is recorded, and the
    /// note says what the recording cannot show, such as a choice the step's
    /// SQL makes that the caller may not have meant.
    notes: Option<Notes>,
}

/// A check of an operation's arguments taken together: `Ok`, or the refusal.
type Checks = fn(&serde_json::Map<String, serde_json::Value>) -> Result<()>;

/// What is said of a recording once it is made: a sentence each, from the
/// arguments it was made with.
type Notes = fn(&serde_json::Map<String, serde_json::Value>) -> Vec<String>;

/// What a statement read as an operation is read to: the table the operation
/// is applied to, the tables it reads in its other roles, by role, and its
/// arguments — the `on`, `reads` and `arguments` of an [`OperationRequest`].
type Reading = (
    String,
    serde_json::Map<String, serde_json::Value>,
    serde_json::Map<String, serde_json::Value>,
);

/// What an operation's SQL is written from: the new step's name, which is also
/// the name of the table the step makes; the table the operation is applied to,
/// as given; every table it reads, by role; and the operation's arguments.
pub(crate) struct Recording<'a> {
    name: &'a str,
    /// The table in the role `table`, as `reads` holds it, or `""` for an
    /// operation that reads no table. Kept beside `reads` since each operation
    /// that reads one table writes its SQL from this alone.
    on: &'a str,
    /// Every table the operation reads, by role, as [`Operation::admit_reads`]
    /// admitted them.
    reads: &'a Reads,
    arguments: &'a serde_json::Map<String, serde_json::Value>,
}

/// The tables a request names for an operation to read, as
/// [`Operation::admit_reads`] admits them: each role of kind `table` the
/// request fills, in the order the operation reads them, with its tables in the
/// order given — one for a single role, one or more for a list. A role the
/// request leaves empty is absent.
#[derive(Debug, Default)]
pub(crate) struct Reads(Vec<(&'static str, Vec<String>)>);

impl Reads {
    /// The table in the single role `role`, or `""` when the role is not
    /// filled. A required role is filled once the reads are admitted, so a
    /// required table is present by then.
    pub(crate) fn one(&self, role: &str) -> &str {
        self.list(role).first().map_or("", String::as_str)
    }

    /// The tables in the role `role`, in the order given, or none when the role
    /// is not filled.
    pub(crate) fn list(&self, role: &str) -> &[String] {
        self.0
            .iter()
            .find(|(name, _)| *name == role)
            .map_or(&[], |(_, tables)| tables.as_slice())
    }

    /// Every table read, role by role in the operation's order, a list's in the
    /// order given: the tables a step of the protocol must make, and the ones a
    /// model's header names.
    pub(crate) fn tables(&self) -> impl Iterator<Item = &str> {
        self.0
            .iter()
            .flat_map(|(_, tables)| tables.iter().map(String::as_str))
    }
}

impl Recording<'_> {
    /// The string argument `key`, or `""` when it is absent. The arguments are
    /// checked against the operation's `parameters` before its SQL is written, so
    /// a required string is present by then.
    fn text(&self, key: &str) -> &str {
        self.arguments
            .get(key)
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default()
    }

    /// The string argument `key` as a column name, written as [`column_ident`]
    /// writes one: bare where DuckDB reads it bare as that column, quoted
    /// otherwise. A column argument is a name, not SQL, so this is the one way
    /// it reaches the step.
    fn column(&self, key: &str) -> String {
        column_ident(self.text(key))
    }
}

/// One thing a step reads or writes, named by the role it plays. An operation
/// and an operator describe what they read and write in this one shape.
///
/// A role is not an argument, so it is absent from the `parameters` schema. An
/// operation's is supplied by where the operation is asked from — the node in
/// view, the column under a cursor; an operator's is a key of its `with:` block,
/// taken out of `parameters` and described here instead.
pub(crate) struct Role {
    /// The role's name, unique among what the step reads, and among what it
    /// writes. An operator's is the `with:` key it is set under.
    pub(crate) name: &'static str,
    /// What kind of thing fills it: `table`, `file`, `directory` or `pattern`,
    /// the kinds of asset arc records; `column`; or `any`, for a role whose kind
    /// each value decides by how its name is written.
    pub(crate) kind: &'static str,
    /// Whether it is filled by a list of values rather than by one.
    pub(crate) list: bool,
    /// Whether a step cannot be recorded without it.
    pub(crate) required: bool,
    /// The `name` of an earlier role this one belongs to: a column is a column
    /// of a table. Set on a `column` role alone.
    pub(crate) of: Option<&'static str>,
    /// The fewest values a list takes. Set on a list alone.
    pub(crate) min_items: Option<u64>,
    /// One sentence saying what the role is to the step.
    pub(crate) description: &'static str,
}

/// A comparison a condition offers by word, with the SQL it is written as.
/// Offered, not enforced: a condition is any SQL condition.
struct Comparison {
    word: &'static str,
    sign: &'static str,
}

/// The comparisons a filter's condition offers, in the order they are offered.
const COMPARISONS: &[Comparison] = &[
    Comparison {
        word: "is",
        sign: "=",
    },
    Comparison {
        word: "is not",
        sign: "!=",
    },
    Comparison {
        word: "over",
        sign: ">",
    },
    Comparison {
        word: "under",
        sign: "<",
    },
    Comparison {
        word: "between",
        sign: "between",
    },
    Comparison {
        word: "is null",
        sign: "is null",
    },
];

/// The directions a sort's order offers by word, in the order they are offered.
/// A direction is a word and the SQL keyword it is written as, the shape a
/// [`Comparison`] has; offered, not enforced, since an order is any SQL clause.
const DIRECTIONS: &[Comparison] = &[
    Comparison {
        word: "ascending",
        sign: "asc",
    },
    Comparison {
        word: "descending",
        sign: "desc",
    },
];

/// What an operation's step writes: the one table it makes, which the step's
/// name names.
const STEP_TABLE: Role = Role {
    name: "out",
    kind: "table",
    list: false,
    required: true,
    of: None,
    min_items: None,
    description: "The table the step makes, which the step's name names.",
};

/// Every operation arc holds, in the order `arc operation list` prints them.
///
/// Each of these but [`READ_FILE`] reads a table, then the column it is asked
/// from, and a join the table it is joined to after them; the file read reads
/// no table. The column is not required: `arc operation record` records a step
/// from the tables and the arguments alone.
const CATALOGUE: &[Operation] = &[
    Operation {
        long_name: FILTER_ROWS,
        stage: Stage::Shape,
        summary: "Keeps the rows of a table for which a SQL condition holds.",
        reads: &[
            Role {
                name: "table",
                kind: "table",
                list: false,
                required: true,
                of: None,
                min_items: None,
                description: "The table whose rows are kept.",
            },
            Role {
                name: "column",
                kind: "column",
                list: false,
                required: false,
                of: Some("table"),
                min_items: None,
                description: "The column the condition is on; the condition may name others.",
            },
        ],
        writes: &[STEP_TABLE],
        parameters: filter_rows_parameters,
        sql: filter_rows_sql,
        recognised: Some(filter_rows_recognised),
        checks: None,
        reads_checks: None,
        notes: None,
    },
    Operation {
        long_name: SORT_ROWS,
        stage: Stage::Shape,
        summary: "Orders the rows of a table by a SQL `ORDER BY` clause.",
        reads: &[
            Role {
                name: "table",
                kind: "table",
                list: false,
                required: true,
                of: None,
                min_items: None,
                description: "The table whose rows are ordered.",
            },
            Role {
                name: "column",
                kind: "column",
                list: false,
                required: false,
                of: Some("table"),
                min_items: None,
                description: "The column the order is by; the order may name others.",
            },
        ],
        writes: &[STEP_TABLE],
        parameters: sort_rows_parameters,
        sql: sort_rows_sql,
        recognised: None,
        checks: None,
        reads_checks: None,
        notes: None,
    },
    Operation {
        long_name: HIDE_COLUMN,
        stage: Stage::Shape,
        summary: "Leaves one column out of a table, keeping every other column and every row.",
        reads: &[
            Role {
                name: "table",
                kind: "table",
                list: false,
                required: true,
                of: None,
                min_items: None,
                description: "The table a column is hidden from.",
            },
            Role {
                name: "column",
                kind: "column",
                list: false,
                required: false,
                of: Some("table"),
                min_items: None,
                description: "The column hidden, which the `column` argument names.",
            },
        ],
        writes: &[STEP_TABLE],
        parameters: hide_column_parameters,
        sql: hide_column_sql,
        recognised: None,
        checks: None,
        reads_checks: None,
        notes: None,
    },
    Operation {
        long_name: RENAME_COLUMN,
        stage: Stage::Shape,
        summary: "Renames one column of a table, keeping every column in its place and every row.",
        reads: &[
            Role {
                name: "table",
                kind: "table",
                list: false,
                required: true,
                of: None,
                min_items: None,
                description: "The table a column is renamed in.",
            },
            Role {
                name: "column",
                kind: "column",
                list: false,
                required: false,
                of: Some("table"),
                min_items: None,
                description: "The column renamed, which the `column` argument names.",
            },
        ],
        writes: &[STEP_TABLE],
        parameters: rename_column_parameters,
        sql: rename_column_sql,
        recognised: None,
        checks: None,
        reads_checks: None,
        notes: None,
    },
    Operation {
        long_name: DERIVE_COLUMN,
        stage: Stage::Shape,
        summary: "Adds one column to a table, computed for each row by a SQL expression, keeping every other column and every row.",
        reads: &[
            Role {
                name: "table",
                kind: "table",
                list: false,
                required: true,
                of: None,
                min_items: None,
                description: "The table a column is added to.",
            },
            Role {
                name: "column",
                kind: "column",
                list: false,
                required: false,
                of: Some("table"),
                min_items: None,
                description: "A column the expression reads, which `expression` may name with others.",
            },
        ],
        writes: &[STEP_TABLE],
        parameters: derive_column_parameters,
        sql: derive_column_sql,
        recognised: None,
        checks: None,
        reads_checks: None,
        notes: None,
    },
    Operation {
        long_name: CAST_COLUMN,
        stage: Stage::Shape,
        summary: "Converts one column of a table to another type, keeping every other column and every row.",
        reads: &[
            Role {
                name: "table",
                kind: "table",
                list: false,
                required: true,
                of: None,
                min_items: None,
                description: "The table a column is converted in.",
            },
            Role {
                name: "column",
                kind: "column",
                list: false,
                required: false,
                of: Some("table"),
                min_items: None,
                description: "The column converted, which the `column` argument names.",
            },
        ],
        writes: &[STEP_TABLE],
        parameters: cast_column_parameters,
        sql: cast_column_sql,
        recognised: None,
        checks: None,
        reads_checks: None,
        notes: None,
    },
    Operation {
        long_name: SUMMARISE_ROWS,
        stage: Stage::Shape,
        summary: "Summarises the rows of a table with SQL aggregates, one row for each group or one for the whole table.",
        reads: &[
            Role {
                name: "table",
                kind: "table",
                list: false,
                required: true,
                of: None,
                min_items: None,
                description: "The table whose rows are summarised.",
            },
            Role {
                name: "column",
                kind: "column",
                list: false,
                required: false,
                of: Some("table"),
                min_items: None,
                description: "A column the rows are grouped by or summarised over, which `group_by` or `aggregates` may name with others.",
            },
        ],
        writes: &[STEP_TABLE],
        parameters: summarise_rows_parameters,
        sql: summarise_rows_sql,
        recognised: None,
        checks: Some(summarise_rows_checks),
        reads_checks: None,
        notes: None,
    },
    Operation {
        long_name: DEDUPE_ROWS,
        stage: Stage::Shape,
        summary: "Keeps one row of each set of duplicates in a table: one of each set of identical rows, or the first in an order of each key's rows.",
        reads: &[
            Role {
                name: "table",
                kind: "table",
                list: false,
                required: true,
                of: None,
                min_items: None,
                description: "The table whose duplicate rows are dropped.",
            },
            Role {
                name: "column",
                kind: "column",
                list: false,
                required: false,
                of: Some("table"),
                min_items: None,
                description: "A column the rows are told apart by, which `key` may name with others.",
            },
        ],
        writes: &[STEP_TABLE],
        parameters: dedupe_rows_parameters,
        sql: dedupe_rows_sql,
        recognised: None,
        checks: Some(dedupe_rows_checks),
        reads_checks: None,
        notes: None,
    },
    Operation {
        long_name: LIMIT_ROWS,
        stage: Stage::Shape,
        summary: "Keeps or skips a given number of the rows of a table, in a SQL `ORDER BY` order or as they come.",
        reads: &[
            Role {
                name: "table",
                kind: "table",
                list: false,
                required: true,
                of: None,
                min_items: None,
                description: "The table whose rows are kept or skipped.",
            },
            Role {
                name: "column",
                kind: "column",
                list: false,
                required: false,
                of: Some("table"),
                min_items: None,
                description: "A column the rows are ordered by, which `order_by` may name with others.",
            },
        ],
        writes: &[STEP_TABLE],
        parameters: limit_rows_parameters,
        sql: limit_rows_sql,
        recognised: None,
        checks: Some(limit_rows_checks),
        reads_checks: None,
        notes: None,
    },
    Operation {
        long_name: SAMPLE_ROWS,
        stage: Stage::Shape,
        summary: "Takes a random or stratified sample of rows from a table, or adds a column labelling rows into training, validation and test splits.",
        reads: &[
            Role {
                name: "table",
                kind: "table",
                list: false,
                required: true,
                of: None,
                min_items: None,
                description: "The table whose rows are sampled or split.",
            },
            Role {
                name: "column",
                kind: "column",
                list: false,
                required: false,
                of: Some("table"),
                min_items: None,
                description: "A column the sample or split may stratify by, which `stratify_by` may name with others.",
            },
        ],
        writes: &[STEP_TABLE],
        parameters: sample_rows_parameters,
        sql: sample_rows_sql,
        recognised: None,
        checks: Some(sample_rows_checks),
        reads_checks: None,
        notes: None,
    },
    Operation {
        long_name: NUMBER_ROWS,
        stage: Stage::Shape,
        summary: "Adds a column numbering or ranking the rows of a table, in order or within groups.",
        reads: &[
            Role {
                name: "table",
                kind: "table",
                list: false,
                required: true,
                of: None,
                min_items: None,
                description: "The table whose rows are numbered or ranked.",
            },
            Role {
                name: "column",
                kind: "column",
                list: false,
                required: false,
                of: Some("table"),
                min_items: None,
                description: "A column the rows are ordered or grouped by, which `order_by` or `partition_by` may name with others.",
            },
        ],
        writes: &[STEP_TABLE],
        parameters: number_rows_parameters,
        sql: number_rows_sql,
        recognised: None,
        checks: Some(number_rows_checks),
        reads_checks: None,
        notes: None,
    },
    Operation {
        long_name: FILL_ROWS,
        stage: Stage::Shape,
        summary: "Fills missing values down or up across rows, or blanks out repeated values, in order or within groups.",
        reads: &[
            Role {
                name: "table",
                kind: "table",
                list: false,
                required: true,
                of: None,
                min_items: None,
                description: "The table whose rows are filled or blanked.",
            },
            Role {
                name: "column",
                kind: "column",
                list: false,
                required: false,
                of: Some("table"),
                min_items: None,
                description: "A column to fill or blank, which `columns` names.",
            },
        ],
        writes: &[STEP_TABLE],
        parameters: fill_rows_parameters,
        sql: fill_rows_sql,
        recognised: None,
        checks: Some(fill_rows_checks),
        reads_checks: None,
        notes: None,
    },
    Operation {
        long_name: EXPAND_ROWS,
        stage: Stage::Shape,
        summary: "Expands each row into several rows from a list column, delimited text or a per-row range.",
        reads: &[
            Role {
                name: "table",
                kind: "table",
                list: false,
                required: true,
                of: None,
                min_items: None,
                description: "The table whose rows are expanded.",
            },
            Role {
                name: "column",
                kind: "column",
                list: false,
                required: false,
                of: Some("table"),
                min_items: None,
                description: "A list or delimited text column to expand, which `column` names.",
            },
        ],
        writes: &[STEP_TABLE],
        parameters: expand_rows_parameters,
        sql: expand_rows_sql,
        recognised: None,
        checks: Some(expand_rows_checks),
        reads_checks: None,
        notes: None,
    },
    Operation {
        long_name: PATCH_ROWS,
        stage: Stage::Shape,
        summary: "Applies a patch table joined on key columns to update cells, overwrite cells including nulls, delete rows or insert new rows.",
        reads: &[
            Role {
                name: "table",
                kind: "table",
                list: false,
                required: true,
                of: None,
                min_items: None,
                description: "The table whose rows are patched.",
            },
            Role {
                name: "column",
                kind: "column",
                list: false,
                required: false,
                of: Some("table"),
                min_items: None,
                description: "A column of the table, which `keys` or `columns` may name with others.",
            },
            Role {
                name: "patch",
                kind: "table",
                list: false,
                required: true,
                of: None,
                min_items: None,
                description: "The patch table holding edits keyed by `keys`.",
            },
        ],
        writes: &[STEP_TABLE],
        parameters: patch_rows_parameters,
        sql: patch_rows_sql,
        recognised: None,
        checks: Some(patch_rows_checks),
        reads_checks: Some(patch_rows_reads_checks),
        notes: None,
    },
    Operation {
        long_name: FILL_NULLS,
        stage: Stage::Shape,
        summary: "Fills the missing values of one column of a table with a SQL expression, keeping every other column and every row.",
        reads: &[
            Role {
                name: "table",
                kind: "table",
                list: false,
                required: true,
                of: None,
                min_items: None,
                description: "The table whose missing values are filled.",
            },
            Role {
                name: "column",
                kind: "column",
                list: false,
                required: false,
                of: Some("table"),
                min_items: None,
                description: "The column whose missing values are filled, which the `column` argument names.",
            },
        ],
        writes: &[STEP_TABLE],
        parameters: fill_nulls_parameters,
        sql: fill_nulls_sql,
        recognised: None,
        checks: None,
        reads_checks: None,
        notes: None,
    },
    Operation {
        long_name: JOIN_TABLES,
        stage: Stage::Model,
        summary: "Joins a table to another on a key, keeping the rows the join's kind keeps.",
        reads: &[
            Role {
                name: "table",
                kind: "table",
                list: false,
                required: true,
                of: None,
                min_items: None,
                description: "The table joined to `other`, whose columns keep their names.",
            },
            Role {
                name: "column",
                kind: "column",
                list: false,
                required: false,
                of: Some("table"),
                min_items: None,
                description: "A column the join may be on, which `using` or `condition` may name with others.",
            },
            Role {
                name: "other",
                kind: "table",
                list: false,
                required: true,
                of: None,
                min_items: None,
                description: "The table joined to `table`, whose columns come through under `prefix`.",
            },
        ],
        writes: &[STEP_TABLE],
        parameters: join_tables_parameters,
        sql: join_tables_sql,
        recognised: None,
        checks: Some(join_tables_checks),
        reads_checks: Some(join_tables_reads_checks),
        notes: None,
    },
    Operation {
        long_name: APPEND_ROWS,
        stage: Stage::Model,
        summary: "Appends the rows of one or more tables to a table's, matching columns by name and keeping every row, duplicates included.",
        reads: &[
            Role {
                name: "table",
                kind: "table",
                list: false,
                required: true,
                of: None,
                min_items: None,
                description: "The table whose rows come first, and whose columns the result starts with.",
            },
            Role {
                name: "column",
                kind: "column",
                list: false,
                required: false,
                of: Some("table"),
                min_items: None,
                description: "A column of the table, for a caller that names one.",
            },
            Role {
                name: "other",
                kind: "table",
                list: true,
                required: true,
                of: None,
                min_items: Some(1),
                description: "The tables whose rows follow `table`'s, in the order given; a column one lacks is null in its rows.",
            },
        ],
        writes: &[STEP_TABLE],
        parameters: append_rows_parameters,
        sql: append_rows_sql,
        recognised: None,
        checks: None,
        reads_checks: None,
        notes: None,
    },
    Operation {
        long_name: READ_FILE,
        stage: Stage::Connect,
        summary: "Makes a table from a file, a glob of files or a URL, as DuckDB reads it.",
        reads: &[],
        writes: &[STEP_TABLE],
        parameters: read_file_parameters,
        sql: read_file_sql,
        recognised: None,
        checks: None,
        reads_checks: None,
        notes: Some(read_file_notes),
    },
    table_ops::PIVOT_TABLE_OP,
    table_ops::UNPIVOT_TABLE_OP,
    table_ops::TRANSPOSE_TABLE_OP,
    table_ops::ROLLUP_ROWS_OP,
    table_ops::WINDOW_COLUMN_OP,
    table_ops::NORMALISE_TABLE_OP,
    table_ops::SPLIT_TABLE_OP,
    table_ops::CORRELATE_COLUMNS_OP,
    Operation {
        long_name: REORDER_COLUMNS,
        stage: Stage::Shape,
        summary: "Places named columns first in the order given, keeping or dropping the rest.",
        reads: &[
            Role {
                name: "table",
                kind: "table",
                list: false,
                required: true,
                of: None,
                min_items: None,
                description: "The table whose columns are reordered or selected.",
            },
            Role {
                name: "column",
                kind: "column",
                list: false,
                required: false,
                of: Some("table"),
                min_items: None,
                description: "A column to reorder, which the `columns` argument may name with others.",
            },
        ],
        writes: &[STEP_TABLE],
        parameters: reorder_columns_parameters,
        sql: reorder_columns_sql,
        recognised: None,
        checks: Some(reorder_columns_checks),
        reads_checks: None,
        notes: None,
    },
    Operation {
        long_name: SPLIT_COLUMN,
        stage: Stage::Shape,
        summary: "Splits one column into new columns by delimiter or character position, or into a list column.",
        reads: &[
            Role {
                name: "table",
                kind: "table",
                list: false,
                required: true,
                of: None,
                min_items: None,
                description: "The table a column is split in.",
            },
            Role {
                name: "column",
                kind: "column",
                list: false,
                required: false,
                of: Some("table"),
                min_items: None,
                description: "The column split, which the `column` argument names.",
            },
        ],
        writes: &[STEP_TABLE],
        parameters: split_column_parameters,
        sql: split_column_sql,
        recognised: None,
        checks: Some(split_column_checks),
        reads_checks: None,
        notes: None,
    },
    Operation {
        long_name: PROMOTE_HEADERS,
        stage: Stage::Shape,
        summary: "Promotes a row to column headers, demotes headers into a first row, or cleans column names.",
        reads: &[
            Role {
                name: "table",
                kind: "table",
                list: false,
                required: true,
                of: None,
                min_items: None,
                description: "The table whose headers are promoted, demoted or cleaned.",
            },
            Role {
                name: "column",
                kind: "column",
                list: false,
                required: false,
                of: Some("table"),
                min_items: None,
                description: "A column of the table, for a caller that names one.",
            },
        ],
        writes: &[STEP_TABLE],
        parameters: promote_headers_parameters,
        sql: promote_headers_sql,
        recognised: None,
        checks: Some(promote_headers_checks),
        reads_checks: None,
        notes: None,
    },
    Operation {
        long_name: SET_COLUMN_METADATA,
        stage: Stage::Shape,
        summary: "Attaches structured metadata or an analytical role to one or more columns as DuckDB column comments, leaving their values unchanged.",
        reads: &[
            Role {
                name: "table",
                kind: "table",
                list: false,
                required: true,
                of: None,
                min_items: None,
                description: "The table whose columns are annotated.",
            },
            Role {
                name: "column",
                kind: "column",
                list: false,
                required: false,
                of: Some("table"),
                min_items: None,
                description: "The column annotated, which `column` (or an entry of `columns`) names.",
            },
        ],
        writes: &[STEP_TABLE],
        parameters: set_column_metadata_parameters,
        sql: set_column_metadata_sql,
        recognised: None,
        checks: Some(set_column_metadata_checks),
        reads_checks: None,
        notes: None,
    },
    Operation {
        long_name: ENCODE_COLUMN,
        stage: Stage::Shape,
        summary: "Encodes a categorical column as one-hot indicators, integer labels or target means, or collapses indicator columns into one.",
        reads: &[
            Role {
                name: "table",
                kind: "table",
                list: false,
                required: true,
                of: None,
                min_items: None,
                description: "The table whose categories are encoded or collapsed.",
            },
            Role {
                name: "column",
                kind: "column",
                list: false,
                required: false,
                of: Some("table"),
                min_items: None,
                description: "The column encoded, which `column` or `columns` names.",
            },
        ],
        writes: &[STEP_TABLE],
        parameters: encode_column_parameters,
        sql: encode_column_sql,
        recognised: None,
        checks: Some(encode_column_checks),
        reads_checks: None,
        notes: None,
    },
    Operation {
        long_name: SCALE_COLUMN,
        stage: Stage::Shape,
        summary: "Rescales a numeric column by z-score, min-max, robust IQR or logarithm, across the table or within partitions.",
        reads: &[
            Role {
                name: "table",
                kind: "table",
                list: false,
                required: true,
                of: None,
                min_items: None,
                description: "The table whose numeric column is rescaled.",
            },
            Role {
                name: "column",
                kind: "column",
                list: false,
                required: false,
                of: Some("table"),
                min_items: None,
                description: "The column rescaled, which the `column` argument names.",
            },
        ],
        writes: &[STEP_TABLE],
        parameters: scale_column_parameters,
        sql: scale_column_sql,
        recognised: None,
        checks: Some(scale_column_checks),
        reads_checks: None,
        notes: None,
    },
    Operation {
        long_name: MAP_SCHEMA,
        stage: Stage::Shape,
        summary: "Maps, renames, casts and fills columns to fit a declared target schema.",
        reads: &[
            Role {
                name: "table",
                kind: "table",
                list: false,
                required: true,
                of: None,
                min_items: None,
                description: "The table fitted to the target schema.",
            },
            Role {
                name: "column",
                kind: "column",
                list: false,
                required: false,
                of: Some("table"),
                min_items: None,
                description: "A column of the table, which entries in `mapping` may name.",
            },
        ],
        writes: &[STEP_TABLE],
        parameters: map_schema_parameters,
        sql: map_schema_sql,
        recognised: None,
        checks: Some(map_schema_checks),
        reads_checks: None,
        notes: None,
    },
    Operation {
        long_name: CLUSTER_VALUES,
        stage: Stage::Shape,
        summary: "Clusters near-duplicate text values by fingerprint, Soundex or edit distance and merges each cluster to its most common spelling or adds a matching key column.",
        reads: &[
            Role {
                name: "table",
                kind: "table",
                list: false,
                required: true,
                of: None,
                min_items: None,
                description: "The table whose text column is clustered.",
            },
            Role {
                name: "column",
                kind: "column",
                list: false,
                required: false,
                of: Some("table"),
                min_items: None,
                description: "The column clustered, which the `column` argument names.",
            },
        ],
        writes: &[STEP_TABLE],
        parameters: cluster_values_parameters,
        sql: cluster_values_sql,
        recognised: None,
        checks: Some(cluster_values_checks),
        reads_checks: None,
        notes: None,
    },
];

/// The `parameters` schema of [`FILTER_ROWS`]: one required string, `where`.
/// Closed to any other key, as an operator's `with:` schema is.
///
/// `where` is annotated rather than constrained. `x-kind` says what the value
/// is, and `x-comparisons` lists the comparisons offered by word; a JSON Schema
/// reader that does not know a key passes over it. The condition is recorded as
/// written, so the schema holds no `enum` and no `pattern` that would hold it
/// to the column or to the comparisons listed.
fn filter_rows_parameters() -> serde_json::Value {
    let comparisons: Vec<serde_json::Value> = COMPARISONS
        .iter()
        .map(|c| serde_json::json!({ "word": c.word, "sign": c.sign }))
        .collect();
    serde_json::json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "where": {
                "type": "string",
                "description": "Rows for which the condition holds are kept. \
                    The condition is any SQL condition on the table, recorded as written; \
                    the comparisons listed are the ones offered by word, not a limit.",
                "x-kind": "condition",
                "x-comparisons": comparisons,
            }
        },
        "required": ["where"],
    })
}

/// The SQL step of [`FILTER_ROWS`]: a table named for the step, holding the rows
/// of the table it is applied to for which the condition holds, made by
/// [`filter_rows_query`].
fn filter_rows_sql(recording: &Recording) -> String {
    format!(
        "CREATE OR REPLACE TABLE {} AS\n{};\n",
        quote_ident(recording.name),
        filter_rows_query(&from_ident(recording.on), recording.text("where")),
    )
}

/// The query a [`FILTER_ROWS`] step makes its table from: every column of the
/// table `from`, written as [`from_ident`] writes a table, and the rows for which
/// `condition` holds. The condition is written as given. [`filter_rows_sql`]
/// writes it into the step, and [`filter_rows_recognised`] asks DuckDB whether a
/// typed statement reads as it.
fn filter_rows_query(from: &str, condition: &str) -> String {
    format!("SELECT *\nFROM {from}\nWHERE {condition}")
}

/// The table and the arguments of [`FILTER_ROWS`], and no other read, when
/// `statement` is a filter of a table: when DuckDB reads it as the query the
/// operation's step writes, [`filter_rows_query`] of the table it reads and of
/// some condition cut from its own text, and reads it as the same query with
/// that condition inside parentheses. `None` when no condition is.
///
/// The table is the one DuckDB's tree names, written back through
/// [`from_ident_on`] as the step writes it, so a statement that reads a schema's
/// table, an alias or a file named in single quotes is not read as the
/// operation, and one that reads `"order"` is, the step writing the name in
/// quotes as the statement did. A file is told apart by its text alone: DuckDB
/// gives `FROM 'orders.csv'` the tree of a table called `orders.csv`, and its
/// text opens with the quote at the location DuckDB gives.
///
/// The condition is not cut out of the tree. DuckDB 2.0 gives a node its start
/// and its length, but the tree holds no node for a parenthesis, so a condition
/// that opens or closes with one would be cut short, and a comment inside it is in
/// no node at all. It is each text
/// [`conditions`] offers, tried in turn, and the first DuckDB reads to the same
/// statement is taken: so the condition is the text as typed, its parentheses,
/// strings and comments kept, and DuckDB decides where a string or a comment
/// ends. Each is tried twice, and taken when DuckDB reads both queries as the
/// statement. Inside parentheses, a candidate that runs on into a clause of its
/// own — `amount > 100 ORDER BY amount DESC`, a `LIMIT`, a `QUALIFY`, a
/// `WINDOW` — does not parse, where bare it would read as the statement it was
/// cut from. Bare, as the step writes it, a candidate whose `)` would close the
/// parentheses it is tried in — `amount > 100) ORDER BY (amount`, cut after a
/// `where` in a comment — does not parse, where inside them the query would
/// read as the statement, its `ORDER BY` included.
fn filter_rows_recognised(statement: &Statement) -> Option<Reading> {
    let from = &statement.tree["statements"][0]["node"]["from_table"];
    let written = from["query_location"]
        .as_u64()
        .and_then(|at| statement.text.as_bytes().get(at as usize));
    if written == Some(&b'\'') {
        return None;
    }
    from["table_name"].as_str().and_then(|on| {
        let from = from_ident_on(&statement.con, on);
        conditions(&statement.text)
            .find(|condition| {
                let enclosed = format!("(\n{condition}\n)");
                statement.reads_as(&filter_rows_query(&from, &enclosed))
                    && statement.reads_as(&filter_rows_query(&from, condition))
            })
            .map(|condition| {
                let arguments = [("where".to_string(), condition.into())];
                let reads = serde_json::Map::new();
                (on.to_string(), reads, arguments.into_iter().collect())
            })
    })
}

/// Each text a filter's condition can be in `text`: what follows each `where`,
/// in any case, cut at each `;`, `-` and `/` in it and at its end, and trimmed;
/// shortest first after each `where`, and each `where` in the order it is
/// written. Most are not a condition — a `where` in a name, a string or a
/// comment, a cut inside a string — and DuckDB, not this, says which is: see
/// [`filter_rows_recognised`]. A cut at a `;`, a `--` or a `/*` leaves a
/// statement's closing `;` and a comment after the condition out of it.
fn conditions(text: &str) -> impl Iterator<Item = &str> {
    let starts: Vec<usize> = text
        .to_ascii_lowercase()
        .match_indices("where")
        .map(|(at, keyword)| at + keyword.len())
        .collect();
    starts.into_iter().flat_map(move |start| {
        let after = &text[start..];
        after
            .match_indices([';', '-', '/'])
            .map(|(cut, _)| cut)
            .chain([after.len()])
            .map(move |cut| after[..cut].trim())
    })
}

/// The `parameters` schema of [`SORT_ROWS`]: one required string, `order_by`.
/// Closed to any other key, as [`filter_rows_parameters`] is.
///
/// `order_by` is annotated rather than constrained, and named by its key with no
/// `title`, the way `where` is. `x-kind` says the value is an order, and
/// `x-directions` lists the directions offered by word; a JSON Schema reader that
/// does not know a key passes over it. The order is recorded as written, so the
/// schema holds no `enum` and no `pattern` that would hold it to a column or to
/// the directions listed.
fn sort_rows_parameters() -> serde_json::Value {
    serde_json::json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "order_by": {
                "type": "string",
                "description": "The rows are put in the order this SQL `ORDER BY` clause gives, \
                    recorded as written; the order may name several columns, each with a direction. \
                    The directions listed are the ones offered by word, not a limit.",
                "x-kind": "order",
                "x-directions": directions(),
            }
        },
        "required": ["order_by"],
    })
}

/// The [`DIRECTIONS`] an order offers, as an `x-directions` annotation lists them:
/// each a word and its sign. [`sort_rows_parameters`] and
/// [`dedupe_rows_parameters`] annotate their `order_by` with it.
fn directions() -> Vec<serde_json::Value> {
    DIRECTIONS
        .iter()
        .map(|d| serde_json::json!({ "word": d.word, "sign": d.sign }))
        .collect()
}

/// The SQL step of [`SORT_ROWS`]: a table named for the step, holding the rows of
/// the table it is applied to in the order the clause gives. The table read is
/// written as [`from_ident`] writes it, and the order as given.
fn sort_rows_sql(recording: &Recording) -> String {
    format!(
        "CREATE OR REPLACE TABLE {} AS\nSELECT *\nFROM {}\nORDER BY {};\n",
        quote_ident(recording.name),
        from_ident(recording.on),
        recording.text("order_by"),
    )
}

/// The `parameters` schema of [`HIDE_COLUMN`]: one required string, `column`.
/// Closed to any other key, as [`filter_rows_parameters`] is.
///
/// `column` is a name, not SQL: `x-kind` says so, and the step writes it through
/// [`column_ident`], so a name holding a space, a `"` or a reserved word is
/// carried as that name and cannot break out of the `EXCLUDE`. An empty name is
/// refused when the step is recorded ([`Operation::admit`]).
fn hide_column_parameters() -> serde_json::Value {
    serde_json::json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "column": {
                "type": "string",
                "description": "The name of the column left out of the table, as the table names it; \
                    a name, not SQL, so a name that needs quotes is given without them. \
                    A name the table does not have fails the run.",
                "x-kind": "column",
                "x-of": ["table"],
            }
        },
        "required": ["column"],
    })
}

/// The SQL step of [`HIDE_COLUMN`]: a table named for the step, holding every
/// row of the table it is applied to and every column but the one named. The
/// table read is written as [`from_ident`] writes it, and the column as
/// [`column_ident`] does.
fn hide_column_sql(recording: &Recording) -> String {
    format!(
        "CREATE OR REPLACE TABLE {} AS\nSELECT * EXCLUDE ({})\nFROM {};\n",
        quote_ident(recording.name),
        recording.column("column"),
        from_ident(recording.on),
    )
}

/// The `parameters` schema of [`RENAME_COLUMN`]: two required strings, `column`
/// and `to`. Closed to any other key, as [`hide_column_parameters`] is.
///
/// Both are names, not SQL: `x-kind` says so, and the step writes each through
/// [`column_ident`], so a name holding a space, a `"` or a reserved word is
/// carried as that name and cannot break out of the `RENAME`. An empty name in
/// either is refused when the step is recorded ([`Operation::admit`]).
fn rename_column_parameters() -> serde_json::Value {
    serde_json::json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "column": {
                "type": "string",
                "description": "The name of the column renamed, as the table names it; \
                    a name, not SQL, so a name that needs quotes is given without them. \
                    A name the table does not have fails the run.",
                "x-kind": "column",
                "x-of": ["table"],
            },
            "to": {
                "type": "string",
                "description": "The name the column takes; a name, not SQL, \
                    so a name that needs quotes is given without them.",
                "x-kind": "column",
                "x-new": true,
            }
        },
        "required": ["column", "to"],
    })
}

/// The SQL step of [`RENAME_COLUMN`]: a table named for the step, holding every
/// row and every column of the table it is applied to, then an `ALTER TABLE` that
/// renames the column named by `column` to `to`, in the place it held. The table
/// read is written as [`from_ident`] writes it, and each column as
/// [`column_ident`] does.
///
/// It is two statements and not `SELECT * RENAME (..)` because that clause is
/// silent where a rename should fail: a `column` the table does not have renames
/// nothing, and a `to` that names another column gives the column a suffixed
/// name (`id_1`) rather than refusing. `ALTER TABLE .. RENAME COLUMN` makes
/// DuckDB refuse both when the step runs, and the run stops at the first
/// statement that fails.
///
/// The two are one transaction, so a failed `ALTER` leaves no table made under
/// the step's name with the column unrenamed: the run stops before the
/// `COMMIT`, and DuckDB rolls the open transaction back as the run ends.
fn rename_column_sql(recording: &Recording) -> String {
    let table = quote_ident(recording.name);
    format!(
        "BEGIN TRANSACTION;\nCREATE OR REPLACE TABLE {table} AS\nSELECT *\nFROM {};\nALTER TABLE {table} RENAME COLUMN {} TO {};\nCOMMIT;\n",
        from_ident(recording.on),
        recording.column("column"),
        recording.column("to"),
    )
}

/// The `parameters` schema of [`DERIVE_COLUMN`]: two required strings, `column`
/// and `expression`. Closed to any other key, as [`hide_column_parameters`] is.
///
/// `column` is the name of the new column, not SQL, written through
/// [`column_ident`] as [`rename_column_parameters`]' names are. `expression` is
/// SQL, recorded as written, so `x-kind` marks it an expression and
/// [`Operation::admit`] holds it to one: DuckDB must read it, in the probe
/// [`EXPRESSION`] writes, as one item of a select that reads no table.
fn derive_column_parameters() -> serde_json::Value {
    serde_json::json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "column": {
                "type": "string",
                "description": "The name of the new column; a name, not SQL, \
                    so a name that needs quotes is given without them. \
                    A name the table already has fails the run. \
                    The step adds the column as `__arc_derived` first and then renames it, \
                    so a table that already holds a column of that name is not one this operation can add to.",
                "x-kind": "column",
                "x-new": true,
            },
            "expression": {
                "type": "string",
                "description": "The SQL expression the new column holds for each row, \
                    recorded as written; it may name any column of the table.",
                "x-kind": "expression",
            }
        },
        "required": ["column", "expression"],
    })
}

/// The SQL step of [`DERIVE_COLUMN`]: a table named for the step, holding every
/// row and every column of the table it is applied to and, last, the expression
/// as a column called `__arc_derived`; then an `ALTER TABLE` that renames that
/// column to `column`. The table read is written as [`from_ident`] writes it, the
/// expression as given, and the column as [`column_ident`] does.
///
/// The new column is named by the `ALTER` and not by an alias in the select for
/// the reason [`rename_column_sql`] gives: a select whose alias names a column the
/// table already has gives the new one a suffixed name (`amount_1`) rather than
/// refusing, and `ALTER TABLE .. RENAME COLUMN` makes DuckDB refuse it when the
/// step runs. arc does not open the database when it records, so it cannot
/// refuse the clash then. `__arc_derived` is a name the step reserves: a table
/// that already holds a column called that is not one this operation can add to,
/// since the select would suffix the new column and the `ALTER` rename the old.
///
/// The two are one transaction, as [`rename_column_sql`]'s are, so a clash leaves
/// no table made under the step's name with the column under its temporary name.
fn derive_column_sql(recording: &Recording) -> String {
    let table = quote_ident(recording.name);
    format!(
        "BEGIN TRANSACTION;\nCREATE OR REPLACE TABLE {table} AS\nSELECT *, {} AS __arc_derived\nFROM {};\nALTER TABLE {table} RENAME COLUMN __arc_derived TO {};\nCOMMIT;\n",
        recording.text("expression"),
        from_ident(recording.on),
        recording.column("column"),
    )
}

/// The `parameters` schema of [`CAST_COLUMN`]: two required strings, `column`
/// and `type`. Closed to any other key, as [`hide_column_parameters`] is.
///
/// `column` is a name, not SQL, written through [`column_ident`]. `type` is SQL,
/// recorded as written, so `x-kind` marks it a type and [`Operation::admit`]
/// holds it to one: DuckDB must read it, in the probe [`TYPE`] writes, as the one
/// type of a `CAST`.
fn cast_column_parameters() -> serde_json::Value {
    serde_json::json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "column": {
                "type": "string",
                "description": "The name of the column converted, as the table names it; \
                    a name, not SQL, so a name that needs quotes is given without them. \
                    A name the table does not have fails the run.",
                "x-kind": "column",
                "x-of": ["table"],
            },
            "type": {
                "type": "string",
                "description": "The type the column is converted to: any DuckDB type, \
                    written as SQL (`VARCHAR`, `DECIMAL(10, 2)`, `INTEGER[]`). \
                    The conversion is a `CAST`, not a `TRY_CAST`, so a value that does not convert fails the run.",
                "x-kind": "type",
            }
        },
        "required": ["column", "type"],
    })
}

/// The SQL step of [`CAST_COLUMN`]: a table named for the step, holding every
/// row and every column of the table it is applied to, the one named converted
/// in place by `REPLACE`. The table read is written as [`from_ident`] writes it,
/// the type as given, and the column as [`column_ident`] does, twice.
///
/// One statement is enough: DuckDB fails the run when the column is not in the
/// table (`Column "nope" in REPLACE list not found`), and arc does not open the
/// database when it records, so it could not refuse the name then.
fn cast_column_sql(recording: &Recording) -> String {
    let column = recording.column("column");
    format!(
        "CREATE OR REPLACE TABLE {} AS\nSELECT * REPLACE (CAST({column} AS {}) AS {column})\nFROM {};\n",
        quote_ident(recording.name),
        recording.text("type"),
        from_ident(recording.on),
    )
}

/// The `parameters` schema of [`SUMMARISE_ROWS`]: a required string,
/// `aggregates`, and an optional one, `group_by`. Closed to any other key, as
/// [`hide_column_parameters`] is.
///
/// Both are SQL select lists, recorded as written, so `x-kind` marks each a
/// `select-list` and [`Operation::admit`] holds it to one: DuckDB must read it, in
/// the probe [`SELECT_LIST`] writes, as the items of a select that reads no
/// table. Whether an item of `aggregates` is an aggregate is left to DuckDB when
/// the step runs: arc does not sort functions into aggregates and others.
fn summarise_rows_parameters() -> serde_json::Value {
    serde_json::json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "aggregates": {
                "type": "string",
                "description": "What each row of the summary holds: a SQL select list of aggregates, \
                    recorded as written, each item of which may carry an alias \
                    (`count(*) AS n, sum(amount) AS total`). \
                    A column neither aggregated nor in `group_by` fails the run.",
                "x-kind": "select-list",
            },
            "group_by": {
                "type": "string",
                "description": "What the rows are grouped by: a SQL select list, recorded as written, \
                    each item of which may carry an alias (`date_trunc('month', at) AS month`). \
                    The step groups by each item by its place (`GROUP BY 1, 2`) and gives one row for each group, \
                    the items first, so an aggregate here fails the run, \
                    and a constant (`2`, `'note'`) is refused, since it is the same value for every row and so groups nothing (alone, it would make the whole table one group); \
                    without it, the step gives one row for the whole table (`GROUP BY ()`).",
                "x-kind": "select-list",
            }
        },
        "required": ["aggregates"],
    })
}

/// The SQL step of [`SUMMARISE_ROWS`]: a table named for the step, holding the
/// `group_by` items and then the `aggregates`, grouped by each `group_by` item by
/// its place, `GROUP BY 1, 2, …`; or, without `group_by`, the `aggregates` alone
/// grouped by nothing, `GROUP BY ()`, one row for the whole table. The table read
/// is written as [`from_ident`] writes it, and both lists as given.
///
/// The grouping is written by place so that a grouping item may carry an alias
/// and is not written twice, and so that it holds the `group_by` items and nothing
/// else: DuckDB fails the run when an item of `aggregates` is a column neither
/// aggregated nor grouped, or when an item of `group_by` is an aggregate. The
/// number of places is the number of items DuckDB reads in `group_by`'s own probe,
/// asked again here through [`probe_items`], so it counts what the gate admitted
/// and not commas; a `group_by` whose probe gives no items, which the gate would
/// not have admitted, is grouped by `()`, so the function writes SQL for any
/// recording and DuckDB judges it when the step runs. `GROUP BY ()` holds a
/// window alone, `count(*) OVER ()`, to one row, and fails the run on a bare
/// column, as a grouping would. arc does not open the database when it records,
/// so neither failure can be refused then.
fn summarise_rows_sql(recording: &Recording) -> String {
    let grouped = recording.arguments.get("group_by").and_then(|v| v.as_str());
    let (select, group_by) = match grouped {
        Some(group_by) => {
            // The probe's first and last items are its own, not `group_by`'s. A
            // `group_by` the gate has not admitted may give no probe at all, and
            // is grouped by nothing, which DuckDB then refuses on its own terms.
            let items = probe_items(&(SELECT_LIST.probe)(group_by))
                .map_or(0, |items| items.len().saturating_sub(2));
            let places: Vec<String> = (1..=items).map(|place| place.to_string()).collect();
            let places = if places.is_empty() {
                "()".to_string()
            } else {
                places.join(", ")
            };
            (format!("{group_by}, "), places)
        }
        None => (String::new(), "()".to_string()),
    };
    format!(
        "CREATE OR REPLACE TABLE {} AS\nSELECT {select}{}\nFROM {}\nGROUP BY {group_by};\n",
        quote_ident(recording.name),
        recording.text("aggregates"),
        from_ident(recording.on),
    )
}

/// Whether each item of `group_by`, already admitted as a select list, is
/// something that differs from row to row: an item DuckDB reads as a literal
/// constant ([`is_constant`]), read in the [`SELECT_LIST`] probe the gate
/// admitted, is refused naming `group_by`. The step groups by each item's place,
/// so `group_by=2` writes `SELECT 2, … GROUP BY 1` and groups by the number `2`,
/// not by the second column, and `group_by='note'` by the string: each is the
/// same value for every row, so it groups nothing, and alone it would make the
/// summary one row for the whole table. Only a literal is refused, the likely mistake for a column's place or
/// name; an item constant by other means, `1+0`, is the analyst's to avoid.
/// Without `group_by` there is no grouping, and nothing to check.
fn summarise_rows_checks(arguments: &serde_json::Map<String, serde_json::Value>) -> Result<()> {
    let Some(group_by) = arguments
        .get("group_by")
        .and_then(serde_json::Value::as_str)
    else {
        return Ok(());
    };
    let items = probe_items(&(SELECT_LIST.probe)(group_by)).unwrap_or_default();
    // The probe's first and last items are its own, not `group_by`'s.
    let listed = items.get(1..items.len().saturating_sub(1)).unwrap_or(&[]);
    if listed.iter().any(is_constant) {
        return Err(refused(format!(
            "the select list `group_by` of `{SUMMARISE_ROWS}` holds a constant, a number or a \
             string that is the same value for every row, not a column, so it groups nothing \
             (alone, it would make the whole table one group): {group_by}"
        )));
    }
    Ok(())
}

/// Whether `node`, an item of DuckDB's tree, is a literal constant — a number,
/// a string or `NULL` — which is the same value for every row it is written
/// into. [`summarise_rows_checks`] and [`dedupe_rows_checks`] refuse one where it
/// would group nothing or tie every row.
fn is_constant(node: &serde_json::Value) -> bool {
    node["class"] == "CONSTANT"
}

/// The `parameters` schema of [`DEDUPE_ROWS`]: two optional strings, `key` and
/// `order_by`, given together or not at all. Closed to any other key, as
/// [`hide_column_parameters`] is.
///
/// `dependentRequired` says each needs the other, and [`Operation::admit`] holds
/// the arguments to it. A key alone would keep an arbitrary row of each key, so
/// the step's table could differ from one run to the next; an order alone would
/// be a sort. `key` is SQL, recorded as written, so `x-kind` marks it a
/// `partition` and [`Operation::admit`] holds it to one: DuckDB must read it, in
/// the probe [`PARTITION`] writes, as the items of a select that reads no table.
/// `order_by` keeps [`sort_rows_parameters`]' annotation, an `order` with its
/// `x-directions`, and is checked as that clause; [`dedupe_rows_checks`] then
/// probes the two in the window the step writes.
fn dedupe_rows_parameters() -> serde_json::Value {
    serde_json::json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "key": {
                "type": "string",
                "description": "What tells one row's duplicates from another's: a SQL list of expressions, \
                    recorded as written, with no alias (`note`, `lower(note), id`). \
                    The step keeps one row for each key, the first in `order_by`, \
                    and `key` is given with `order_by` or not at all; \
                    without both, the step keeps one of each set of rows identical in every column (`SELECT DISTINCT *`).",
                "x-kind": "partition",
            },
            "order_by": {
                "type": "string",
                "description": "Which row of each key is kept: the first in the order this SQL `ORDER BY` clause gives, \
                    recorded as written, given with `key` or not at all. \
                    Where two rows of a key tie on the order, either may be kept. \
                    The directions listed are the ones offered by word, not a limit.",
                "x-kind": "order",
                "x-directions": directions(),
            }
        },
        "dependentRequired": {
            "key": ["order_by"],
            "order_by": ["key"],
        },
    })
}

/// The SQL step of [`DEDUPE_ROWS`]: a table named for the step. With `key` and
/// `order_by`, it holds every column of the rows the [`dedupe_rows_window`] numbers
/// first, one for each key; without them, one row of each set of rows identical in
/// every column, `SELECT DISTINCT *`. The table read is written as [`from_ident`]
/// writes it, and both arguments as given.
///
/// No tie-break over the whole row is added to the order: the order is the
/// analyst's statement of which row is kept, and where two rows of a key tie on
/// it, either may be.
fn dedupe_rows_sql(recording: &Recording) -> String {
    let from = from_ident(recording.on);
    let query = match recording.arguments.get("key").and_then(|v| v.as_str()) {
        Some(key) => format!(
            "SELECT *\nFROM {from}\nQUALIFY {} = 1",
            dedupe_rows_window(key, recording.text("order_by"))
        ),
        None => format!("SELECT DISTINCT *\nFROM {from}"),
    };
    format!(
        "CREATE OR REPLACE TABLE {} AS\n{query};\n",
        quote_ident(recording.name)
    )
}

/// The window a keyed [`DEDUPE_ROWS`] step numbers each key's rows in:
/// `row_number() OVER (PARTITION BY <key> ORDER BY <order_by>\n)`, both as given.
/// The newline before the `)` ends a `--` comment the order closes with, so the
/// comment cannot swallow the window's close. [`dedupe_rows_sql`] writes it into
/// the step, and [`dedupe_rows_checks`] into the probe of the two arguments.
fn dedupe_rows_window(key: &str, order_by: &str) -> String {
    format!("row_number() OVER (PARTITION BY {key} ORDER BY {order_by}\n)")
}

/// Whether `key` and `order_by`, each already admitted on its own, read together
/// as the one window the step writes: DuckDB must read
/// `SELECT <window> AS __arc_probe`, the [`dedupe_rows_window`] of the two, as a
/// bare select ([`bare_select`]) of one `WINDOW` item, the function `row_number`,
/// called [`SENTINEL`], over the window's default frame. An alias in the key,
/// which `PARTITION BY` does not take, does not parse; an order that closes the
/// window, `amount) = 1 OR (1`, leaves an item that is not the window; and one
/// that runs on into a frame or a `LIMIT` gives a frame that is not the default,
/// or does not parse. An order whose `;` ends the statement, `amount desc;`, is
/// refused for the `;` first ([`ends_no_statement`]), in the words a clause's
/// gives it. Without either argument there is no window, and nothing to check.
///
/// A literal constant in either is refused too, naming the argument
/// ([`is_constant`]). Inside `OVER` a constant is the same value for every row,
/// not a column's place as a number is in `sort-rows`' order: `key=1` would
/// make the whole table one key, and `order_by=2 desc` or `order_by='x'` would tie
/// every row, so the row kept would be arbitrary. Only a literal is refused, the
/// likely mistake for a column's place; an order that is constant by other means,
/// an uncorrelated subquery (`(SELECT max(id) FROM orders)`) or `1+0`, is the
/// analyst's to avoid.
fn dedupe_rows_checks(arguments: &serde_json::Map<String, serde_json::Value>) -> Result<()> {
    let text = |key| arguments.get(key).and_then(serde_json::Value::as_str);
    let (Some(key), Some(order_by)) = (text("key"), text("order_by")) else {
        return Ok(());
    };
    ends_no_statement("SELECT 1 ORDER BY ", "order", "order_by", order_by)?;
    let probe = format!("SELECT {} AS {SENTINEL}", dedupe_rows_window(key, order_by));
    let items = probe_items(&probe).filter(|_| !order_by.to_ascii_lowercase().contains(SENTINEL));
    let window = match items.as_deref() {
        Some([item])
            if item["alias"] == SENTINEL
                && item["class"] == "WINDOW"
                && item["function_name"] == "row_number"
                && item["start"] == "UNBOUNDED_PRECEDING"
                && item["end"] == "CURRENT_ROW_RANGE"
                && item["exclude_clause"] == "NO_OTHER" =>
        {
            item
        }
        _ => {
            return Err(refused(format!(
                "the partition key `key` and the order `order_by` of `{DEDUPE_ROWS}` do not read as one \
                 `row_number()` window, `PARTITION BY` the key `ORDER BY` the order: {key} / {order_by}"
            )));
        }
    };
    let mut partitions = window["partitions"].as_array().into_iter().flatten();
    let mut orders = window["orders"].as_array().into_iter().flatten();
    for (noun, name, value, holds) in [
        ("partition key", "key", key, partitions.any(is_constant)),
        (
            "order",
            "order_by",
            order_by,
            orders.any(|order| is_constant(&order["expression"])),
        ),
    ] {
        if holds {
            return Err(refused(format!(
                "the {noun} `{name}` of `{DEDUPE_ROWS}` holds a constant, which inside the window \
                 is the same value for every row, not a column, so every row would tie: {value}"
            )));
        }
    }
    Ok(())
}

/// The `parameters` schema of [`LIMIT_ROWS`]: two optional integers, `count`
/// and `offset`, each at least `0` and at most the largest `BIGINT`, the type
/// of DuckDB's `LIMIT` and `OFFSET`, and one optional string, `order_by`.
/// Closed to any other key, as [`hide_column_parameters`] is.
///
/// At least one of `count` or `offset` must be given, held by
/// [`limit_rows_checks`]. Both are JSON integers, and [`Operation::admit`]
/// holds each to its type, its `minimum` and its `maximum`; the command line
/// gives every `--arg` as a string, and [`typed_arguments`] turns one that
/// reads as an integer into that integer first. `order_by` keeps
/// [`sort_rows_parameters`]' annotation, an `order` with its `x-directions`,
/// and is checked as that clause; [`limit_rows_checks`] then probes it with
/// the `LIMIT` the step writes after it.
fn limit_rows_parameters() -> serde_json::Value {
    serde_json::json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "count": {
                "type": "integer",
                "minimum": 0,
                "maximum": i64::MAX,
                "description": "How many rows the step keeps, a whole number from 0: the first this many in `order_by`'s order \
                    (after skipping `offset` rows when given). Without an order, the rows kept are whichever come first, \
                    which DuckDB does not promise to be the same rows from one run to the next. \
                    A table with fewer rows keeps them all. At least one of `count` or `offset` is required.",
            },
            "offset": {
                "type": "integer",
                "minimum": 0,
                "maximum": i64::MAX,
                "description": "How many leading rows the step skips, a whole number from 0, in `order_by`'s order \
                    (or whichever come first without an order). Given without `count`, skips this many rows and keeps \
                    every remaining row. At least one of `count` or `offset` is required.",
            },
            "order_by": {
                "type": "string",
                "description": "Which rows come first: the order this SQL `ORDER BY` clause gives, recorded as written; \
                    the step's table holds the rows kept in that order. Where rows tie on the order at the cut, \
                    which of them are kept may differ from one run to the next. \
                    The directions listed are the ones offered by word, not a limit.",
                "x-kind": "order",
                "x-directions": directions(),
            }
        },
    })
}

/// The SQL step of [`LIMIT_ROWS`]: a table named for the step, holding `count`
/// rows after skipping `offset` rows of the table it is applied to, `ORDER BY`
/// the order when one is given. With `count` alone it writes `LIMIT <count>`,
/// with both `LIMIT <count> OFFSET <offset>`, and with `offset` alone
/// `OFFSET <offset>`. The table read is written as [`from_ident`] writes it,
/// the order as given, and the counts from their JSON integers. The `LIMIT` or
/// `OFFSET` opens a line of its own, which ends a `--` comment the order closes
/// with, so the comment cannot swallow the clause.
fn limit_rows_sql(recording: &Recording) -> String {
    let order = match recording.arguments.get("order_by").and_then(|v| v.as_str()) {
        Some(order_by) => format!("ORDER BY {order_by}\n"),
        None => String::new(),
    };
    let slice = match (
        recording.arguments.get("count"),
        recording.arguments.get("offset"),
    ) {
        (Some(count), Some(offset)) => format!("LIMIT {count} OFFSET {offset}"),
        (Some(count), None) => format!("LIMIT {count}"),
        (None, Some(offset)) => format!("OFFSET {offset}"),
        (None, None) => String::new(),
    };
    format!(
        "CREATE OR REPLACE TABLE {} AS\nSELECT *\nFROM {}\n{order}{slice};\n",
        quote_ident(recording.name),
        from_ident(recording.on),
    )
}

/// Whether `limit-rows`' arguments keep or skip rows and whether `order_by`,
/// already admitted as an order, stays an order once the step's `LIMIT` or
/// `OFFSET` follows it: at least one of `count` or `offset` must be given; and
/// when `order_by` is given, DuckDB must read `SELECT 1 ORDER BY <order_by>`, a
/// newline and `LIMIT 1`, as one select whose modifiers are one
/// `ORDER_MODIFIER` and then one `LIMIT_MODIFIER` with no `OFFSET`, and nothing
/// else. An order that brings a `LIMIT` of its own, `amount LIMIT 1`, does not
/// parse with `LIMIT 1` after it; one that brings an `OFFSET`, `amount OFFSET
/// 2`, parses into the probe's `LIMIT` with a non-null offset; and one that
/// ends its statement, `amount desc;`, is refused for its `;` first
/// ([`ends_no_statement`]). A constant is not refused: at the top of a
/// statement `ORDER BY 2` orders by the second column, as it does in
/// `sort-rows`.
fn limit_rows_checks(arguments: &serde_json::Map<String, serde_json::Value>) -> Result<()> {
    if !arguments.contains_key("count") && !arguments.contains_key("offset") {
        return Err(refused(format!(
            "`{LIMIT_ROWS}` needs `count`, `offset`, or both, and neither was given"
        )));
    }
    let Some(order_by) = arguments
        .get("order_by")
        .and_then(serde_json::Value::as_str)
    else {
        return Ok(());
    };
    ends_no_statement("SELECT 1 ORDER BY ", "order", "order_by", order_by)?;
    let probe = format!("SELECT 1 ORDER BY {order_by}\nLIMIT 1");
    let limited = on_reader(|con| tree(con, &probe))
        .flatten()
        .is_some_and(|tree| {
            let statements = tree["statements"].as_array().map(Vec::as_slice);
            let Some([statement]) = statements else {
                return false;
            };
            let node = &statement["node"];
            let modifiers = node["modifiers"].as_array().map(Vec::as_slice);
            node["type"] == "SELECT_NODE"
                && matches!(
                    modifiers,
                    Some([order, limit])
                        if order["type"] == "ORDER_MODIFIER"
                            && limit["type"] == "LIMIT_MODIFIER"
                            && limit["offset"].is_null()
                )
        });
    if limited {
        Ok(())
    } else {
        Err(refused(format!(
            "the order `order_by` of `{LIMIT_ROWS}` does not read as one `ORDER BY` the step's \
             `LIMIT` can follow: {order_by}"
        )))
    }
}

/// The sampling methods DuckDB's `USING SAMPLE` takes, as [`SAMPLE_ROWS`]
/// offers them.
const SAMPLE_METHODS: [&str; 3] = ["reservoir", "bernoulli", "system"];

/// The `parameters` schema of [`SAMPLE_ROWS`]: `count` or `percent` for random
/// or stratified sampling, optional `method` (`reservoir`, `bernoulli`,
/// `system`), optional `seed` for repeatability, optional `stratify_by` for
/// per-group sampling or splitting, and optional `split_column` (with
/// `percent` and optional `validation_percent`) to label every row into
/// `'train'`, `'validation'` and `'test'` splits. Closed to any other key.
fn sample_rows_parameters() -> serde_json::Value {
    serde_json::json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "count": {
                "type": "integer",
                "minimum": 0,
                "maximum": i64::MAX,
                "description": "How many rows to draw, a whole number from 0 (total, or per group when `stratify_by` is set). \
                    Mutually exclusive with `percent` and `split_column`.",
            },
            "percent": {
                "type": "number",
                "minimum": 0,
                "maximum": 100,
                "description": "What percentage of rows to draw (from 0 to 100), or the training share when `split_column` is set. \
                    Mutually exclusive with `count`.",
            },
            "method": {
                "type": "string",
                "enum": SAMPLE_METHODS,
                "description": "The DuckDB `USING SAMPLE` method: `reservoir` (default for `count`), \
                    `bernoulli` (default for `percent`; cannot be used with `count`) or `system`. \
                    Not used with `stratify_by` or `split_column`.",
            },
            "seed": {
                "type": "integer",
                "minimum": 0,
                "maximum": i64::MAX,
                "description": "Seed for repeatable sampling (`REPEATABLE (<seed>)` or a seeded row hash), a whole number from 0.",
            },
            "stratify_by": {
                "type": "string",
                "description": "A SQL list of expressions to stratify by, recorded as written, with no alias (`product`, `region, product`). \
                    Sampling or splitting runs independently within each stratum; a constant is refused.",
                "x-kind": "partition",
            },
            "split_column": {
                "type": "string",
                "description": "When set, keeps every row and adds a new column of this name holding `'train'` or `'test'` \
                    (and `'validation'` when `validation_percent` is set), using `percent` as the training share. \
                    A name, not SQL; a name the table already has fails the run. \
                    The step adds the column as `__arc_split` first and then renames it.",
                "x-kind": "column",
                "x-new": true,
            },
            "validation_percent": {
                "type": "number",
                "exclusiveMinimum": 0,
                "maximum": 100,
                "description": "Validation share percentage for a three-way split (`'train'`, `'validation'`, `'test'`). \
                    Requires `split_column`, and `percent + validation_percent` must be at most 100.",
            }
        },
    })
}

/// The SQL step of [`SAMPLE_ROWS`]:
///
/// - Plain sample (no `stratify_by`, no `split_column`): `USING SAMPLE
///   <method>(<count> ROWS|<percent> PERCENT)[ REPEATABLE (<seed>)]`.
/// - Stratified sample (`stratify_by`, no `split_column`): `QUALIFY
///   row_number() OVER (PARTITION BY <stratify_by> ORDER BY <hash_or_rand>) <=
///   <count_or_round_share>`.
/// - Train/test or train/validation/test split (`split_column`): a transaction
///   computing `__arc_rn` and `__arc_n` once, labelling `__arc_split`, and
///   renaming it to `split_column` with `ALTER TABLE` so column clashes fail.
fn sample_rows_sql(recording: &Recording) -> String {
    let table = quote_ident(recording.name);
    let from = from_ident(recording.on);
    let stratify = recording
        .arguments
        .get("stratify_by")
        .and_then(serde_json::Value::as_str);
    let seed = recording.arguments.get("seed");

    if recording.arguments.contains_key("split_column") {
        let split_col = recording.column("split_column");
        let part = stratify
            .map(|s| format!("PARTITION BY {s}\n"))
            .unwrap_or_default();
        let train_pct = &recording.arguments["percent"];
        let case_expr = match recording.arguments.get("validation_percent") {
            Some(val_pct) => format!(
                "CASE WHEN __arc_rn <= round(__arc_n * {train_pct} / 100.0) THEN 'train' \
                 WHEN __arc_rn <= round(__arc_n * ({train_pct} + {val_pct}) / 100.0) THEN 'validation' \
                 ELSE 'test' END"
            ),
            None => format!(
                "CASE WHEN __arc_rn <= round(__arc_n * {train_pct} / 100.0) THEN 'train' \
                 ELSE 'test' END"
            ),
        };
        let query = match seed {
            Some(seed) => format!(
                "SELECT * EXCLUDE (__arc_rn, __arc_n), {case_expr} AS __arc_split\n\
                 FROM (\n\
                 SELECT __arc_src.*, row_number() OVER ({part}ORDER BY hash(__arc_src, {seed})) AS __arc_rn, \
                 count(*) OVER ({part}) AS __arc_n\n\
                 FROM {from} AS __arc_src\n\
                 )"
            ),
            None => format!(
                "SELECT * EXCLUDE (__arc_rand, __arc_rn, __arc_n), {case_expr} AS __arc_split\n\
                 FROM (\n\
                 SELECT *, row_number() OVER ({part}ORDER BY __arc_rand) AS __arc_rn, \
                 count(*) OVER ({part}) AS __arc_n\n\
                 FROM (\n\
                 SELECT __arc_src.*, random() AS __arc_rand\n\
                 FROM {from} AS __arc_src\n\
                 )\n\
                 )"
            ),
        };
        return format!(
            "BEGIN TRANSACTION;\nCREATE OR REPLACE TABLE {table} AS\n{query};\nALTER TABLE {table} RENAME COLUMN __arc_split TO {split_col};\nCOMMIT;\n"
        );
    }

    if let Some(stratify_by) = stratify {
        let part = format!("PARTITION BY {stratify_by}\n");
        let bound = match (
            recording.arguments.get("count"),
            recording.arguments.get("percent"),
        ) {
            (Some(count), _) => count.to_string(),
            (_, Some(percent)) => format!("round(count(*) OVER ({part}) * {percent} / 100.0)"),
            _ => String::new(),
        };
        let query = match seed {
            Some(seed) => format!(
                "SELECT __arc_src.*\nFROM {from} AS __arc_src\n\
                 QUALIFY row_number() OVER ({part}ORDER BY hash(__arc_src, {seed})) <= {bound}"
            ),
            None => format!(
                "SELECT * EXCLUDE (__arc_rand)\nFROM (\n\
                 SELECT __arc_src.*, random() AS __arc_rand\nFROM {from} AS __arc_src\n)\n\
                 QUALIFY row_number() OVER ({part}ORDER BY __arc_rand) <= {bound}"
            ),
        };
        return format!("CREATE OR REPLACE TABLE {table} AS\n{query};\n");
    }

    let method = recording
        .arguments
        .get("method")
        .and_then(serde_json::Value::as_str);
    let sample = match (
        recording.arguments.get("count"),
        recording.arguments.get("percent"),
    ) {
        (Some(count), _) => format!("{}({count} ROWS)", method.unwrap_or("reservoir")),
        (_, Some(percent)) => format!("{}({percent} PERCENT)", method.unwrap_or("bernoulli")),
        _ => String::new(),
    };
    let repeatable = match seed {
        Some(seed) => format!(" REPEATABLE ({seed})"),
        None => String::new(),
    };
    format!(
        "CREATE OR REPLACE TABLE {table} AS\nSELECT *\nFROM {from}\nUSING SAMPLE {sample}{repeatable};\n"
    )
}

/// Whether `sample-rows`' arguments form a valid random sample, stratified
/// sample or train/test split, and whether `stratify_by` stays inside its
/// `PARTITION BY` window clause with no constant.
fn sample_rows_checks(arguments: &serde_json::Map<String, serde_json::Value>) -> Result<()> {
    let has_count = arguments.contains_key("count");
    let has_percent = arguments.contains_key("percent");
    let has_split = arguments.contains_key("split_column");
    let has_val = arguments.contains_key("validation_percent");
    let method = arguments.get("method").and_then(serde_json::Value::as_str);
    let stratify = arguments
        .get("stratify_by")
        .and_then(serde_json::Value::as_str);

    if has_split {
        if has_count {
            return Err(refused(format!(
                "`{SAMPLE_ROWS}` with `split_column` labels every row by `percent` and does not \
                 take `count`"
            )));
        }
        if !has_percent {
            return Err(refused(format!(
                "`{SAMPLE_ROWS}` with `split_column` needs `percent` for the training share"
            )));
        }
        if method.is_some() {
            return Err(refused(format!(
                "`{SAMPLE_ROWS}` with `split_column` does not use `USING SAMPLE`, so it takes no \
                 `method`"
            )));
        }
        if let (Some(train), Some(val)) = (
            arguments.get("percent").and_then(serde_json::Value::as_f64),
            arguments
                .get("validation_percent")
                .and_then(serde_json::Value::as_f64),
        ) && train + val > 100.0
        {
            return Err(refused(format!(
                "`percent` ({train}) and `validation_percent` ({val}) of `{SAMPLE_ROWS}` add up \
                 to more than 100"
            )));
        }
    } else {
        if has_val {
            return Err(refused(format!(
                "the argument `validation_percent` of `{SAMPLE_ROWS}` needs `split_column` as well"
            )));
        }
        match (has_count, has_percent) {
            (false, false) => {
                return Err(refused(format!(
                    "`{SAMPLE_ROWS}` needs `count` or `percent`, and neither was given"
                )));
            }
            (true, true) => {
                return Err(refused(format!(
                    "`{SAMPLE_ROWS}` takes `count` or `percent`, not both"
                )));
            }
            _ => {}
        }
        if stratify.is_some() && method.is_some() {
            return Err(refused(format!(
                "`{SAMPLE_ROWS}` with `stratify_by` does not use `USING SAMPLE`, so it takes no \
                 `method`"
            )));
        }
        if has_count && method == Some("bernoulli") {
            return Err(refused(format!(
                "`{SAMPLE_ROWS}` cannot use method `bernoulli` with `count`; use `reservoir` or \
                 `system`, or give `percent`"
            )));
        }
    }

    if let Some(stratify_by) = stratify {
        probe_partition_in_window(SAMPLE_ROWS, "stratify_by", stratify_by)?;
    }
    Ok(())
}

/// Whether `partition`, already admitted as a `partition` key, stays inside a
/// `PARTITION BY` window clause with no alias, no escape into `ORDER BY` or a
/// frame, and no literal constant. Shared by operations that write a user
/// partition key into a window alongside their own ordering (`sample-rows`).
fn probe_partition_in_window(operation: &str, key: &str, partition: &str) -> Result<()> {
    if partition.to_ascii_lowercase().contains(SENTINEL) {
        return Err(refused(format!(
            "the partition key `{key}` of `{operation}` holds `{SENTINEL}`, the name arc's check \
             of it reserves: {partition}"
        )));
    }
    let probe = format!(
        "SELECT row_number() OVER (PARTITION BY {partition}\nORDER BY __arc_k) AS {SENTINEL}"
    );
    let items = probe_items(&probe);
    let window = match items.as_deref() {
        Some([item])
            if item["alias"] == SENTINEL
                && item["class"] == "WINDOW"
                && item["function_name"] == "row_number"
                && item["start"] == "UNBOUNDED_PRECEDING"
                && item["end"] == "CURRENT_ROW_RANGE"
                && item["exclude_clause"] == "NO_OTHER"
                && item["orders"].as_array().is_some_and(|orders| {
                    orders.len() == 1
                        && orders[0]["expression"]["class"] == "COLUMN_REF"
                        && orders[0]["expression"]["column_names"] == serde_json::json!(["__arc_k"])
                }) =>
        {
            item
        }
        _ => {
            return Err(refused(format!(
                "the partition key `{key}` of `{operation}` does not read as one `PARTITION BY` \
                 clause: {partition}"
            )));
        }
    };
    let mut partitions = window["partitions"].as_array().into_iter().flatten();
    if partitions.any(is_constant) {
        return Err(refused(format!(
            "the partition key `{key}` of `{operation}` holds a constant, which inside the window \
             is the same value for every row, not a column: {partition}"
        )));
    }
    Ok(())
}

/// The numbering and ranking window functions [`NUMBER_ROWS`] offers, in the
/// order its `kind` enum lists them. The first is the default.
const NUMBER_KINDS: [&str; 6] = [
    "row_number",
    "rank",
    "dense_rank",
    "ntile",
    "percent_rank",
    "cume_dist",
];

/// The `parameters` schema of [`NUMBER_ROWS`]: a required new column name
/// `column`, optional `kind` (`row_number` by default), optional `order_by`
/// (required for every kind but `row_number`), optional `partition_by`,
/// optional `buckets` (required for `ntile`), and optional `start` (for
/// `row_number`). Closed to any other key.
fn number_rows_parameters() -> serde_json::Value {
    serde_json::json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "column": {
                "type": "string",
                "description": "The name of the new numbering or ranking column; a name, not SQL, \
                    so a name that needs quotes is given without them. A name the table already has fails the run. \
                    The step adds the column as `__arc_numbered` first and then renames it.",
                "x-kind": "column",
                "x-new": true,
            },
            "kind": {
                "type": "string",
                "enum": NUMBER_KINDS,
                "default": NUMBER_KINDS[0],
                "description": "Which numbering or ranking function to compute: `row_number` (1, 2, 3, …), \
                    `rank` (ties share a rank, next rank skips), `dense_rank` (ties share a rank, no gaps), \
                    `ntile` (equal-sized buckets 1..`buckets`), `percent_rank` (relative rank 0..1), \
                    or `cume_dist` (cumulative distribution 0..1).",
            },
            "order_by": {
                "type": "string",
                "description": "How rows are ordered when numbering or ranking: any SQL `ORDER BY` clause, \
                    recorded as written. Optional for `row_number` (without it, rows are numbered as DuckDB scans them); \
                    required for every other kind. A literal constant is refused. \
                    The directions listed are the ones offered by word, not a limit.",
                "x-kind": "order",
                "x-directions": directions(),
            },
            "partition_by": {
                "type": "string",
                "description": "A SQL list of expressions to restart numbering or ranking within each group, \
                    recorded as written, with no alias (`region`, `region, product`). A literal constant is refused.",
                "x-kind": "partition",
            },
            "buckets": {
                "type": "integer",
                "minimum": 1,
                "maximum": i64::MAX,
                "description": "Number of equal-sized buckets for `kind: ntile`, a whole number from 1. \
                    Required when `kind` is `ntile`, and refused for any other kind.",
            },
            "start": {
                "type": "integer",
                "minimum": i64::MIN,
                "maximum": i64::MAX,
                "description": "Starting number for `kind: row_number` (1 by default; e.g. 0 for zero-based row numbers). \
                    Refused for any other kind.",
            }
        },
        "required": ["column"],
    })
}

/// The window specification inside `OVER (...)` built from optional
/// `partition_by`, optional `order_by`, and an optional frame clause. Each
/// clause ends in a newline before the next or closing `)` so a trailing `--`
/// comment cannot swallow what follows it.
fn window_spec(partition_by: Option<&str>, order_by: Option<&str>, frame: Option<&str>) -> String {
    let mut parts = Vec::new();
    if let Some(p) = partition_by {
        parts.push(format!("PARTITION BY {p}"));
    }
    if let Some(o) = order_by {
        parts.push(format!("ORDER BY {o}"));
    }
    if let Some(f) = frame {
        parts.push(f.to_string());
    }
    if parts.is_empty() {
        String::new()
    } else if frame.is_some() {
        parts.join("\n")
    } else {
        format!("{}\n", parts.join("\n"))
    }
}

/// The SQL step of [`NUMBER_ROWS`]: a transaction that copies the table with
/// the window expression as `__arc_numbered` and renames it to `column` via
/// `ALTER TABLE`, so a clash with an existing column fails the run and leaves
/// no table behind.
fn number_rows_sql(recording: &Recording) -> String {
    let table = quote_ident(recording.name);
    let kind = recording
        .arguments
        .get("kind")
        .and_then(serde_json::Value::as_str)
        .unwrap_or(NUMBER_KINDS[0]);
    let call = if kind == "ntile" {
        let buckets = recording
            .arguments
            .get("buckets")
            .map_or_else(String::new, ToString::to_string);
        format!("ntile({buckets})")
    } else {
        format!("{kind}()")
    };
    let spec = window_spec(
        recording
            .arguments
            .get("partition_by")
            .and_then(serde_json::Value::as_str),
        recording
            .arguments
            .get("order_by")
            .and_then(serde_json::Value::as_str),
        None,
    );
    let window = format!("{call} OVER ({spec})");
    let expr = match (
        kind,
        recording
            .arguments
            .get("start")
            .and_then(serde_json::Value::as_i64),
    ) {
        ("row_number", Some(start)) => match i128::from(start) - 1 {
            0 => window,
            delta if delta > 0 => format!("{window} + {delta}"),
            delta => format!("{window} - {}", delta.unsigned_abs()),
        },
        _ => window,
    };
    format!(
        "BEGIN TRANSACTION;\nCREATE OR REPLACE TABLE {table} AS\nSELECT *, {expr} AS __arc_numbered\nFROM {};\nALTER TABLE {table} RENAME COLUMN __arc_numbered TO {};\nCOMMIT;\n",
        from_ident(recording.on),
        recording.column("column"),
    )
}

/// Whether `number-rows`' arguments match its `kind` and whether its
/// `partition_by` and `order_by` read as one window with the default frame and
/// no literal constants.
fn number_rows_checks(arguments: &serde_json::Map<String, serde_json::Value>) -> Result<()> {
    let kind = arguments
        .get("kind")
        .and_then(serde_json::Value::as_str)
        .unwrap_or(NUMBER_KINDS[0]);
    let has_buckets = arguments.contains_key("buckets");
    let has_start = arguments.contains_key("start");
    let partition_by = arguments
        .get("partition_by")
        .and_then(serde_json::Value::as_str);
    let order_by = arguments
        .get("order_by")
        .and_then(serde_json::Value::as_str);

    if kind == "ntile" && !has_buckets {
        return Err(refused(format!(
            "`{NUMBER_ROWS}` with kind `ntile` needs `buckets`"
        )));
    }
    if kind != "ntile" && has_buckets {
        return Err(refused(format!(
            "`buckets` of `{NUMBER_ROWS}` is only for kind `ntile`, not `{kind}`"
        )));
    }
    if kind != "row_number" && has_start {
        return Err(refused(format!(
            "`start` of `{NUMBER_ROWS}` is only for kind `row_number`, not `{kind}`"
        )));
    }
    if kind != "row_number" && order_by.is_none() {
        return Err(refused(format!(
            "`{NUMBER_ROWS}` with kind `{kind}` needs `order_by`"
        )));
    }

    if partition_by.is_some() || order_by.is_some() {
        let call = if kind == "ntile" {
            format!("ntile({})", arguments["buckets"])
        } else {
            format!("{kind}()")
        };
        probe_window(
            NUMBER_ROWS,
            &call,
            kind,
            partition_by,
            order_by,
            None,
            "UNBOUNDED_PRECEDING",
            "CURRENT_ROW_RANGE",
        )?;
    }
    Ok(())
}

/// Probe a window expression `SELECT {call} OVER ({spec}) AS __arc_probe` in
/// DuckDB's parser, verifying:
/// - `order_by` holds no `;` statement terminator (`ends_no_statement`);
/// - neither `partition_by` nor `order_by` names [`SENTINEL`];
/// - the probe parses as a bare select of one `WINDOW` node with the expected
///   function name and frame (`start`, `end`, `NO_OTHER`);
/// - `partitions` is empty when `partition_by` is absent and `orders` is empty
///   when `order_by` is absent (preventing one clause from smuggling the other);
/// - neither `partitions` nor `orders` holds a literal constant ([`is_constant`]).
#[allow(clippy::too_many_arguments)]
fn probe_window(
    operation: &str,
    call: &str,
    expected_fn: &str,
    partition_by: Option<&str>,
    order_by: Option<&str>,
    frame: Option<&str>,
    expected_start: &str,
    expected_end: &str,
) -> Result<()> {
    if let Some(o) = order_by {
        ends_no_statement("SELECT 1 ORDER BY ", "order", "order_by", o)?;
        if o.to_ascii_lowercase().contains(SENTINEL) {
            return Err(refused(format!(
                "the order `order_by` of `{operation}` holds `{SENTINEL}`, the name arc's check \
                 of it reserves: {o}"
            )));
        }
    }
    if let Some(p) = partition_by
        && p.to_ascii_lowercase().contains(SENTINEL)
    {
        return Err(refused(format!(
            "the partition key `partition_by` of `{operation}` holds `{SENTINEL}`, the name arc's \
             check of it reserves: {p}"
        )));
    }
    let spec = window_spec(partition_by, order_by, frame);
    let probe = format!("SELECT {call} OVER ({spec}) AS {SENTINEL}");
    let items = probe_items(&probe);
    let window = match items.as_deref() {
        Some([item])
            if item["alias"] == SENTINEL
                && item["class"] == "WINDOW"
                && item["function_name"] == expected_fn
                && item["start"] == expected_start
                && item["end"] == expected_end
                && item["exclude_clause"] == "NO_OTHER"
                && (partition_by.is_some()
                    || item["partitions"].as_array().is_some_and(Vec::is_empty))
                && (order_by.is_some() || item["orders"].as_array().is_some_and(Vec::is_empty)) =>
        {
            item
        }
        _ => {
            return Err(refused(format!(
                "the window clauses of `{operation}` do not read as one `{expected_fn}` window"
            )));
        }
    };
    let mut partitions = window["partitions"].as_array().into_iter().flatten();
    if let Some(p) = partition_by
        && partitions.any(is_constant)
    {
        return Err(refused(format!(
            "the partition key `partition_by` of `{operation}` holds a constant, which inside the \
             window is the same value for every row, not a column: {p}"
        )));
    }
    let mut orders = window["orders"].as_array().into_iter().flatten();
    if let Some(o) = order_by
        && orders.any(|order| is_constant(&order["expression"]))
    {
        return Err(refused(format!(
            "the order `order_by` of `{operation}` holds a constant, which inside the window is \
             the same value for every row, not a column, so every row would tie: {o}"
        )));
    }
    Ok(())
}

/// The directions [`FILL_ROWS`] offers: forward fill (`down`), backward fill
/// (`up`), and erasing consecutive repeated values (`blank_down`). The first
/// is the default.
const FILL_DIRECTIONS: [&str; 3] = ["down", "up", "blank_down"];

/// The `parameters` schema of [`FILL_ROWS`]: a required non-empty list of
/// column names `columns`, optional `direction` (`down` by default), optional
/// `order_by` and optional `partition_by`. Closed to any other key.
fn fill_rows_parameters() -> serde_json::Value {
    serde_json::json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "columns": {
                "type": "array",
                "items": { "type": "string", "x-kind": "column", "x-of": ["table"] },
                "minItems": 1,
                "description": "The columns to fill or blank, as the table names them; names, not SQL, \
                    so a name that needs quotes is given without them. On the command line a comma separates \
                    them (`columns=region,product`), or give a JSON list (`columns=[\"north, south\"]`).",
            },
            "direction": {
                "type": "string",
                "enum": FILL_DIRECTIONS,
                "default": FILL_DIRECTIONS[0],
                "description": "How values propagate across rows: `down` fills each null from the nearest \
                    non-null value above it, `up` from the nearest non-null value below it, and `blank_down` \
                    replaces a value with null when it repeats the row immediately above it.",
            },
            "order_by": {
                "type": "string",
                "description": "How rows are ordered before filling or blanking: any SQL `ORDER BY` clause, \
                    recorded as written. Without an order, DuckDB fills in scan order, which it does not promise \
                    to be the same from one run to the next. A literal constant is refused. \
                    The directions listed are the ones offered by word, not a limit.",
                "x-kind": "order",
                "x-directions": directions(),
            },
            "partition_by": {
                "type": "string",
                "description": "A SQL list of expressions to fill or blank within each group without crossing \
                    group boundaries, recorded as written, with no alias (`region`, `region, product`). \
                    A literal constant is refused.",
                "x-kind": "partition",
            }
        },
        "required": ["columns"],
    })
}

/// The SQL step of [`FILL_ROWS`]: replaces each column in `columns` in place
/// via `SELECT * REPLACE (...)` with `last_value(... IGNORE NULLS)` (`down`),
/// `first_value(... IGNORE NULLS)` (`up`), or a `lag(...)` comparison
/// (`blank_down`).
fn fill_rows_sql(recording: &Recording) -> String {
    let direction = recording
        .arguments
        .get("direction")
        .and_then(serde_json::Value::as_str)
        .unwrap_or(FILL_DIRECTIONS[0]);
    let partition_by = recording
        .arguments
        .get("partition_by")
        .and_then(serde_json::Value::as_str);
    let order_by = recording
        .arguments
        .get("order_by")
        .and_then(serde_json::Value::as_str);
    let frame = match direction {
        "down" => Some("ROWS BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW"),
        "up" => Some("ROWS BETWEEN CURRENT ROW AND UNBOUNDED FOLLOWING"),
        _ => None,
    };
    let spec = window_spec(partition_by, order_by, frame);
    let replacements: Vec<String> = recording
        .arguments
        .get("columns")
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(serde_json::Value::as_str)
        .map(|col| {
            let c = column_ident(col);
            match direction {
                "down" => format!("last_value({c} IGNORE NULLS) OVER ({spec}) AS {c}"),
                "up" => format!("first_value({c} IGNORE NULLS) OVER ({spec}) AS {c}"),
                _ => format!(
                    "CASE WHEN row_number() OVER ({spec}) > 1 AND {c} IS NOT DISTINCT FROM lag({c}) OVER ({spec}) THEN NULL ELSE {c} END AS {c}"
                ),
            }
        })
        .collect();
    format!(
        "CREATE OR REPLACE TABLE {} AS\nSELECT * REPLACE ({})\nFROM {};\n",
        quote_ident(recording.name),
        replacements.join(", "),
        from_ident(recording.on),
    )
}

/// Whether `fill-rows`' columns are distinct (case-insensitive) and whether
/// `partition_by` and `order_by` read as one window with the expected frame
/// and no literal constants.
fn fill_rows_checks(arguments: &serde_json::Map<String, serde_json::Value>) -> Result<()> {
    let mut seen = std::collections::HashSet::new();
    for col in arguments
        .get("columns")
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(serde_json::Value::as_str)
    {
        if !seen.insert(col.to_lowercase()) {
            return Err(refused(format!(
                "the column `{col}` is in `columns` of `{FILL_ROWS}` twice, in any case, as \
                 DuckDB folds a name; each column is filled once"
            )));
        }
    }
    let partition_by = arguments
        .get("partition_by")
        .and_then(serde_json::Value::as_str);
    let order_by = arguments
        .get("order_by")
        .and_then(serde_json::Value::as_str);
    if partition_by.is_some() || order_by.is_some() {
        let direction = arguments
            .get("direction")
            .and_then(serde_json::Value::as_str)
            .unwrap_or(FILL_DIRECTIONS[0]);
        let (call, expected_fn, frame, start, end) = match direction {
            "down" => (
                "last_value(x IGNORE NULLS)",
                "last_value",
                Some("ROWS BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW"),
                "UNBOUNDED_PRECEDING",
                "CURRENT_ROW_ROWS",
            ),
            "up" => (
                "first_value(x IGNORE NULLS)",
                "first_value",
                Some("ROWS BETWEEN CURRENT ROW AND UNBOUNDED FOLLOWING"),
                "CURRENT_ROW_ROWS",
                "UNBOUNDED_FOLLOWING",
            ),
            _ => (
                "lag(x)",
                "lag",
                None,
                "UNBOUNDED_PRECEDING",
                "CURRENT_ROW_RANGE",
            ),
        };
        probe_window(
            FILL_ROWS,
            call,
            expected_fn,
            partition_by,
            order_by,
            frame,
            start,
            end,
        )?;
    }
    Ok(())
}

/// The `parameters` schema of [`EXPAND_ROWS`]: either column expansion
/// (`column`, optional `separator`, optional `into`) or range expansion
/// (`range_start`, `range_stop`, optional `range_step`, required `into`), both
/// with optional `keep_empty`. Closed to any other key.
fn expand_rows_parameters() -> serde_json::Value {
    serde_json::json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "column": {
                "type": "string",
                "description": "The list/array column to unnest into rows, or (with `separator`) the text column \
                    to split and unnest; a name, not SQL. Mutually exclusive with `range_start`/`range_stop`/`range_step`.",
                "x-kind": "column",
                "x-of": ["table"],
            },
            "separator": {
                "type": "string",
                "description": "Literal delimiter string to split `column` on with `string_split` before unnesting \
                    (`|`, `, `). Requires `column`.",
            },
            "range_start": {
                "type": "string",
                "description": "Start SQL expression for a per-row `generate_series` range (`1`, `start_date`). \
                    Given with `range_stop` and `into`; mutually exclusive with `column`.",
                "x-kind": "expression",
            },
            "range_stop": {
                "type": "string",
                "description": "Inclusive stop SQL expression for a per-row `generate_series` range (`3`, `copies`, `end_date`). \
                    Given with `range_start` and `into`; mutually exclusive with `column`.",
                "x-kind": "expression",
            },
            "range_step": {
                "type": "string",
                "description": "Optional step SQL expression for `generate_series` (`1`, `INTERVAL 1 DAY`). \
                    Requires `range_start` and `range_stop`.",
                "x-kind": "expression",
            },
            "into": {
                "type": "string",
                "description": "Name of a new column to hold each expanded value; a name, not SQL. \
                    Optional in `column` mode (when omitted, replaces `column` in place); required in range mode. \
                    A name the table already has fails the run; added as `__arc_expanded` first and renamed.",
                "x-kind": "column",
                "x-new": true,
            },
            "keep_empty": {
                "type": "boolean",
                "default": false,
                "description": "When `true`, rows whose list, split or range is empty or null are kept as one row \
                    with a null expanded value instead of dropped.",
            }
        },
    })
}

/// The SQL step of [`EXPAND_ROWS`]: unnests a list column, a `string_split`
/// result, or a `generate_series` range, optionally preserving empty/null rows
/// with `CASE WHEN len(...) > 0 THEN ... ELSE [NULL] END`. Writes
/// `SELECT * REPLACE` when expanding `column` in place, or a transaction with
/// `ALTER TABLE ... RENAME COLUMN __arc_expanded TO <into>` when adding a new
/// column.
fn expand_rows_sql(recording: &Recording) -> String {
    let table = quote_ident(recording.name);
    let from = from_ident(recording.on);
    let keep_empty = recording
        .arguments
        .get("keep_empty")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    let inner = if recording.arguments.contains_key("column") {
        let col = recording.column("column");
        match recording
            .arguments
            .get("separator")
            .and_then(serde_json::Value::as_str)
        {
            Some(sep) => format!("string_split({col}, '{}')", sep.replace('\'', "''")),
            None => col,
        }
    } else {
        let start = recording.text("range_start");
        let stop = recording.text("range_stop");
        match recording
            .arguments
            .get("range_step")
            .and_then(serde_json::Value::as_str)
        {
            Some(step) => format!("generate_series({start}, {stop}, {step})"),
            None => format!("generate_series({start}, {stop})"),
        }
    };
    let list_expr = if keep_empty {
        format!("CASE WHEN len({inner}) > 0 THEN {inner} ELSE [NULL] END")
    } else {
        inner
    };
    if recording.arguments.contains_key("into") {
        let into = recording.column("into");
        format!(
            "BEGIN TRANSACTION;\nCREATE OR REPLACE TABLE {table} AS\nSELECT *, unnest({list_expr}) AS __arc_expanded\nFROM {from};\nALTER TABLE {table} RENAME COLUMN __arc_expanded TO {into};\nCOMMIT;\n"
        )
    } else {
        let col = recording.column("column");
        format!(
            "CREATE OR REPLACE TABLE {table} AS\nSELECT * REPLACE (unnest({list_expr}) AS {col})\nFROM {from};\n"
        )
    }
}

/// Whether `expand-rows`' arguments pick exactly one mode (column or range),
/// hold a safe `separator`, and form one `generate_series(...)` expression in
/// range mode.
fn expand_rows_checks(arguments: &serde_json::Map<String, serde_json::Value>) -> Result<()> {
    let has_col = arguments.contains_key("column");
    let has_sep = arguments.contains_key("separator");
    let has_start = arguments.contains_key("range_start");
    let has_stop = arguments.contains_key("range_stop");
    let has_step = arguments.contains_key("range_step");
    let has_into = arguments.contains_key("into");
    let has_range = has_start || has_stop || has_step;

    if has_col && has_range {
        return Err(refused(format!(
            "`{EXPAND_ROWS}` expands either `column` or a range (`range_start` and `range_stop`), \
             not both"
        )));
    }
    if !has_col && !has_range {
        return Err(refused(format!(
            "`{EXPAND_ROWS}` needs either `column` or both `range_start` and `range_stop`"
        )));
    }
    if has_sep && !has_col {
        return Err(refused(format!(
            "`separator` of `{EXPAND_ROWS}` needs `column` as well"
        )));
    }
    if let Some(sep) = arguments
        .get("separator")
        .and_then(serde_json::Value::as_str)
        && sep.contains('\0')
    {
        return Err(refused(format!(
            "`separator` of `{EXPAND_ROWS}` holds a NUL byte"
        )));
    }
    if has_range {
        if !has_start || !has_stop {
            return Err(refused(format!(
                "`{EXPAND_ROWS}` range mode needs both `range_start` and `range_stop`"
            )));
        }
        if !has_into {
            return Err(refused(format!(
                "`{EXPAND_ROWS}` range mode needs `into` to name the new column"
            )));
        }
        let start = arguments["range_start"].as_str().unwrap_or_default();
        let stop = arguments["range_stop"].as_str().unwrap_or_default();
        let call = match arguments
            .get("range_step")
            .and_then(serde_json::Value::as_str)
        {
            Some(step) => format!("generate_series({start}, {stop}, {step})"),
            None => format!("generate_series({start}, {stop})"),
        };
        let probe = format!("SELECT 1, {call} AS {SENTINEL}");
        let ok = probe_items(&probe).is_some_and(|items| {
            matches!(
                items.as_slice(),
                [_, item]
                    if item["alias"] == SENTINEL
                        && item["class"] == "FUNCTION"
                        && item["function_name"] == "generate_series"
                        && one_value_per_row(item).is_ok()
            )
        });
        if !ok {
            return Err(refused(format!(
                "the range expressions of `{EXPAND_ROWS}` do not read as one `generate_series` \
                 call: {call}"
            )));
        }
    }
    Ok(())
}

/// The `parameters` schema of [`PATCH_ROWS`]: required `keys` (column names
/// shared by `table` and `patch`), optional `columns` (columns of `table`
/// updated from `patch`), and optional `action_column` (column of `patch`
/// holding `'update'`, `'replace'`, `'delete'` or `'insert'`). At least one of
/// `columns` or `action_column` must be given. Closed to any other key.
fn patch_rows_parameters() -> serde_json::Value {
    serde_json::json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "keys": {
                "type": "array",
                "items": { "type": "string", "x-kind": "column", "x-of": ["table", "patch"] },
                "minItems": 1,
                "description": "Key columns present in both `table` and `patch` that match rows to edit; \
                    names, not SQL. Duplicate non-insert keys in `patch` fail the run.",
            },
            "columns": {
                "type": "array",
                "items": { "type": "string", "x-kind": "column", "x-of": ["table", "patch"] },
                "minItems": 1,
                "description": "Columns of `table` to overwrite from `patch` when matched: a non-null value in \
                    `patch` replaces `table`'s value while null leaves it unchanged (or sets null under \
                    `action_column = 'replace'`). Required unless `action_column` is given for delete/insert-only patches.",
            },
            "action_column": {
                "type": "string",
                "description": "Optional column of `patch` naming the edit action for each row: `'update'` \
                    (or null, default: coalesce non-null cells in `columns`), `'replace'` (overwrite cells in \
                    `columns` including with null), `'delete'` (remove the matching row), or `'insert'` \
                    (append the patch row, excluding `action_column`, matched by column name via `UNION ALL BY NAME`; \
                    extra columns on `patch` widen the output). Any other action value, or `'update'`/`'replace'`/null \
                    when `columns` is omitted, fails the run.",
                "x-kind": "column",
                "x-of": ["patch"],
            }
        },
        "required": ["keys"],
    })
}

/// The SQL step of [`PATCH_ROWS`]: left-joins `table` (`__arc_base`) to
/// `patch` (`__arc_patch`) on `keys` and updates `columns` in place with
/// `REPLACE`. When `action_column` is set, `'insert'` rows are held out of the
/// join and appended with `UNION ALL BY NAME`, `'delete'` rows are filtered
/// out, and `'replace'` overwrites `columns` without coalescing.
fn patch_rows_sql(recording: &Recording) -> String {
    let table = quote_ident(recording.name);
    let base = from_ident(recording.on);
    let patch = from_ident(recording.reads.one("patch"));
    let keys = recording
        .arguments
        .get("keys")
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(serde_json::Value::as_str)
        .map(column_ident)
        .collect::<Vec<_>>()
        .join(", ");
    let cols: Vec<String> = recording
        .arguments
        .get("columns")
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(serde_json::Value::as_str)
        .map(column_ident)
        .collect();

    if recording.arguments.contains_key("action_column") {
        let act = recording.column("action_column");
        let (action_guard, select_base) = if cols.is_empty() {
            (
                format!(
                    "SELECT CASE WHEN EXISTS (SELECT 1 FROM {patch} WHERE {act} IS NULL OR {act} NOT IN ('delete', 'insert')) \
                     THEN error('patch-rows: action requires columns unless every patch row is delete or insert') END;"
                ),
                "__arc_base.*".to_string(),
            )
        } else {
            let replaces = cols
                .iter()
                .map(|c| {
                    format!(
                        "CASE WHEN __arc_patch.{act} = 'replace' THEN __arc_patch.{c} ELSE coalesce(__arc_patch.{c}, __arc_base.{c}) END AS {c}"
                    )
                })
                .collect::<Vec<_>>()
                .join(", ");
            (
                format!(
                    "SELECT CASE WHEN EXISTS (SELECT 1 FROM {patch} WHERE {act} IS NOT NULL AND {act} NOT IN ('update', 'replace', 'delete', 'insert')) \
                     THEN error('patch-rows: unknown action value (expected update, replace, delete, insert or NULL)') END;"
                ),
                format!("__arc_base.* REPLACE ({replaces})"),
            )
        };
        let dup_guard = format!(
            "SELECT CASE WHEN EXISTS (SELECT 1 FROM {patch} WHERE {act} IS DISTINCT FROM 'insert' GROUP BY {keys} HAVING count(*) > 1) \
             THEN error('patch-rows: duplicate keys in patch table') END;"
        );
        format!(
            "BEGIN TRANSACTION;\n\
             {action_guard}\n\
             {dup_guard}\n\
             CREATE OR REPLACE TABLE {table} AS\n\
             SELECT {select_base}\n\
             FROM {base} AS __arc_base\n\
             LEFT JOIN (SELECT * FROM {patch} WHERE {act} IS DISTINCT FROM 'insert') AS __arc_patch USING ({keys})\n\
             WHERE __arc_patch.{act} IS DISTINCT FROM 'delete'\n\
             UNION ALL BY NAME\n\
             SELECT * EXCLUDE ({act})\n\
             FROM {patch}\n\
             WHERE {act} = 'insert';\n\
             COMMIT;\n"
        )
    } else {
        let dup_guard = format!(
            "SELECT CASE WHEN EXISTS (SELECT 1 FROM {patch} GROUP BY {keys} HAVING count(*) > 1) \
             THEN error('patch-rows: duplicate keys in patch table') END;"
        );
        let replaces = cols
            .iter()
            .map(|c| format!("coalesce(__arc_patch.{c}, __arc_base.{c}) AS {c}"))
            .collect::<Vec<_>>()
            .join(", ");
        format!(
            "BEGIN TRANSACTION;\n\
             {dup_guard}\n\
             CREATE OR REPLACE TABLE {table} AS\n\
             SELECT __arc_base.* REPLACE ({replaces})\n\
             FROM {base} AS __arc_base\n\
             LEFT JOIN {patch} AS __arc_patch USING ({keys});\n\
             COMMIT;\n"
        )
    }
}

/// Whether `patch-rows`' arguments specify at least one of `columns` or
/// `action_column`, have no duplicate column names in `keys` or `columns`, and
/// keep `keys`, `columns`, and `action_column` disjoint (case-insensitive).
fn patch_rows_checks(arguments: &serde_json::Map<String, serde_json::Value>) -> Result<()> {
    let has_cols = arguments.contains_key("columns");
    let action = arguments
        .get("action_column")
        .and_then(serde_json::Value::as_str);
    if !has_cols && action.is_none() {
        return Err(refused(format!(
            "`{PATCH_ROWS}` needs `columns`, `action_column`, or both, and neither was given"
        )));
    }
    let mut key_set = std::collections::HashSet::new();
    for key in arguments
        .get("keys")
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(serde_json::Value::as_str)
    {
        if !key_set.insert(key.to_lowercase()) {
            return Err(refused(format!(
                "the key `{key}` is in `keys` of `{PATCH_ROWS}` twice, in any case, as DuckDB \
                 folds a name; a patch joins on each key once"
            )));
        }
    }
    let mut col_set = std::collections::HashSet::new();
    for col in arguments
        .get("columns")
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(serde_json::Value::as_str)
    {
        let folded = col.to_lowercase();
        if !col_set.insert(folded.clone()) {
            return Err(refused(format!(
                "the column `{col}` is in `columns` of `{PATCH_ROWS}` twice, in any case, as \
                 DuckDB folds a name; each column is patched once"
            )));
        }
        if key_set.contains(&folded) {
            return Err(refused(format!(
                "the column `{col}` of `{PATCH_ROWS}` is in both `keys` and `columns`; a key \
                 column identifies rows and cannot be patched in place"
            )));
        }
    }
    if let Some(act) = action {
        let folded = act.to_lowercase();
        if key_set.contains(&folded) {
            return Err(refused(format!(
                "`action_column` `{act}` of `{PATCH_ROWS}` is also in `keys`"
            )));
        }
        if col_set.contains(&folded) {
            return Err(refused(format!(
                "`action_column` `{act}` of `{PATCH_ROWS}` is also in `columns`"
            )));
        }
    }
    Ok(())
}

/// Whether the tables [`PATCH_ROWS`] reads are distinct: `table` and `patch`
/// cannot name the same table in any case.
fn patch_rows_reads_checks(reads: &Reads) -> Result<()> {
    let (table, patch) = (reads.one("table"), reads.one("patch"));
    if table.to_lowercase() == patch.to_lowercase() {
        return Err(refused(format!(
            "`{PATCH_ROWS}` reads `{patch}` as both `table` and `patch`; a table is not patched \
             against itself"
        )));
    }
    Ok(())
}

/// The `parameters` schema of [`FILL_NULLS`]: two required strings, `column`
/// and `value`. Closed to any other key, as [`hide_column_parameters`] is.
///
/// `column` is a name, not SQL, written through [`column_ident`]. `value` is SQL,
/// recorded as written, so `x-kind` marks it an expression and
/// [`Operation::admit`] holds it to one, as it holds [`derive_column_parameters`]'
/// `expression`: DuckDB must read it, in the probe [`EXPRESSION`] writes, as one
/// item of a select that reads no table.
fn fill_nulls_parameters() -> serde_json::Value {
    serde_json::json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "column": {
                "type": "string",
                "description": "The name of the column whose missing values are filled, as the table names it; \
                    a name, not SQL, so a name that needs quotes is given without them. \
                    A name the table does not have fails the run.",
                "x-kind": "column",
                "x-of": ["table"],
            },
            "value": {
                "type": "string",
                "description": "What each missing value is filled with: a SQL expression, recorded as written, \
                    such as a literal (`0`, `'unknown'`) or any expression, another column among them (`amount * 2`). \
                    A value of a wider type widens the column (`0.5` on an `INTEGER` column makes it a `DECIMAL`), \
                    and a value of a type DuckDB cannot combine with the column's fails the run.",
                "x-kind": "expression",
            }
        },
        "required": ["column", "value"],
    })
}

/// The SQL step of [`FILL_NULLS`]: a table named for the step, holding every row
/// and every column of the table it is applied to, the one named replaced in
/// place by `REPLACE` with `coalesce(<column>, <value>)`, so a value already there
/// is kept and a missing one filled. The table read is written as [`from_ident`]
/// writes it, the value as given, and the column as [`column_ident`] does, twice.
///
/// One statement is enough, for the reason [`cast_column_sql`] gives: DuckDB
/// fails the run when the column is not in the table (`Column "nope" in REPLACE
/// list not found`), and arc does not open the database when it records.
fn fill_nulls_sql(recording: &Recording) -> String {
    let column = recording.column("column");
    format!(
        "CREATE OR REPLACE TABLE {} AS\nSELECT * REPLACE (coalesce({column}, {}) AS {column})\nFROM {};\n",
        quote_ident(recording.name),
        recording.text("value"),
        from_ident(recording.on),
    )
}

/// The kinds of join [`JOIN_TABLES`] writes, in the order its `kind` lists
/// them, each as its own SQL keyword in upper case. The first is the default.
const JOIN_KINDS: [&str; 7] = ["left", "inner", "right", "full", "semi", "anti", "cross"];

/// The `parameters` schema of [`JOIN_TABLES`]: `kind`, one of [`JOIN_KINDS`],
/// `left` by default; `using`, a list of at least one column name; `condition`,
/// a SQL condition; and `prefix`. None is required, and which of `using` and
/// `condition` a join takes is [`join_tables_checks`]' to hold. Closed to any
/// other key, as [`hide_column_parameters`] is.
///
/// Each item of `using` is a name, not SQL, written through [`column_ident`],
/// and [`Operation::admit`] checks it as it checks a `column`. `condition` is
/// annotated as a `condition`, so admit holds it to one statement as it holds
/// `filter-rows`' `where`. `prefix` is written into a DuckDB rename pattern,
/// `AS '<prefix>\0'`, so [`join_tables_checks`] refuses what the pattern cannot
/// carry.
fn join_tables_parameters() -> serde_json::Value {
    serde_json::json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "kind": {
                "type": "string",
                "enum": JOIN_KINDS,
                "default": JOIN_KINDS[0],
                "description": "Which rows the join keeps: `left` every row of `table`, `inner` the rows that match, \
                    `right` every row of `other`, `full` every row of both, `semi` the rows of `table` that match \
                    and `anti` those that do not, each with `table`'s columns alone, and `cross` every row of \
                    `table` with every row of `other`, on no key.",
            },
            "using": {
                "type": "array",
                "items": { "type": "string", "x-kind": "column", "x-of": ["table", "other"] },
                "minItems": 1,
                "description": "The columns the join is on, which both tables hold under the same name: \
                    names, not SQL, so a name that needs quotes is given without them. \
                    On the command line a comma separates them (`using=a,b`); a name holding a comma, or one \
                    opening with `[`, is given in a JSON list (`using=[\"north, south\",\"region\"]`). \
                    Every kind but `cross` takes this or `condition`.",
            },
            "condition": {
                "type": "string",
                "description": "When a row of `table` matches a row of `other`: any SQL condition naming both \
                    tables by their names (`orders.customer_id = customers.id`), recorded as written. \
                    Every kind but `cross` takes this or `using`.",
                "x-kind": "condition",
            },
            "prefix": {
                "type": "string",
                "description": "What each column of `other` is renamed with, put before its name; `<other>_` by default. \
                    The step cannot know which names clash, so the rule is fixed: `table`'s columns keep their names, \
                    every column of `other` comes through prefixed, and the `using` keys appear once, bare, first. \
                    A prefixed column that clashes with one `table` already has, as when `table` was joined to `other` before, \
                    is renamed with a `_1` suffix without an error; give another `prefix` to avoid it. \
                    A prefix that is empty or holds a `\\` or a control character is refused, and `semi` and `anti`, \
                    which keep `table`'s columns alone, take none.",
            }
        },
    })
}

/// The SQL step of [`JOIN_TABLES`]: a table named for the step, made by the
/// join of the table it is applied to, `t`, to the table in `other`, `o`, of
/// the `kind` given, `left` without one. Both tables are written as
/// [`from_ident`] writes them, the keys of `using` as [`column_ident`] does, and
/// the condition as given.
///
/// - `using`, on `left`, `inner`, `right` and `full`: `SELECT <keys>,
///   COLUMNS(t.* EXCLUDE (<keys>)), COLUMNS(o.* EXCLUDE (<keys>)) AS
///   '<prefix>\0' … USING (<keys>)`. The bare keys come first because on a
///   `right` or `full` join `t.*` gives a null key for a row only `other`
///   holds, and the bare key is DuckDB's coalesced one.
/// - `condition`, on the same four: `SELECT t.*, COLUMNS(o.*) AS '<prefix>\0'
///   … ON <condition>`.
/// - `semi` and `anti`, on either: `SELECT t.*`, `table`'s columns alone.
/// - `cross`: `SELECT t.*, COLUMNS(o.*) AS '<prefix>\0' … CROSS JOIN o`.
///
/// `COLUMNS(t.*)` names the table as `FROM` writes it, so a quoted name is
/// quoted in both. The prefix is [`join_prefix`].
fn join_tables_sql(recording: &Recording) -> String {
    let kind = recording
        .arguments
        .get("kind")
        .and_then(serde_json::Value::as_str)
        .unwrap_or(JOIN_KINDS[0]);
    let other = recording.reads.one("other");
    let (t, o) = (from_ident(recording.on), from_ident(other));
    let keys = recording
        .arguments
        .get("using")
        .and_then(serde_json::Value::as_array)
        .map(|keys| {
            keys.iter()
                .filter_map(serde_json::Value::as_str)
                .map(column_ident)
                .collect::<Vec<_>>()
                .join(", ")
        });
    let on = match &keys {
        Some(keys) => format!(" USING ({keys})"),
        None if kind == "cross" => String::new(),
        None => format!(" ON {}", recording.text("condition")),
    };
    let prefix = join_prefix(recording.arguments.get("prefix"), other);
    let select = match (kind, &keys) {
        ("semi" | "anti", _) => format!("{t}.*"),
        (_, Some(keys)) => format!(
            "{keys}, COLUMNS({t}.* EXCLUDE ({keys})), COLUMNS({o}.* EXCLUDE ({keys})) AS '{prefix}\\0'"
        ),
        (_, None) => format!("{t}.*, COLUMNS({o}.*) AS '{prefix}\\0'"),
    };
    format!(
        "CREATE OR REPLACE TABLE {} AS\nSELECT {select}\nFROM {t}\n{} JOIN {o}{on};\n",
        quote_ident(recording.name),
        kind.to_ascii_uppercase(),
    )
}

/// The prefix of a [`JOIN_TABLES`] step as it is written inside the single
/// quotes of DuckDB's rename pattern `'<prefix>\0'`: the `prefix` given, its
/// `'` doubled, or `<other>_` without one, its `\` written `\\`, which the
/// pattern reads as one `\`, and its `'` doubled. A given prefix holding a
/// `\` is refused by [`join_tables_checks`] rather than escaped, so a prefix
/// reads the same in the arguments and in the step.
fn join_prefix(given: Option<&serde_json::Value>, other: &str) -> String {
    match given.and_then(serde_json::Value::as_str) {
        Some(prefix) => prefix.replace('\'', "''"),
        None => format!("{other}_")
            .replace('\\', "\\\\")
            .replace('\'', "''"),
    }
}

/// Whether the arguments of [`JOIN_TABLES`] make one join: exactly one of
/// `using` and `condition` for every kind but `cross`, which takes neither; no
/// key twice in `using`, compared in any case as DuckDB folds a name; no
/// `prefix` on `semi` or `anti`, which keep `table`'s columns alone; a `prefix`
/// that is not empty and holds no `\` or control character, which the rename
/// pattern it is written into cannot carry as written; and a `condition` that,
/// once [`Operation::admit`] has held it to one statement, leaves `… JOIN <other>
/// ON <condition>` whole ([`ends_no_statement`]), so `a = b;` is refused for
/// the `;` that would end the step early.
fn join_tables_checks(arguments: &serde_json::Map<String, serde_json::Value>) -> Result<()> {
    let text = |key| arguments.get(key).and_then(serde_json::Value::as_str);
    let kind = text("kind").unwrap_or(JOIN_KINDS[0]);
    let keyed = [arguments.contains_key("using"), text("condition").is_some()];
    let rule = "exactly one of `using` or `condition` is required for every kind but `cross`, \
                which takes neither";
    match (kind, keyed) {
        ("cross", [false, false]) => {}
        ("cross", _) => {
            return Err(refused(format!(
                "a `cross` join of `{JOIN_TABLES}` pairs every row of each table and is on no key: {rule}"
            )));
        }
        (_, [true, false] | [false, true]) => {}
        (_, keyed) => {
            let given = if keyed[0] {
                "both were given"
            } else {
                "neither was given"
            };
            return Err(refused(format!(
                "a `{kind}` join of `{JOIN_TABLES}` is on one key, and {given}: {rule}"
            )));
        }
    }
    let keys = arguments.get("using").and_then(serde_json::Value::as_array);
    let mut seen = std::collections::HashSet::new();
    for key in keys
        .into_iter()
        .flatten()
        .filter_map(serde_json::Value::as_str)
    {
        if !seen.insert(key.to_lowercase()) {
            return Err(refused(format!(
                "the key `{key}` is in `using` of `{JOIN_TABLES}` twice, in any case, as DuckDB \
                 folds a name; a join is on each key once"
            )));
        }
    }
    if let Some(prefix) = text("prefix") {
        if matches!(kind, "semi" | "anti") {
            return Err(refused(format!(
                "the `prefix` of `{JOIN_TABLES}` has no effect on a `{kind}` join, which keeps \
                 `table`'s columns alone: {prefix}"
            )));
        }
        let fault = if prefix.is_empty() {
            Some("is empty")
        } else if prefix.contains('\\') {
            Some("holds a `\\`")
        } else if prefix.chars().any(char::is_control) {
            Some("holds a control character")
        } else {
            None
        };
        if let Some(fault) = fault {
            return Err(refused(format!(
                "the `prefix` of `{JOIN_TABLES}` {fault}, which the rename pattern \
                 `AS '<prefix>\\0'` it is written into cannot carry: {prefix:?}"
            )));
        }
    }
    if let Some(condition) = text("condition") {
        ends_no_statement(
            "SELECT 1 FROM a JOIN b ON ",
            "condition",
            "condition",
            condition,
        )?;
    }
    Ok(())
}

/// Whether the tables [`JOIN_TABLES`] reads make one join: `table` and `other`
/// are not one table, in any case, as [`made_by_a_step`] compares names. A
/// table joined to itself needs an alias for each side, which a condition would
/// have to name and arc does not write.
fn join_tables_reads_checks(reads: &Reads) -> Result<()> {
    let (table, other) = (reads.one("table"), reads.one("other"));
    if table.to_lowercase() == other.to_lowercase() {
        return Err(refused(format!(
            "`{JOIN_TABLES}` reads `{other}` as both `table` and `other`; a table is not joined \
             to itself, since each side would need an alias"
        )));
    }
    Ok(())
}

/// The `parameters` schema of [`APPEND_ROWS`]: none. Closed to any key, as an
/// operator's `with:` schema is, so the tables it stacks are all it takes.
fn append_rows_parameters() -> serde_json::Value {
    serde_json::json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "type": "object",
        "additionalProperties": false,
        "properties": {},
    })
}

/// The SQL step of [`APPEND_ROWS`]: a table named for the step, made by the rows
/// of the table it is applied to followed by those of each table in `other`, in
/// the order given, as `UNION ALL BY NAME` stacks them: columns matched by name,
/// a column a table lacks null in its rows, and every row kept. Each table is
/// written as [`from_ident`] writes it, and one repeated, or `table` itself in
/// `other`, is stacked again.
fn append_rows_sql(recording: &Recording) -> String {
    let selects: Vec<String> = std::iter::once(recording.on)
        .chain(recording.reads.list("other").iter().map(String::as_str))
        .map(|table| format!("SELECT * FROM {}", from_ident(table)))
        .collect();
    format!(
        "CREATE OR REPLACE TABLE {} AS\n{};\n",
        quote_ident(recording.name),
        selects.join("\nUNION ALL BY NAME\n"),
    )
}

/// The `parameters` schema of [`READ_FILE`]: one required string, `path`,
/// annotated as a `path`. Closed to any other key, as [`hide_column_parameters`]
/// is.
///
/// The path is written as a single-quoted literal, so [`Operation::admit`]
/// holds it only to be a path at all: not empty or blank, and no control
/// character. It is not required to exist, since a fetch step may write it
/// later and DuckDB fails the run on a path that matches nothing.
fn read_file_parameters() -> serde_json::Value {
    serde_json::json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "type": "object",
        "additionalProperties": false,
        "required": ["path"],
        "properties": {
            "path": {
                "type": "string",
                "x-kind": "path",
                "description": "What the table is read from: a relative or absolute path, a glob or a URL, \
                    as DuckDB's `FROM '…'` reads it, its format taken from its ending.",
            }
        },
    })
}

/// Escape `text` for inclusion inside a single-quoted SQL string literal by
/// doubling every `'`.
fn sql_string(text: &str) -> String {
    text.replace('\'', "''")
}

/// The `parameters` schema of [`REORDER_COLUMNS`]: a required list of column
/// names `columns` and an optional boolean `keep_others` (`true` by default).
fn reorder_columns_parameters() -> serde_json::Value {
    serde_json::json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "columns": {
                "type": "array",
                "items": { "type": "string", "x-kind": "column", "x-of": ["table"] },
                "minItems": 1,
                "description": "The columns placed first, in the order given: names, not SQL, \
                    so a name that needs quotes is given without them. \
                    A name the table does not have fails the run.",
            },
            "keep_others": {
                "type": "boolean",
                "default": true,
                "description": "Whether the remaining columns of the table follow `columns` in \
                    their existing order (`true`, the default) or are dropped (`false`).",
            }
        },
        "required": ["columns"],
    })
}

/// Refuse duplicate column names in `columns` of [`REORDER_COLUMNS`], compared
/// case-insensitively as DuckDB folds identifiers.
fn reorder_columns_checks(arguments: &serde_json::Map<String, serde_json::Value>) -> Result<()> {
    let mut seen = std::collections::HashSet::new();
    for col in arguments
        .get("columns")
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(serde_json::Value::as_str)
    {
        if !seen.insert(col.to_lowercase()) {
            return Err(refused(format!(
                "the column `{col}` is in `columns` of `{REORDER_COLUMNS}` twice, in any case, \
                 as DuckDB folds a name; name each column once"
            )));
        }
    }
    Ok(())
}

/// The SQL step of [`REORDER_COLUMNS`]: `SELECT <cols>, * EXCLUDE (<cols>)`
/// when `keep_others` is true (default), or `SELECT <cols>` when false.
fn reorder_columns_sql(recording: &Recording) -> String {
    let cols: Vec<String> = recording
        .arguments
        .get("columns")
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(serde_json::Value::as_str)
        .map(column_ident)
        .collect();
    let list = cols.join(", ");
    let keep_others = recording
        .arguments
        .get("keep_others")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(true);
    let select = if keep_others {
        format!("{list}, * EXCLUDE ({list})")
    } else {
        list
    };
    format!(
        "CREATE OR REPLACE TABLE {} AS\nSELECT {select}\nFROM {};\n",
        quote_ident(recording.name),
        from_ident(recording.on),
    )
}

/// The modes [`SPLIT_COLUMN`] supports, in schema order. The first is default.
const SPLIT_MODES: [&str; 3] = ["delimiter", "position", "list"];

/// The `parameters` schema of [`SPLIT_COLUMN`].
fn split_column_parameters() -> serde_json::Value {
    serde_json::json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "column": {
                "type": "string",
                "description": "The name of the column split, as the table names it; \
                    a name, not SQL, so a name that needs quotes is given without them.",
                "x-kind": "column",
                "x-of": ["table"],
            },
            "into": {
                "type": "array",
                "items": { "type": "string", "x-kind": "column", "x-new": true },
                "minItems": 1,
                "description": "The names of the new columns created from the split: one name \
                    per part in `delimiter` or `position` mode, and exactly one name in `list` mode. \
                    A name that clashes with an existing column (other than a dropped `column`) fails the run.",
            },
            "mode": {
                "type": "string",
                "enum": SPLIT_MODES,
                "default": SPLIT_MODES[0],
                "description": "How `column` is split: `delimiter` splits on `delimiter` into one \
                    column per part (`string_split(...)[i]`), `position` cuts fixed-width or \
                    positional slices with `substr`, and `list` splits on `delimiter` into one list column.",
            },
            "delimiter": {
                "type": "string",
                "description": "The non-empty separator string for `delimiter` and `list` modes.",
            },
            "widths": {
                "type": "array",
                "items": { "type": "integer", "minimum": 1, "maximum": i64::MAX },
                "minItems": 1,
                "description": "Character width of each output column in `position` mode, one \
                    positive integer per name in `into`.",
            },
            "starts": {
                "type": "array",
                "items": { "type": "integer", "minimum": 1, "maximum": i64::MAX },
                "minItems": 1,
                "description": "Optional 1-based start positions in `position` mode, one per name \
                    in `into`; when omitted, slices follow contiguously from position 1.",
            },
            "keep_source": {
                "type": "boolean",
                "default": true,
                "description": "Whether to keep the original `column` (`true`, the default) or \
                    drop it (`false`).",
            }
        },
        "required": ["column", "into"],
    })
}

/// Validate mode-dependent arguments and target uniqueness for [`SPLIT_COLUMN`].
fn split_column_checks(arguments: &serde_json::Map<String, serde_json::Value>) -> Result<()> {
    let mode = arguments
        .get("mode")
        .and_then(serde_json::Value::as_str)
        .unwrap_or(SPLIT_MODES[0]);
    let into: Vec<&str> = arguments
        .get("into")
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(serde_json::Value::as_str)
        .collect();
    let mut seen = std::collections::HashSet::new();
    for name in &into {
        if !seen.insert(name.to_lowercase()) {
            return Err(refused(format!(
                "the target column `{name}` is in `into` of `{SPLIT_COLUMN}` twice, in any case, \
                 as DuckDB folds a name; give each output column its own name"
            )));
        }
    }
    match mode {
        "delimiter" | "list" => {
            match arguments
                .get("delimiter")
                .and_then(serde_json::Value::as_str)
            {
                Some(d) if !d.is_empty() => {}
                Some(_) => {
                    return Err(refused(format!(
                        "the `delimiter` of `{SPLIT_COLUMN}` cannot be empty in `{mode}` mode"
                    )));
                }
                None => {
                    return Err(refused(format!(
                        "`{SPLIT_COLUMN}` in `{mode}` mode needs `delimiter`, and none was given"
                    )));
                }
            }
            for forbidden in ["widths", "starts"] {
                if arguments.contains_key(forbidden) {
                    return Err(refused(format!(
                        "`{forbidden}` of `{SPLIT_COLUMN}` is only for `position` mode, not `{mode}`"
                    )));
                }
            }
            if mode == "list" && into.len() != 1 {
                return Err(refused(format!(
                    "`{SPLIT_COLUMN}` in `list` mode writes one list column, so `into` must name \
                     exactly 1 column, not {}",
                    into.len()
                )));
            }
        }
        "position" => {
            if arguments.contains_key("delimiter") {
                return Err(refused(format!(
                    "`delimiter` of `{SPLIT_COLUMN}` is not used in `position` mode"
                )));
            }
            let Some(widths) = arguments
                .get("widths")
                .and_then(serde_json::Value::as_array)
            else {
                return Err(refused(format!(
                    "`{SPLIT_COLUMN}` in `position` mode needs `widths`, and none was given"
                )));
            };
            if widths.len() != into.len() {
                return Err(refused(format!(
                    "`widths` of `{SPLIT_COLUMN}` has {} entries, which must match the {} names in `into`",
                    widths.len(),
                    into.len()
                )));
            }
            if let Some(starts) = arguments
                .get("starts")
                .and_then(serde_json::Value::as_array)
            {
                if starts.len() != into.len() {
                    return Err(refused(format!(
                        "`starts` of `{SPLIT_COLUMN}` has {} entries, which must match the {} names in `into`",
                        starts.len(),
                        into.len()
                    )));
                }
            } else {
                let mut pos: i128 = 1;
                for w in widths.iter().filter_map(serde_json::Value::as_i64) {
                    if pos > i128::from(i64::MAX) {
                        return Err(refused(format!(
                            "`widths` of `{SPLIT_COLUMN}` sums past the largest 64-bit position"
                        )));
                    }
                    pos += i128::from(w);
                }
            }
        }
        _ => {}
    }
    Ok(())
}

/// The SQL step of [`SPLIT_COLUMN`]: creates temporary `__arc_split_<i>`
/// columns and renames them in one transaction so name clashes fail cleanly.
fn split_column_sql(recording: &Recording) -> String {
    let table = quote_ident(recording.name);
    let source = recording.column("column");
    let from = from_ident(recording.on);
    let mode = recording
        .arguments
        .get("mode")
        .and_then(serde_json::Value::as_str)
        .unwrap_or(SPLIT_MODES[0]);
    let keep_source = recording
        .arguments
        .get("keep_source")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(true);
    let into: Vec<&str> = recording
        .arguments
        .get("into")
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(serde_json::Value::as_str)
        .collect();
    let base = if keep_source {
        "*".to_string()
    } else {
        format!("* EXCLUDE ({source})")
    };
    let mut projections = Vec::with_capacity(into.len());
    let mut renames = String::new();
    match mode {
        "delimiter" => {
            let delim = sql_string(recording.text("delimiter"));
            for (i, target) in into.iter().enumerate() {
                let idx = i + 1;
                let tmp = format!("__arc_split_{idx}");
                projections.push(format!(
                    "string_split(CAST({source} AS VARCHAR), '{delim}')[{idx}] AS {tmp}"
                ));
                renames.push_str(&format!(
                    "ALTER TABLE {table} RENAME COLUMN {tmp} TO {};\n",
                    column_ident(target)
                ));
            }
        }
        "list" => {
            let delim = sql_string(recording.text("delimiter"));
            if let Some(target) = into.first() {
                projections.push(format!(
                    "string_split(CAST({source} AS VARCHAR), '{delim}') AS __arc_split_1"
                ));
                renames.push_str(&format!(
                    "ALTER TABLE {table} RENAME COLUMN __arc_split_1 TO {};\n",
                    column_ident(target)
                ));
            }
        }
        "position" => {
            let widths: Vec<i64> = recording
                .arguments
                .get("widths")
                .and_then(serde_json::Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(serde_json::Value::as_i64)
                .collect();
            let starts: Vec<i64> = match recording
                .arguments
                .get("starts")
                .and_then(serde_json::Value::as_array)
            {
                Some(list) => list.iter().filter_map(serde_json::Value::as_i64).collect(),
                None => {
                    let mut acc = 1i64;
                    widths
                        .iter()
                        .map(|&w| {
                            let here = acc;
                            acc = acc.saturating_add(w);
                            here
                        })
                        .collect()
                }
            };
            for (i, ((target, start), width)) in into
                .iter()
                .zip(starts.iter())
                .zip(widths.iter())
                .enumerate()
            {
                let idx = i + 1;
                let tmp = format!("__arc_split_{idx}");
                projections.push(format!(
                    "substr(CAST({source} AS VARCHAR), {start}, {width}) AS {tmp}"
                ));
                renames.push_str(&format!(
                    "ALTER TABLE {table} RENAME COLUMN {tmp} TO {};\n",
                    column_ident(target)
                ));
            }
        }
        _ => {}
    }
    format!(
        "BEGIN TRANSACTION;\nCREATE OR REPLACE TABLE {table} AS\nSELECT {base}, {}\nFROM {from};\n{renames}COMMIT;\n",
        projections.join(", "),
    )
}

/// The modes [`PROMOTE_HEADERS`] supports, in schema order.
const HEADER_MODES: [&str; 3] = ["promote", "demote", "clean"];

/// The naming styles `clean` mode of [`PROMOTE_HEADERS`] supports.
const HEADER_CLEAN_STYLES: [&str; 4] = ["snake", "lower", "upper", "trim"];

/// The `parameters` schema of [`PROMOTE_HEADERS`].
fn promote_headers_parameters() -> serde_json::Value {
    serde_json::json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "mode": {
                "type": "string",
                "enum": HEADER_MODES,
                "default": HEADER_MODES[0],
                "description": "Whether to `promote` a data row to column headers (default), \
                    `demote` the current column headers into a new first data row under default \
                    names (`column0`, `column1`, …), or `clean` the existing column names.",
            },
            "row": {
                "type": "integer",
                "minimum": 1,
                "maximum": i64::MAX,
                "default": 1,
                "description": "The 1-based row number to promote to column headers in `promote` \
                    mode (1 by default); rows up to and including `row` are removed from the data.",
            },
            "style": {
                "type": "string",
                "enum": HEADER_CLEAN_STYLES,
                "default": HEADER_CLEAN_STYLES[0],
                "description": "How column names are normalised in `clean` mode: `snake` \
                    (strip accents, lower case, underscores), `lower`, `upper` or `trim`.",
            }
        },
    })
}

/// Validate mode-dependent options for [`PROMOTE_HEADERS`].
fn promote_headers_checks(arguments: &serde_json::Map<String, serde_json::Value>) -> Result<()> {
    let mode = arguments
        .get("mode")
        .and_then(serde_json::Value::as_str)
        .unwrap_or(HEADER_MODES[0]);
    if arguments.contains_key("row") && mode != "promote" {
        return Err(refused(format!(
            "`row` of `{PROMOTE_HEADERS}` is only for `promote` mode, not `{mode}`"
        )));
    }
    if arguments.contains_key("style") && mode != "clean" {
        return Err(refused(format!(
            "`style` of `{PROMOTE_HEADERS}` is only for `clean` mode, not `{mode}`"
        )));
    }
    Ok(())
}

/// Shared recursive deduplication CTE for [`PROMOTE_HEADERS`] `promote` and
/// `clean` modes: walks `__arc_named` in column order and assigns each column
/// either its `base_name` or the first `<base_name>_<k>` not yet in the
/// case-folded `used` list.
const HEADER_DEDUPE_CTE: &str = "\
__arc_cnt AS (SELECT count(*) AS n FROM __arc_named), \
__arc_deduped(column_index, column_name, final_name, used) AS (\
   SELECT r.column_index, r.column_name, r.base_name, [lower(r.base_name)] \
   FROM __arc_named r \
   WHERE r.column_index = (SELECT min(column_index) FROM __arc_named) \
   UNION ALL \
   SELECT nxt.column_index, nxt.column_name, pick.cand, \
          list_append(res.used, lower(pick.cand)) \
   FROM __arc_deduped res \
   JOIN __arc_named nxt ON nxt.column_index = (\
       SELECT min(column_index) FROM __arc_named WHERE column_index > res.column_index\
   ) \
   CROSS JOIN LATERAL (\
       SELECT cand FROM (\
           SELECT nxt.base_name AS cand, 0 AS ord \
           UNION ALL \
           SELECT nxt.base_name || '_' || s.k AS cand, s.k AS ord \
           FROM generate_series(2, (SELECT n FROM __arc_cnt) + 1) s(k)\
       ) \
       WHERE NOT list_contains(res.used, lower(cand)) \
       ORDER BY ord \
       LIMIT 1\
   ) pick\
)";

/// The SQL step of [`PROMOTE_HEADERS`]: builds the projection dynamically into
/// `__arc_headers_sql` referencing the input table directly so DuckDB lineage
/// records the read edge, then materialises the table through `query()`.
fn promote_headers_sql(recording: &Recording) -> String {
    let table = quote_ident(recording.name);
    let from = from_ident(recording.on);
    let from_lit = sql_string(&from);
    let raw_lit = sql_string(recording.on);
    let mode = recording
        .arguments
        .get("mode")
        .and_then(serde_json::Value::as_str)
        .unwrap_or(HEADER_MODES[0]);
    let builder = match mode {
        "demote" => format!(
            "SELECT 'SELECT ' || string_agg(\
                '''' || replace(column_name, '''', '''''') || ''' AS column' || (column_index - 1), \
                ', ' ORDER BY column_index\
             ) || ' UNION ALL SELECT ' || string_agg(\
                'CAST(\"' || replace(column_name, '\"', '\"\"') || '\" AS VARCHAR) AS column' || (column_index - 1), \
                ', ' ORDER BY column_index\
             ) || ' FROM {from_lit}' \
             FROM duckdb_columns() \
             WHERE lower(table_name) = lower('{raw_lit}') \
               AND database_name = current_database() \
               AND schema_name = current_schema() \
               AND EXISTS (SELECT 1 FROM (SELECT count(*) FROM {from}))"
        ),
        "clean" => {
            let style = recording
                .arguments
                .get("style")
                .and_then(serde_json::Value::as_str)
                .unwrap_or(HEADER_CLEAN_STYLES[0]);
            let base_expr = match style {
                "lower" => {
                    "coalesce(nullif(lower(trim(column_name)), ''), 'column_' || (column_index - 1))"
                }
                "upper" => {
                    "coalesce(nullif(upper(trim(column_name)), ''), 'column_' || (column_index - 1))"
                }
                "trim" => {
                    "coalesce(nullif(trim(column_name), ''), 'column_' || (column_index - 1))"
                }
                _ => {
                    "coalesce(nullif(trim(regexp_replace(lower(strip_accents(column_name)), '[^a-z0-9]+', '_', 'g'), '_'), ''), 'column_' || (column_index - 1))"
                }
            };
            format!(
                "WITH RECURSIVE __arc_named AS (\
                    SELECT column_index, column_name, {base_expr} AS base_name \
                    FROM duckdb_columns() \
                    WHERE lower(table_name) = lower('{raw_lit}') \
                      AND database_name = current_database() \
                      AND schema_name = current_schema() \
                      AND EXISTS (SELECT 1 FROM (SELECT count(*) FROM {from}))\
                 ), \
                 {HEADER_DEDUPE_CTE} \
                 SELECT 'SELECT ' || string_agg(\
                    '\"' || replace(column_name, '\"', '\"\"') || '\" AS \"' || replace(final_name, '\"', '\"\"') || '\"', \
                    ', ' ORDER BY column_index\
                 ) || ' FROM {from_lit}' \
                 FROM __arc_deduped"
            )
        }
        _ => {
            let row = recording
                .arguments
                .get("row")
                .and_then(serde_json::Value::as_i64)
                .unwrap_or(1);
            format!(
                "WITH RECURSIVE __arc_numbered AS (\
                    SELECT row_number() OVER () AS __arc_rn, * FROM {from}\
                 ), \
                 __arc_hdr AS (\
                    SELECT col, val \
                    FROM (SELECT COLUMNS(* EXCLUDE (__arc_rn))::VARCHAR FROM __arc_numbered WHERE __arc_rn = {row}) \
                    UNPIVOT INCLUDE NULLS (val FOR col IN (COLUMNS(*)))\
                 ), \
                 __arc_named AS (\
                    SELECT c.column_index, c.column_name, \
                           coalesce(nullif(trim(h.val), ''), c.column_name) AS base_name \
                    FROM duckdb_columns() c \
                    LEFT JOIN __arc_hdr h ON h.col = c.column_name \
                    WHERE lower(c.table_name) = lower('{raw_lit}') \
                      AND c.database_name = current_database() \
                      AND c.schema_name = current_schema()\
                 ), \
                 {HEADER_DEDUPE_CTE} \
                 SELECT 'SELECT ' || string_agg(\
                    '\"' || replace(column_name, '\"', '\"\"') || '\" AS \"' || replace(final_name, '\"', '\"\"') || '\"', \
                    ', ' ORDER BY column_index\
                 ) || ' FROM (SELECT *, row_number() OVER () AS __arc_rn FROM {from_lit}) WHERE __arc_rn > {row}' \
                 FROM __arc_deduped"
            )
        }
    };
    format!(
        "SET VARIABLE __arc_headers_sql = ({builder});\n\
         CREATE OR REPLACE TABLE {table} AS\n\
         SELECT * FROM query(getvariable('__arc_headers_sql'));\n"
    )
}

/// The analytical roles [`SET_COLUMN_METADATA`] offers for `role`.
const COLUMN_ROLES: [&str; 9] = [
    "key",
    "dimension",
    "measure",
    "label",
    "identifier",
    "timestamp",
    "feature",
    "target",
    "ignore",
];

/// The `parameters` schema of [`SET_COLUMN_METADATA`].
fn set_column_metadata_parameters() -> serde_json::Value {
    serde_json::json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "column": {
                "type": "string",
                "description": "The name of one column annotated, as the table names it; \
                    give with at least one of `role`, `description`, `format` or `unit` \
                    (or use `columns` to annotate multiple columns in one step). \
                    A name the table does not have fails the run.",
                "x-kind": "column",
                "x-of": ["table"],
            },
            "role": {
                "type": "string",
                "enum": COLUMN_ROLES,
                "description": "The analytical role of `column`, stored under `role` in the \
                    column's JSON comment.",
            },
            "description": {
                "type": "string",
                "description": "A single-line description of what `column` holds, stored under \
                    `description` in the column's JSON comment.",
            },
            "format": {
                "type": "string",
                "description": "A display format hint for `column` (such as `currency`, `percent` \
                    or `0.00`), stored under `format` in the column's JSON comment.",
            },
            "unit": {
                "type": "string",
                "description": "The unit of measurement for `column` (such as `USD`, `kg` or \
                    `ms`), stored under `unit` in the column's JSON comment.",
            },
            "columns": {
                "type": "array",
                "minItems": 1,
                "description": "Annotate multiple columns on the same table in one transaction \
                    (use instead of `column` and top-level metadata fields, because DuckDB \
                    `CREATE TABLE AS` does not carry column comments onto later tables). Each \
                    entry names `column` and at least one of `role`, `description`, `format` \
                    or `unit`.",
                "items": {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["column"],
                    "properties": {
                        "column": {
                            "type": "string",
                            "description": "The name of the column annotated, as the table names it.",
                            "x-kind": "column",
                            "x-of": ["table"],
                        },
                        "role": {
                            "type": "string",
                            "enum": COLUMN_ROLES,
                            "description": "The analytical role of the column.",
                        },
                        "description": {
                            "type": "string",
                            "description": "A single-line description of what the column holds.",
                        },
                        "format": {
                            "type": "string",
                            "description": "A display format hint for the column.",
                        },
                        "unit": {
                            "type": "string",
                            "description": "The unit of measurement for the column.",
                        }
                    }
                }
            }
        }
    })
}

/// Check that a metadata object holds at least one of `role`, `description`,
/// `format` or `unit`, and that string metadata fields are neither blank nor
/// control-bearing.
fn check_metadata_fields(
    map: &serde_json::Map<String, serde_json::Value>,
    owner: &str,
) -> Result<()> {
    let fields = ["role", "description", "format", "unit"];
    if !fields.iter().any(|k| map.contains_key(*k)) {
        return Err(refused(format!(
            "{owner} needs at least one of `role`, `description`, `format` or `unit`"
        )));
    }
    for key in ["description", "format", "unit"] {
        if let Some(text) = map.get(key).and_then(serde_json::Value::as_str) {
            if text.trim().is_empty() {
                return Err(refused(format!("the `{key}` of {owner} is empty or blank")));
            }
            if text.chars().any(char::is_control) {
                return Err(refused(format!(
                    "the `{key}` of {owner} holds a control character"
                )));
            }
        }
    }
    Ok(())
}

/// Require either `column` + metadata fields or `columns` (not both, not
/// neither), and refuse duplicate columns or blank/control-bearing metadata
/// strings in [`SET_COLUMN_METADATA`].
fn set_column_metadata_checks(
    arguments: &serde_json::Map<String, serde_json::Value>,
) -> Result<()> {
    let single_fields = ["column", "role", "description", "format", "unit"];
    let has_single = single_fields.iter().any(|k| arguments.contains_key(*k));
    let has_multi = arguments.contains_key("columns");
    if has_single && has_multi {
        return Err(refused(format!(
            "`{SET_COLUMN_METADATA}` takes either `column` with metadata fields or `columns`, \
             not both"
        )));
    }
    if !has_single && !has_multi {
        return Err(refused(format!(
            "`{SET_COLUMN_METADATA}` needs either `column` with metadata fields or `columns`"
        )));
    }
    if has_single {
        if !arguments.contains_key("column") {
            return Err(refused(format!(
                "`{SET_COLUMN_METADATA}` needs `column` when setting top-level metadata fields"
            )));
        }
        check_metadata_fields(arguments, &format!("`{SET_COLUMN_METADATA}`"))?;
    } else if let Some(entries) = arguments
        .get("columns")
        .and_then(serde_json::Value::as_array)
    {
        let mut seen = std::collections::HashSet::new();
        for (idx, entry) in entries.iter().enumerate() {
            if let Some(obj) = entry.as_object() {
                if let Some(col) = obj.get("column").and_then(serde_json::Value::as_str)
                    && !seen.insert(col.to_lowercase())
                {
                    return Err(refused(format!(
                        "the column `{col}` appears twice in `columns` of \
                         `{SET_COLUMN_METADATA}`, in any case, as DuckDB folds a name; \
                         annotate each column once"
                    )));
                }
                check_metadata_fields(
                    obj,
                    &format!("entry `columns[{idx}]` of `{SET_COLUMN_METADATA}`"),
                )?;
            }
        }
    }
    Ok(())
}

/// Format one `COMMENT ON COLUMN` statement with a sorted-key JSON payload.
fn metadata_comment_sql(
    table: &str,
    col_raw: &str,
    map: &serde_json::Map<String, serde_json::Value>,
) -> String {
    let col = column_ident(col_raw);
    let mut payload = serde_json::Map::new();
    for key in ["description", "format", "role", "unit"] {
        if let Some(value) = map.get(key).and_then(serde_json::Value::as_str) {
            payload.insert(key.to_string(), value.into());
        }
    }
    let comment = sql_string(&serde_json::Value::Object(payload).to_string());
    format!("COMMENT ON COLUMN {table}.{col} IS '{comment}';\n")
}

/// The SQL step of [`SET_COLUMN_METADATA`]: copies the table and attaches a
/// sorted-key JSON comment to each target column inside one transaction.
fn set_column_metadata_sql(recording: &Recording) -> String {
    let table = quote_ident(recording.name);
    let mut comments = String::new();
    if let Some(entries) = recording
        .arguments
        .get("columns")
        .and_then(serde_json::Value::as_array)
    {
        for entry in entries.iter().filter_map(serde_json::Value::as_object) {
            let col_raw = entry
                .get("column")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default();
            comments.push_str(&metadata_comment_sql(&table, col_raw, entry));
        }
    } else {
        let col_raw = recording
            .arguments
            .get("column")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default();
        comments.push_str(&metadata_comment_sql(&table, col_raw, recording.arguments));
    }
    format!(
        "BEGIN TRANSACTION;\nCREATE OR REPLACE TABLE {table} AS\nSELECT *\nFROM {};\n{comments}COMMIT;\n",
        from_ident(recording.on),
    )
}

/// The encoding methods [`ENCODE_COLUMN`] supports, in schema order.
const ENCODE_METHODS: [&str; 4] = ["one_hot", "label", "target", "collapse"];

/// The `parameters` schema of [`ENCODE_COLUMN`].
fn encode_column_parameters() -> serde_json::Value {
    serde_json::json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "method": {
                "type": "string",
                "enum": ENCODE_METHODS,
                "default": ENCODE_METHODS[0],
                "description": "How categories are encoded: `one_hot` creates 0/1 indicator \
                    columns, `label` assigns 0-based integer codes, `target` encodes each \
                    category by the mean of `target`, and `collapse` turns 0/1 indicator \
                    `columns` back into one categorical column.",
            },
            "column": {
                "type": "string",
                "description": "The categorical column to encode in `one_hot`, `label` or \
                    `target` mode.",
                "x-kind": "column",
                "x-of": ["table"],
            },
            "columns": {
                "type": "array",
                "items": { "type": "string", "x-kind": "column", "x-of": ["table"] },
                "minItems": 1,
                "description": "The 0/1 indicator columns to collapse into one column in \
                    `collapse` mode.",
            },
            "into": {
                "type": "string",
                "description": "The name of the new output column: required in `collapse` mode, \
                    optional in `label` and `target` modes (omitting replaces `column` in place).",
                "x-kind": "column",
                "x-new": true,
            },
            "target": {
                "type": "string",
                "description": "The numeric target column averaged per category in `target` mode.",
                "x-kind": "column",
                "x-of": ["table"],
            },
            "categories": {
                "type": "array",
                "items": { "type": "string" },
                "minItems": 1,
                "description": "Optional explicit category list for `one_hot` (fixed indicator \
                    columns) or `label` (ordinal 0..N-1 mapping in the order given).",
            },
            "prefix": {
                "type": "string",
                "description": "Prefix placed before each indicator column name in `one_hot` \
                    mode (`<column>_` by default; `\"\"` writes bare category names).",
            },
            "include_null": {
                "type": "boolean",
                "default": false,
                "description": "Whether `one_hot` adds a `<prefix>missing` indicator column for \
                    NULL values (`false` by default, leaving NULL rows with 0 in every indicator).",
            },
            "keep_source": {
                "type": "boolean",
                "default": true,
                "description": "Whether to keep the source column(s) in `one_hot` and `collapse` \
                    modes (`true` by default) or drop them (`false`).",
            }
        },
    })
}

/// Validate method-dependent parameters and column/category uniqueness for
/// [`ENCODE_COLUMN`].
fn encode_column_checks(arguments: &serde_json::Map<String, serde_json::Value>) -> Result<()> {
    let method = arguments
        .get("method")
        .and_then(serde_json::Value::as_str)
        .unwrap_or(ENCODE_METHODS[0]);
    let forbid = |keys: &[&str]| -> Result<()> {
        for key in keys {
            if arguments.contains_key(*key) {
                return Err(refused(format!(
                    "`{key}` of `{ENCODE_COLUMN}` is not used in `{method}` mode"
                )));
            }
        }
        Ok(())
    };
    let require = |key: &str| -> Result<()> {
        if !arguments.contains_key(key) {
            return Err(refused(format!(
                "`{ENCODE_COLUMN}` in `{method}` mode needs `{key}`, and none was given"
            )));
        }
        Ok(())
    };
    match method {
        "one_hot" => {
            require("column")?;
            forbid(&["columns", "into", "target"])?;
            let col = arguments
                .get("column")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default();
            let prefix = match arguments.get("prefix").and_then(serde_json::Value::as_str) {
                Some(p) => {
                    if p.chars().any(char::is_control) {
                        return Err(refused(format!(
                            "the `prefix` of `{ENCODE_COLUMN}` holds a control character: {p:?}"
                        )));
                    }
                    p.to_string()
                }
                None => format!("{col}_"),
            };
            let include_null = arguments
                .get("include_null")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false);
            if let Some(cats) = arguments
                .get("categories")
                .and_then(serde_json::Value::as_array)
            {
                let mut seen = std::collections::HashSet::new();
                for cat in cats.iter().filter_map(serde_json::Value::as_str) {
                    let out_name = format!("{prefix}{cat}");
                    if out_name.trim().is_empty() {
                        return Err(refused(format!(
                            "a category of `{ENCODE_COLUMN}` produces an empty or blank column name"
                        )));
                    }
                    if !seen.insert(out_name.to_lowercase()) {
                        return Err(refused(format!(
                            "the category `{cat}` of `{ENCODE_COLUMN}` produces a duplicate \
                             column name `{out_name}`"
                        )));
                    }
                }
                if include_null {
                    let missing_name = format!("{prefix}missing");
                    if seen.contains(&missing_name.to_lowercase()) {
                        return Err(refused(format!(
                            "`include_null` of `{ENCODE_COLUMN}` clashes with a category column \
                             named `{missing_name}`"
                        )));
                    }
                }
            }
        }
        "label" => {
            require("column")?;
            forbid(&["columns", "target", "prefix", "include_null", "keep_source"])?;
            if let Some(cats) = arguments
                .get("categories")
                .and_then(serde_json::Value::as_array)
            {
                let mut seen = std::collections::HashSet::new();
                for cat in cats.iter().filter_map(serde_json::Value::as_str) {
                    if !seen.insert(cat) {
                        return Err(refused(format!(
                            "the category `{cat}` is in `categories` of `{ENCODE_COLUMN}` twice"
                        )));
                    }
                }
            }
        }
        "target" => {
            require("column")?;
            require("target")?;
            forbid(&[
                "columns",
                "categories",
                "prefix",
                "include_null",
                "keep_source",
            ])?;
        }
        "collapse" => {
            require("columns")?;
            require("into")?;
            forbid(&["column", "target", "categories", "prefix", "include_null"])?;
            let mut seen = std::collections::HashSet::new();
            for col in arguments
                .get("columns")
                .and_then(serde_json::Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(serde_json::Value::as_str)
            {
                if !seen.insert(col.to_lowercase()) {
                    return Err(refused(format!(
                        "the column `{col}` is in `columns` of `{ENCODE_COLUMN}` twice, in any \
                         case, as DuckDB folds a name; name each indicator once"
                    )));
                }
            }
        }
        _ => {}
    }
    Ok(())
}

/// The SQL step of [`ENCODE_COLUMN`].
fn encode_column_sql(recording: &Recording) -> String {
    let table = quote_ident(recording.name);
    let from = from_ident(recording.on);
    let method = recording
        .arguments
        .get("method")
        .and_then(serde_json::Value::as_str)
        .unwrap_or(ENCODE_METHODS[0]);
    match method {
        "one_hot" => {
            let raw_col = recording.text("column");
            let col = column_ident(raw_col);
            let keep_source = recording
                .arguments
                .get("keep_source")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(true);
            let include_null = recording
                .arguments
                .get("include_null")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false);
            let prefix = recording
                .arguments
                .get("prefix")
                .and_then(serde_json::Value::as_str)
                .map_or_else(|| format!("{raw_col}_"), str::to_string);
            let base = if keep_source {
                "*".to_string()
            } else {
                format!("* EXCLUDE ({col})")
            };
            if let Some(cats) = recording
                .arguments
                .get("categories")
                .and_then(serde_json::Value::as_array)
            {
                let mut projs = Vec::new();
                let mut renames = String::new();
                for (i, cat) in cats
                    .iter()
                    .filter_map(serde_json::Value::as_str)
                    .enumerate()
                {
                    let idx = i + 1;
                    let tmp = format!("__arc_enc_{idx}");
                    let cat_lit = sql_string(cat);
                    let out_col = column_ident(&format!("{prefix}{cat}"));
                    projs.push(format!(
                        "CASE WHEN CAST({col} AS VARCHAR) = '{cat_lit}' THEN 1 ELSE 0 END AS {tmp}"
                    ));
                    renames.push_str(&format!(
                        "ALTER TABLE {table} RENAME COLUMN {tmp} TO {out_col};\n"
                    ));
                }
                if include_null {
                    let out_col = column_ident(&format!("{prefix}missing"));
                    projs.push(format!(
                        "CASE WHEN {col} IS NULL THEN 1 ELSE 0 END AS __arc_enc_null"
                    ));
                    renames.push_str(&format!(
                        "ALTER TABLE {table} RENAME COLUMN __arc_enc_null TO {out_col};\n"
                    ));
                }
                format!(
                    "BEGIN TRANSACTION;\nCREATE OR REPLACE TABLE {table} AS\nSELECT {base}, {}\nFROM {from};\n{renames}COMMIT;\n",
                    projs.join(", "),
                )
            } else {
                let pref_lit = sql_string(&prefix);
                let raw_lit = sql_string(recording.on);
                let kept_filter = if keep_source {
                    String::new()
                } else {
                    format!(
                        " AND lower(c.column_name) <> lower('{}')",
                        sql_string(raw_col)
                    )
                };
                let guards = format!(
                    "SELECT CASE WHEN EXISTS (\n\
                       SELECT 1\n\
                       FROM (SELECT DISTINCT '{pref_lit}' || CAST({col} AS VARCHAR) AS __arc_n FROM {from} WHERE {col} IS NOT NULL) AS __arc_d\n\
                       JOIN duckdb_columns() AS c\n\
                         ON lower(c.column_name) = lower(__arc_d.__arc_n)\n\
                        AND lower(c.table_name) = lower('{raw_lit}')\n\
                        AND c.database_name = current_database()\n\
                        AND c.schema_name = current_schema(){kept_filter}\n\
                     ) THEN error('encode-column: an indicator column clashes with an existing column') END;\n\
                     SELECT CASE WHEN EXISTS (\n\
                       SELECT 1\n\
                       FROM (SELECT DISTINCT CAST({col} AS VARCHAR) AS __arc_v FROM {from} WHERE {col} IS NOT NULL) AS __arc_d\n\
                       GROUP BY lower(__arc_d.__arc_v)\n\
                       HAVING count(*) > 1\n\
                     ) THEN error('encode-column: distinct categories differ only in case') END;\n"
                );
                let key_expr = format!(
                    "CASE WHEN {col} IS NOT NULL THEN '{pref_lit}' || CAST({col} AS VARCHAR) END"
                );
                if include_null {
                    let out_null = column_ident(&format!("{prefix}missing"));
                    format!(
                        "BEGIN TRANSACTION;\n\
                         {guards}\
                         CREATE OR REPLACE TABLE {table} AS\n\
                         WITH __arc_src AS (\n\
                           SELECT {base}, row_number() OVER () AS __arc_row_id, {key_expr} AS __arc_key, 1 AS __arc_present, CASE WHEN {col} IS NULL THEN 1 ELSE 0 END AS __arc_null\n\
                           FROM {from}\n\
                         )\n\
                         SELECT * EXCLUDE (__arc_row_id, __arc_null), __arc_null\n\
                         FROM (PIVOT __arc_src ON __arc_key USING coalesce(max(__arc_present), 0))\n\
                         ORDER BY __arc_row_id;\n\
                         ALTER TABLE {table} RENAME COLUMN __arc_null TO {out_null};\n\
                         COMMIT;\n"
                    )
                } else {
                    format!(
                        "BEGIN TRANSACTION;\n\
                         {guards}\
                         CREATE OR REPLACE TABLE {table} AS\n\
                         WITH __arc_src AS (\n\
                           SELECT {base}, row_number() OVER () AS __arc_row_id, {key_expr} AS __arc_key, 1 AS __arc_present\n\
                           FROM {from}\n\
                         )\n\
                         SELECT * EXCLUDE (__arc_row_id)\n\
                         FROM (PIVOT __arc_src ON __arc_key USING coalesce(max(__arc_present), 0))\n\
                         ORDER BY __arc_row_id;\n\
                         COMMIT;\n"
                    )
                }
            }
        }
        "label" => {
            let col = recording.column("column");
            let expr = match recording
                .arguments
                .get("categories")
                .and_then(serde_json::Value::as_array)
            {
                Some(cats) => {
                    let branches: Vec<String> = cats
                        .iter()
                        .filter_map(serde_json::Value::as_str)
                        .enumerate()
                        .map(|(i, c)| format!("WHEN '{}' THEN {i}", sql_string(c)))
                        .collect();
                    format!(
                        "CASE CAST({col} AS VARCHAR) {} ELSE NULL END",
                        branches.join(" ")
                    )
                }
                None => format!(
                    "CASE WHEN {col} IS NULL THEN NULL ELSE dense_rank() OVER (ORDER BY {col} NULLS LAST) - 1 END"
                ),
            };
            write_replace_or_add_column(
                &table,
                &from,
                &col,
                &expr,
                recording.arguments.get("into"),
                "__arc_encoded",
            )
        }
        "target" => {
            let col = recording.column("column");
            let target = recording.column("target");
            let expr = format!(
                "CASE WHEN {col} IS NULL THEN NULL ELSE avg(CAST({target} AS DOUBLE)) OVER (PARTITION BY {col}) END"
            );
            write_replace_or_add_column(
                &table,
                &from,
                &col,
                &expr,
                recording.arguments.get("into"),
                "__arc_encoded",
            )
        }
        "collapse" => {
            let cols: Vec<&str> = recording
                .arguments
                .get("columns")
                .and_then(serde_json::Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(serde_json::Value::as_str)
                .collect();
            let idents: Vec<String> = cols.iter().map(|c| column_ident(c)).collect();
            let keep_source = recording
                .arguments
                .get("keep_source")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(true);
            let base = if keep_source {
                "*".to_string()
            } else {
                format!("* EXCLUDE ({})", idents.join(", "))
            };
            let sum_expr = idents
                .iter()
                .map(|c| format!("coalesce(CAST({c} AS BIGINT), 0)"))
                .collect::<Vec<_>>()
                .join(" + ");
            let branches = cols
                .iter()
                .zip(idents.iter())
                .map(|(raw, ident)| format!("WHEN {ident} = 1 THEN '{}'", sql_string(raw)))
                .collect::<Vec<_>>()
                .join(" ");
            let into = recording.column("into");
            format!(
                "BEGIN TRANSACTION;\nCREATE OR REPLACE TABLE {table} AS\nSELECT {base}, CASE WHEN {sum_expr} > 1 THEN 'multiple' {branches} END AS __arc_collapsed\nFROM {from};\nALTER TABLE {table} RENAME COLUMN __arc_collapsed TO {into};\nCOMMIT;\n"
            )
        }
        _ => String::new(),
    }
}

/// Shared SQL writer for single-column transformations that replace `col` in
/// place when `into` is omitted, or add a new column via transaction +
/// temporary rename (`tmp_name`) when `into` is provided.
fn write_replace_or_add_column(
    table: &str,
    from: &str,
    col: &str,
    expr: &str,
    into: Option<&serde_json::Value>,
    tmp_name: &str,
) -> String {
    match into.and_then(serde_json::Value::as_str) {
        Some(target) => format!(
            "BEGIN TRANSACTION;\nCREATE OR REPLACE TABLE {table} AS\nSELECT *, {expr} AS {tmp_name}\nFROM {from};\nALTER TABLE {table} RENAME COLUMN {tmp_name} TO {};\nCOMMIT;\n",
            column_ident(target),
        ),
        None => format!(
            "CREATE OR REPLACE TABLE {table} AS\nSELECT * REPLACE ({expr} AS {col})\nFROM {from};\n"
        ),
    }
}

/// The scaling methods [`SCALE_COLUMN`] supports, in schema order.
const SCALE_METHODS: [&str; 6] = ["zscore", "minmax", "robust", "log", "log1p", "log10"];

/// The `parameters` schema of [`SCALE_COLUMN`].
fn scale_column_parameters() -> serde_json::Value {
    serde_json::json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "column": {
                "type": "string",
                "description": "The numeric column rescaled, as the table names it.",
                "x-kind": "column",
                "x-of": ["table"],
            },
            "method": {
                "type": "string",
                "enum": SCALE_METHODS,
                "default": SCALE_METHODS[0],
                "description": "How values are rescaled: `zscore` (zero mean, unit sample \
                    standard deviation), `minmax` (mapped to `[min, max]`), `robust` (centred on \
                    median, scaled by interquartile range), `log` (natural log; `<= 0` becomes \
                    NULL), `log1p` (`ln(x + 1)`; `<= -1` becomes NULL) or `log10` (`<= 0` becomes \
                    NULL).",
            },
            "into": {
                "type": "string",
                "description": "Optional name for a new rescaled column; when omitted, `column` \
                    is replaced in place.",
                "x-kind": "column",
                "x-new": true,
            },
            "partition_by": {
                "type": "string",
                "description": "Optional SQL partition list (`region`, `region, product`) to \
                    rescale within groups; allowed for `zscore`, `minmax` and `robust`.",
                "x-kind": "partition",
            },
            "min": {
                "type": "number",
                "default": 0,
                "description": "Lower bound of the target range in `minmax` mode (0 by default).",
            },
            "max": {
                "type": "number",
                "default": 1,
                "description": "Upper bound of the target range in `minmax` mode (1 by default).",
            }
        },
        "required": ["column"],
    })
}

/// Validate method-specific bounds and window partition for [`SCALE_COLUMN`].
fn scale_column_checks(arguments: &serde_json::Map<String, serde_json::Value>) -> Result<()> {
    let method = arguments
        .get("method")
        .and_then(serde_json::Value::as_str)
        .unwrap_or(SCALE_METHODS[0]);
    if (arguments.contains_key("min") || arguments.contains_key("max")) && method != "minmax" {
        return Err(refused(format!(
            "`min` and `max` of `{SCALE_COLUMN}` are only for `minmax` mode, not `{method}`"
        )));
    }
    if method == "minmax" {
        let min = arguments
            .get("min")
            .and_then(serde_json::Value::as_f64)
            .unwrap_or(0.0);
        let max = arguments
            .get("max")
            .and_then(serde_json::Value::as_f64)
            .unwrap_or(1.0);
        if !min.is_finite() || !max.is_finite() || min >= max {
            return Err(refused(format!(
                "`min` ({min}) of `{SCALE_COLUMN}` must be strictly less than `max` ({max})"
            )));
        }
    }
    if let Some(partition_by) = arguments
        .get("partition_by")
        .and_then(serde_json::Value::as_str)
    {
        if matches!(method, "log" | "log1p" | "log10") {
            return Err(refused(format!(
                "`partition_by` of `{SCALE_COLUMN}` is not used in `{method}` mode"
            )));
        }
        probe_partition_in_window(SCALE_COLUMN, "partition_by", partition_by)?;
    }
    Ok(())
}

/// The SQL step of [`SCALE_COLUMN`].
fn scale_column_sql(recording: &Recording) -> String {
    let table = quote_ident(recording.name);
    let from = from_ident(recording.on);
    let col = recording.column("column");
    let method = recording
        .arguments
        .get("method")
        .and_then(serde_json::Value::as_str)
        .unwrap_or(SCALE_METHODS[0]);
    let win = match recording
        .arguments
        .get("partition_by")
        .and_then(serde_json::Value::as_str)
    {
        Some(part) => format!("PARTITION BY {part}\n"),
        None => String::new(),
    };
    let val = format!("CAST({col} AS DOUBLE)");
    let expr = match method {
        "minmax" => {
            let min_v = recording.arguments.get("min");
            let max_v = recording.arguments.get("max");
            let min_f = min_v.and_then(serde_json::Value::as_f64).unwrap_or(0.0);
            let max_f = max_v.and_then(serde_json::Value::as_f64).unwrap_or(1.0);
            let unit = format!(
                "({val} - min({val}) OVER ({win})) / nullif(max({val}) OVER ({win}) - min({val}) OVER ({win}), 0)"
            );
            if min_f == 0.0 && max_f == 1.0 {
                unit
            } else {
                let min_s = min_v.map_or_else(|| "0".to_string(), ToString::to_string);
                let max_s = max_v.map_or_else(|| "1".to_string(), ToString::to_string);
                format!("{min_s} + ({max_s} - {min_s}) * ({unit})")
            }
        }
        "robust" => format!(
            "({val} - median({val}) OVER ({win})) / nullif(quantile_cont({val}, 0.75) OVER ({win}) - quantile_cont({val}, 0.25) OVER ({win}), 0)"
        ),
        "log" => format!("CASE WHEN {val} > 0 THEN ln({val}) END"),
        "log1p" => format!("CASE WHEN {val} > -1 THEN ln({val} + 1) END"),
        "log10" => format!("CASE WHEN {val} > 0 THEN log10({val}) END"),
        _ => format!(
            "({val} - avg({val}) OVER ({win})) / nullif(stddev_samp({val}) OVER ({win}), 0)"
        ),
    };
    write_replace_or_add_column(
        &table,
        &from,
        &col,
        &expr,
        recording.arguments.get("into"),
        "__arc_scaled",
    )
}

/// The `parameters` schema of [`MAP_SCHEMA`].
fn map_schema_parameters() -> serde_json::Value {
    serde_json::json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "mapping": {
                "type": "array",
                "minItems": 1,
                "description": "Ordered list of target columns to produce. Each entry names `to`, \
                    an optional source column `from`, an optional DuckDB `type` to cast to, and \
                    an optional SQL `default` expression.",
                "items": {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["to"],
                    "properties": {
                        "to": {
                            "type": "string",
                            "description": "Target column name in the output table.",
                            "x-kind": "column",
                            "x-new": true,
                        },
                        "from": {
                            "type": "string",
                            "description": "Optional source column name in `table`; omit to fill \
                                from `default` or NULL.",
                            "x-kind": "column",
                            "x-of": ["table"],
                        },
                        "type": {
                            "type": "string",
                            "description": "Optional DuckDB type to cast the column to (`VARCHAR`, \
                                `INTEGER`, `DECIMAL(10, 2)`).",
                            "x-kind": "type",
                        },
                        "default": {
                            "type": "string",
                            "description": "Optional SQL expression used when `from` is NULL or \
                                omitted.",
                            "x-kind": "expression",
                        }
                    }
                }
            },
            "try_cast": {
                "type": "boolean",
                "default": false,
                "description": "Whether casts use `TRY_CAST` (`true`, turning unparseable values \
                    into NULL or `default`) or `CAST` (`false`, the default, failing the run).",
            },
            "keep_unmapped": {
                "type": "boolean",
                "default": false,
                "description": "Whether to append unmapped columns from `table` after the mapped \
                    schema (`true`) or keep only the declared `mapping` columns (`false`, default).",
            }
        },
        "required": ["mapping"],
    })
}

/// Refuse duplicate target names in `mapping` of [`MAP_SCHEMA`].
fn map_schema_checks(arguments: &serde_json::Map<String, serde_json::Value>) -> Result<()> {
    let mut seen = std::collections::HashSet::new();
    for entry in arguments
        .get("mapping")
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(serde_json::Value::as_object)
    {
        if let Some(to) = entry.get("to").and_then(serde_json::Value::as_str)
            && !seen.insert(to.to_lowercase())
        {
            return Err(refused(format!(
                "the target column `{to}` appears twice in `mapping` of `{MAP_SCHEMA}`, in any \
                 case, as DuckDB folds a name; name each output column once"
            )));
        }
    }
    Ok(())
}

/// The SQL step of [`MAP_SCHEMA`].
fn map_schema_sql(recording: &Recording) -> String {
    let table = quote_ident(recording.name);
    let from = from_ident(recording.on);
    let try_cast = recording
        .arguments
        .get("try_cast")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    let keep_unmapped = recording
        .arguments
        .get("keep_unmapped")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    let cast_kw = if try_cast { "TRY_CAST" } else { "CAST" };

    let mut select_items = Vec::new();
    let mut renames = Vec::new();
    let mut seen_from = std::collections::HashSet::new();
    let mut excluded_from = Vec::new();

    for (idx, entry) in recording
        .arguments
        .get("mapping")
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(serde_json::Value::as_object)
        .enumerate()
    {
        let to = column_ident(
            entry
                .get("to")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default(),
        );
        let src_raw = entry.get("from").and_then(serde_json::Value::as_str);
        let ty = entry.get("type").and_then(serde_json::Value::as_str);
        let default = entry.get("default").and_then(serde_json::Value::as_str);

        if let Some(src) = src_raw
            && seen_from.insert(src.to_lowercase())
        {
            excluded_from.push(column_ident(src));
        }

        let expr = match (src_raw, ty, default) {
            (Some(src), Some(ty), Some(def)) => {
                let s = column_ident(src);
                format!("coalesce({cast_kw}({s} AS {ty}), CAST({def} AS {ty}))")
            }
            (Some(src), Some(ty), None) => format!("{cast_kw}({} AS {ty})", column_ident(src)),
            (Some(src), None, Some(def)) => format!("coalesce({}, {def})", column_ident(src)),
            (Some(src), None, None) => column_ident(src),
            (None, Some(ty), Some(def)) => format!("{cast_kw}({def} AS {ty})"),
            (None, Some(ty), None) => format!("CAST(NULL AS {ty})"),
            (None, None, Some(def)) => def.to_string(),
            (None, None, None) => "NULL".to_string(),
        };
        if keep_unmapped {
            let tmp = format!("__arc_map_{idx}");
            select_items.push(format!("{expr} AS {tmp}"));
            renames.push(format!(
                "ALTER TABLE {table} RENAME COLUMN {tmp} TO {to};\n"
            ));
        } else {
            select_items.push(format!("{expr} AS {to}"));
        }
    }

    if keep_unmapped {
        if excluded_from.is_empty() {
            select_items.push("*".to_string());
        } else {
            select_items.push(format!("* EXCLUDE ({})", excluded_from.join(", ")));
        }
        format!(
            "BEGIN TRANSACTION;\nCREATE OR REPLACE TABLE {table} AS\nSELECT {}\nFROM {from};\n{}COMMIT;\n",
            select_items.join(", "),
            renames.concat(),
        )
    } else {
        format!(
            "CREATE OR REPLACE TABLE {table} AS\nSELECT {}\nFROM {from};\n",
            select_items.join(", "),
        )
    }
}

/// The clustering methods [`CLUSTER_VALUES`] supports, in schema order.
const CLUSTER_METHODS: [&str; 3] = ["fingerprint", "soundex", "levenshtein"];

/// The output modes [`CLUSTER_VALUES`] supports, in schema order.
const CLUSTER_OUTPUTS: [&str; 2] = ["merge", "key"];

/// The `parameters` schema of [`CLUSTER_VALUES`].
fn cluster_values_parameters() -> serde_json::Value {
    serde_json::json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "column": {
                "type": "string",
                "description": "The text column whose near-duplicate values are clustered.",
                "x-kind": "column",
                "x-of": ["table"],
            },
            "method": {
                "type": "string",
                "enum": CLUSTER_METHODS,
                "default": CLUSTER_METHODS[0],
                "description": "How values are grouped: `fingerprint` (accent-stripped, \
                    lower-cased, sorted unique tokens), `soundex` (American Soundex phonetic \
                    key) or `levenshtein` (transitive edit-distance clusters).",
            },
            "output": {
                "type": "string",
                "enum": CLUSTER_OUTPUTS,
                "default": CLUSTER_OUTPUTS[0],
                "description": "Whether to `merge` each cluster to its most common value \
                    (default, breaking ties lexicographically) or emit the clustering `key` \
                    (`fingerprint` and `soundex` only).",
            },
            "max_distance": {
                "type": "integer",
                "minimum": 1,
                "maximum": 5,
                "default": 1,
                "description": "Maximum Levenshtein edit distance linking two values in \
                    `levenshtein` mode (1 by default, at most 5).",
            },
            "into": {
                "type": "string",
                "description": "Optional name for a new column holding the merged values or \
                    clustering key; when omitted, `column` is replaced in place.",
                "x-kind": "column",
                "x-new": true,
            }
        },
        "required": ["column"],
    })
}

/// Validate method/output combinations for [`CLUSTER_VALUES`].
fn cluster_values_checks(arguments: &serde_json::Map<String, serde_json::Value>) -> Result<()> {
    let method = arguments
        .get("method")
        .and_then(serde_json::Value::as_str)
        .unwrap_or(CLUSTER_METHODS[0]);
    let output = arguments
        .get("output")
        .and_then(serde_json::Value::as_str)
        .unwrap_or(CLUSTER_OUTPUTS[0]);
    if method == "levenshtein" && output == "key" {
        return Err(refused(format!(
            "`output` `key` of `{CLUSTER_VALUES}` is only for `fingerprint` and `soundex`, not \
             `levenshtein`"
        )));
    }
    if arguments.contains_key("max_distance") && method != "levenshtein" {
        return Err(refused(format!(
            "`max_distance` of `{CLUSTER_VALUES}` is only for `levenshtein` mode, not `{method}`"
        )));
    }
    Ok(())
}

/// Shared American Soundex CTE chain for [`CLUSTER_VALUES`] (`key` and `merge`
/// modes), producing `__arc_keys(__arc_val, __arc_key)` for distinct non-null
/// values of `col` in `from`.
fn soundex_keys_cte(col: &str, from: &str) -> String {
    format!(
        "__arc_vals AS (\n\
           SELECT DISTINCT {col} AS __arc_val, \
                  regexp_replace(upper(strip_accents(CAST({col} AS VARCHAR))), '[^A-Z]', '', 'g') AS __arc_l\n\
           FROM {from}\n\
           WHERE {col} IS NOT NULL\n\
         ),\n\
         __arc_coded AS (\n\
           SELECT __arc_val, __arc_l, \
                  string_split(translate(__arc_l[1] || replace(replace(__arc_l[2:], 'H', ''), 'W', ''), \
                                         'BFPVCGJKQSXZDTLMNR', '111122222222334556'), '') AS __arc_chars\n\
           FROM __arc_vals\n\
           WHERE __arc_l <> ''\n\
         ),\n\
         __arc_deduped AS (\n\
           SELECT __arc_val, __arc_l, \
                  list_filter(__arc_chars, lambda c, i: i = 1 OR c <> __arc_chars[i - 1]) AS __arc_d\n\
           FROM __arc_coded\n\
         ),\n\
         __arc_keys AS (\n\
           SELECT __arc_val, \
                  __arc_l[1] || left(rpad(regexp_replace(array_to_string(__arc_d[2:], ''), '[^0-9]', '', 'g'), 3, '0'), 3) AS __arc_key\n\
           FROM __arc_deduped\n\
         )"
    )
}

/// The SQL step of [`CLUSTER_VALUES`].
fn cluster_values_sql(recording: &Recording) -> String {
    let table = quote_ident(recording.name);
    let from = from_ident(recording.on);
    let col = recording.column("column");
    let method = recording
        .arguments
        .get("method")
        .and_then(serde_json::Value::as_str)
        .unwrap_or(CLUSTER_METHODS[0]);
    let output = recording
        .arguments
        .get("output")
        .and_then(serde_json::Value::as_str)
        .unwrap_or(CLUSTER_OUTPUTS[0]);
    let into = recording
        .arguments
        .get("into")
        .and_then(serde_json::Value::as_str);

    let fp_of = |expr: &str| {
        format!(
            "array_to_string(list_sort(list_distinct(list_filter(\
                regexp_split_to_array(\
                    trim(regexp_replace(lower(strip_accents(CAST({expr} AS VARCHAR))), '[^\\p{{L}}\\p{{N}}\\s]', '', 'g')), \
                    '\\s+'\
                ), \
                lambda x: x <> ''\
             ))), ' ')"
        )
    };

    if method == "fingerprint" && output == "key" {
        let expr = format!(
            "CASE WHEN {col} IS NULL THEN NULL ELSE nullif({}, '') END",
            fp_of(&col)
        );
        return write_replace_or_add_column(
            &table,
            &from,
            &col,
            &expr,
            recording.arguments.get("into"),
            "__arc_clustered",
        );
    }

    let (with_prefix, cte_body, join_table, value_expr) = match (method, output) {
        ("fingerprint", _) => {
            let fp = fp_of(&col);
            let cte = format!(
                "__arc_keyed AS (\n\
                   SELECT __arc_val, __arc_key FROM (\n\
                     SELECT {col} AS __arc_val, {fp} AS __arc_key\n\
                     FROM {from}\n\
                     WHERE {col} IS NOT NULL\n\
                   ) WHERE __arc_key <> ''\n\
                 ),\n\
                 __arc_counts AS (\n\
                   SELECT __arc_key, __arc_val, count(*) AS __arc_n\n\
                   FROM __arc_keyed\n\
                   GROUP BY __arc_key, __arc_val\n\
                 ),\n\
                 __arc_canon AS (\n\
                   SELECT __arc_key, arg_min(__arc_val, (-__arc_n, __arc_val)) AS __arc_canonical\n\
                   FROM __arc_counts\n\
                   GROUP BY __arc_key\n\
                 ),\n\
                 __arc_map AS (\n\
                   SELECT DISTINCT k.__arc_val, c.__arc_canonical\n\
                   FROM __arc_counts AS k\n\
                   JOIN __arc_canon AS c USING (__arc_key)\n\
                 )"
            );
            (
                "WITH",
                cte,
                "__arc_map",
                format!("coalesce(__arc_m.__arc_canonical, __arc_t.{col})"),
            )
        }
        ("soundex", "key") => {
            let cte = soundex_keys_cte(&col, &from);
            ("WITH", cte, "__arc_keys", "__arc_m.__arc_key".to_string())
        }
        ("soundex", _) => {
            let keys = soundex_keys_cte(&col, &from);
            let cte = format!(
                "{keys},\n\
                 __arc_counts AS (\n\
                   SELECT k.__arc_key, t.{col} AS __arc_val, count(*) AS __arc_n\n\
                   FROM {from} AS t\n\
                   JOIN __arc_keys AS k ON t.{col} = k.__arc_val\n\
                   GROUP BY k.__arc_key, t.{col}\n\
                 ),\n\
                 __arc_canon AS (\n\
                   SELECT __arc_key, arg_min(__arc_val, (-__arc_n, __arc_val)) AS __arc_canonical\n\
                   FROM __arc_counts\n\
                   GROUP BY __arc_key\n\
                 ),\n\
                 __arc_map AS (\n\
                   SELECT k.__arc_val, c.__arc_canonical\n\
                   FROM __arc_keys AS k\n\
                   JOIN __arc_canon AS c USING (__arc_key)\n\
                 )"
            );
            (
                "WITH",
                cte,
                "__arc_map",
                format!("coalesce(__arc_m.__arc_canonical, __arc_t.{col})"),
            )
        }
        _ => {
            let max_distance = recording
                .arguments
                .get("max_distance")
                .and_then(serde_json::Value::as_i64)
                .unwrap_or(1);
            let cte = format!(
                "__arc_counts AS (\n\
                   SELECT {col} AS __arc_val, count(*) AS __arc_n\n\
                   FROM {from}\n\
                   WHERE {col} IS NOT NULL\n\
                   GROUP BY {col}\n\
                 ),\n\
                 __arc_pairs AS (\n\
                   SELECT a.__arc_val AS __arc_a, b.__arc_val AS __arc_b\n\
                   FROM __arc_counts AS a\n\
                   JOIN __arc_counts AS b \
                     ON levenshtein(lower(CAST(a.__arc_val AS VARCHAR)), lower(CAST(b.__arc_val AS VARCHAR))) <= {max_distance}\n\
                 ),\n\
                 __arc_reach(__arc_val, __arc_root) AS (\n\
                   SELECT __arc_val, __arc_val FROM __arc_counts\n\
                   UNION\n\
                   SELECT p.__arc_b, r.__arc_root FROM __arc_reach AS r JOIN __arc_pairs AS p ON p.__arc_a = r.__arc_val\n\
                 ),\n\
                 __arc_clusters AS (\n\
                   SELECT __arc_val, min(__arc_root) AS __arc_cluster_id\n\
                   FROM __arc_reach\n\
                   GROUP BY __arc_val\n\
                 ),\n\
                 __arc_canon AS (\n\
                   SELECT cl.__arc_cluster_id, arg_min(c.__arc_val, (-c.__arc_n, c.__arc_val)) AS __arc_canonical\n\
                   FROM __arc_clusters AS cl\n\
                   JOIN __arc_counts AS c USING (__arc_val)\n\
                   GROUP BY cl.__arc_cluster_id\n\
                 ),\n\
                 __arc_map AS (\n\
                   SELECT cl.__arc_val, c.__arc_canonical\n\
                   FROM __arc_clusters AS cl\n\
                   JOIN __arc_canon AS c USING (__arc_cluster_id)\n\
                 )"
            );
            (
                "WITH RECURSIVE",
                cte,
                "__arc_map",
                format!("coalesce(__arc_m.__arc_canonical, __arc_t.{col})"),
            )
        }
    };

    match into {
        Some(target) => format!(
            "BEGIN TRANSACTION;\n\
             CREATE OR REPLACE TABLE {table} AS\n\
             {with_prefix}\n\
             {cte_body}\n\
             SELECT __arc_t.*, {value_expr} AS __arc_clustered\n\
             FROM {from} AS __arc_t\n\
             LEFT JOIN {join_table} AS __arc_m ON __arc_t.{col} = __arc_m.__arc_val;\n\
             ALTER TABLE {table} RENAME COLUMN __arc_clustered TO {};\n\
             COMMIT;\n",
            column_ident(target),
        ),
        None => format!(
            "CREATE OR REPLACE TABLE {table} AS\n\
             {with_prefix}\n\
             {cte_body}\n\
             SELECT __arc_t.* REPLACE ({value_expr} AS {col})\n\
             FROM {from} AS __arc_t\n\
             LEFT JOIN {join_table} AS __arc_m ON __arc_t.{col} = __arc_m.__arc_val;\n"
        ),
    }
}

/// The SQL step of [`READ_FILE`]: a table named for the step, made by every
/// row DuckDB reads from `path`, written as a single-quoted literal, a `'`
/// inside it doubled.
fn read_file_sql(recording: &Recording) -> String {
    format!(
        "CREATE OR REPLACE TABLE {} AS\nSELECT *\nFROM '{}';\n",
        quote_ident(recording.name),
        recording.text("path").replace('\'', "''"),
    )
}

/// What is said of a [`READ_FILE`] step once it is recorded: that its `path`
/// is read live, when it is a URL of any scheme but `file` (see
/// [`is_remote`](crate::asset_kind::is_remote)); or that it is outside the
/// Protocol's folder, when it is absolute, opens with `~` or `file://` in any
/// case, or leaves the folder through `..` once its components are
/// normalised. Nothing for a path inside the folder. Neither is a refusal.
///
/// The live note names the fetch operators this build holds that reach the
/// scheme: `http_fetch` for `http` and `https` in any case, and, in a build
/// with the `opendal` feature, `opendal_fetch` for `http`, `https` and `s3`,
/// lower case, as it compares them. An `s3` URL in a build without the feature
/// is told that a copy needs one with it; any other scheme, that no fetch arc
/// holds reaches it.
fn read_file_notes(arguments: &serde_json::Map<String, serde_json::Value>) -> Vec<String> {
    let path = arguments
        .get("path")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default();
    let scheme = path
        .split_once("://")
        .filter(|_| crate::asset_kind::is_remote(path))
        .map(|(scheme, _)| scheme);
    if let Some(scheme) = scheme.filter(|scheme| !scheme.eq_ignore_ascii_case("file")) {
        let opendal = cfg!(feature = "opendal");
        let mut fetches = Vec::new();
        if ["http", "https"]
            .iter()
            .any(|http| scheme.eq_ignore_ascii_case(http))
        {
            fetches.push("`http_fetch`");
        }
        if opendal && ["http", "https", "s3"].contains(&scheme) {
            fetches.push("`opendal_fetch`");
        }
        let snapshot = if !fetches.is_empty() {
            format!(
                "for a snapshot, fetch it with {} and read the file the fetch writes",
                fetches.join(" or ")
            )
        } else if scheme == "s3" {
            "for a snapshot, a copy needs a build of arc with the `opendal` feature, whose \
             `opendal_fetch` fetches it"
                .to_string()
        } else {
            "no fetch arc holds reaches its scheme, so there is no snapshot to read instead"
                .to_string()
        };
        return vec![format!(
            "`{path}` is read live at each run and no copy is kept; {snapshot}."
        )];
    }
    if scheme.is_some() || path.starts_with('~') || leaves_the_folder(path) {
        return vec![format!(
            "`{path}` is outside the Protocol's folder, so the step works on this machine only."
        )];
    }
    Vec::new()
}

/// Whether the relative or absolute `path` reaches outside the folder it is
/// read from: it has a root, or a `..` climbs above where its components
/// started once each `.` is dropped and each `..` takes back the name before
/// it.
pub(crate) fn leaves_the_folder(path: &str) -> bool {
    use std::path::Component;
    let mut depth = 0usize;
    for component in Path::new(path).components() {
        match component {
            Component::Prefix(_) | Component::RootDir => return true,
            Component::CurDir => {}
            Component::ParentDir => match depth.checked_sub(1) {
                Some(up) => depth = up,
                None => return true,
            },
            Component::Normal(_) => depth += 1,
        }
    }
    false
}

/// `name` as a double-quoted SQL identifier, a `"` inside it doubled. The step's
/// own name is always quoted, so a name arc admits that would otherwise read as
/// SQL — [`valid_step_name`] admits a `"` — cannot break out of the statement.
fn quote_ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

/// A table name for the `FROM` clause, written as it is read. A name of only
/// ASCII letters, digits and underscores that does not open with a digit, and
/// that DuckDB reads bare as the table of that name, is written bare — a plain
/// `orders` unchanged, folded by DuckDB as it always was, so `FROM orders` reads
/// the same, and brightfield's `to_pushdown_sql` writes the same line for it.
/// Any other name is quoted through [`quote_ident`]: one a step could only have
/// made under quotes, holding a space, a `"` or a `;`, so a table the protocol
/// makes cannot break out of the `FROM` into SQL of its own, the same class as
/// the condition's terminator; and one DuckDB does not read bare as a table, a
/// reserved word such as `order`, which a step made under quotes and which
/// `FROM order` would not parse.
///
/// DuckDB is asked, on the thread's [`with_reader`] database, rather than given a
/// list of the words: a list copied into the source would stay as it was when
/// DuckDB's own grows. A database that cannot be opened gives the quoted name,
/// which DuckDB reads as the table whatever the name.
fn from_ident(name: &str) -> String {
    with_reader(name, from_ident_on)
}

/// [`from_ident`] on a database already open, for a caller that writes more than
/// one table in a row.
fn from_ident_on(con: &duckdb::Connection, name: &str) -> String {
    if is_plain(name) && reads_bare_as_table(con, name) {
        name.to_string()
    } else {
        quote_ident(name)
    }
}

/// Whether DuckDB, asked on `con`, reads `FROM <name>` as a read of the table
/// called `name`: it parses, and its tree names a base table of that name. A
/// reserved word gives a parser error in place of a tree, and a word DuckDB
/// parses as anything else gives a tree that names no such table.
fn reads_bare_as_table(con: &duckdb::Connection, name: &str) -> bool {
    tree(con, &format!("SELECT * FROM {name}")).is_some_and(|tree| {
        let from = &tree["statements"][0]["node"]["from_table"];
        from["type"] == "BASE_TABLE" && from["table_name"] == name
    })
}

/// A column name, written as it is read: the rule [`from_ident`] applies to a
/// table, applied to a column. A name of only ASCII letters, digits and
/// underscores that does not open with a digit, and that DuckDB reads bare as the
/// column of that name, is written bare, so `amount` stays `amount`. Any other
/// name is quoted through [`quote_ident`]: one holding a space, a `"` or a `)`,
/// so it cannot break out of the clause it is written into, and a reserved word
/// such as `order`, which DuckDB does not read bare as a column.
///
/// DuckDB is asked, on the thread's [`with_reader`] database, as [`from_ident`]
/// asks it. A database that cannot be opened gives the quoted name, which DuckDB
/// reads as the column whatever the name.
fn column_ident(name: &str) -> String {
    with_reader(name, |con, name| {
        if is_plain(name) && reads_bare_as_column(con, name) {
            name.to_string()
        } else {
            quote_ident(name)
        }
    })
}

/// `write` of `name`, asked on an in-memory DuckDB database opened once for the
/// thread, which [`from_ident`] and [`column_ident`] both ask whether a name reads
/// bare; or `name` through [`quote_ident`] when the database cannot be opened.
///
/// The connection is never dropped: a thread's storage is torn down after DuckDB 2.0's own
/// per-thread state, and closing a database then crashes the process. It is one small
/// in-memory database for each thread that asks, kept until the process ends.
fn with_reader(name: &str, write: impl FnOnce(&duckdb::Connection, &str) -> String) -> String {
    on_reader(|con| write(con, name)).unwrap_or_else(|| quote_ident(name))
}

/// `ask` of the in-memory DuckDB database opened once for the thread, or `None`
/// when the database cannot be opened. [`with_reader`] asks it of a name, and
/// [`probe_items`] of a probe.
fn on_reader<T>(ask: impl FnOnce(&duckdb::Connection) -> T) -> Option<T> {
    thread_local! {
        static READER: Option<std::mem::ManuallyDrop<duckdb::Connection>> =
            crate::scratch_duckdb::open_in_memory().ok().map(std::mem::ManuallyDrop::new);
    }
    READER.with(|con| con.as_ref().map(|con| ask(con)))
}

/// Whether `name` is of only ASCII letters, digits and underscores, and does not
/// open with a digit: the names [`from_ident`] and [`column_ident`] ask DuckDB
/// whether to write bare.
fn is_plain(name: &str) -> bool {
    !name.is_empty()
        && !name.as_bytes()[0].is_ascii_digit()
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

/// Whether DuckDB, asked on `con`, reads `SELECT <name>` as a select of the
/// column called `name` and of nothing else: it parses, and its tree's select
/// list is one column reference whose one name is `name`. A reserved word gives
/// a parser error in place of a tree, and a word DuckDB parses as anything else —
/// a constant, a function of no arguments — gives a tree that holds no such
/// reference.
fn reads_bare_as_column(con: &duckdb::Connection, name: &str) -> bool {
    tree(con, &format!("SELECT {name}")).is_some_and(|tree| {
        let list = &tree["statements"][0]["node"]["select_list"];
        list.as_array().is_some_and(|items| {
            items.len() == 1
                && items[0]["class"] == "COLUMN_REF"
                && items[0]["column_names"] == serde_json::json!([name])
        })
    })
}

/// Every operation arc holds, in catalogue order.
pub(crate) fn operations() -> &'static [Operation] {
    CATALOGUE
}

/// The operation called `long_name`, or `None` when arc holds none by that name.
/// The match is exact: a long name is an identity, not a search term.
pub(crate) fn operation(long_name: &str) -> Option<&'static Operation> {
    CATALOGUE.iter().find(|op| op.long_name == long_name)
}

/// `arguments` as the command line gives them, each a string, with each value
/// the `parameters` of the operation `long_name` type `integer` turned into that
/// integer where it reads as one, `"2"` as `2` and `"-1"` as `-1`. Any other
/// value is left as given: a string that does not read as an integer, `"ten"`,
/// stays a string for [`Operation::admit`] to refuse as the wrong type, naming
/// the argument, and a `minimum` or a `maximum` is admit's to hold, not this. A
/// whole number written in digits alone that is too large for an `i64` is turned
/// into the number it is, a `u64` or a float, so that admit refuses it as beyond
/// the `maximum` rather than as a string. A value of type `array` whose items
/// are strings is split on each `,` into that list, each item trimmed, so
/// `using=a, b` gives `["a", "b"]`; an empty item, `a,,b`, is kept for admit to
/// refuse. Such a value that opens with `[`, after any leading whitespace, is
/// read instead as a JSON list, each item as written, so
/// `using=["north, south", "region"]` gives an item holding a comma; one that
/// does not read as a JSON list is refused, naming the argument, rather than
/// split, since a name opening with `[` is given as a JSON list too,
/// `using=["[units]"]`. A JSON list's items are not checked
/// here: an item that is not a string is admit's to refuse. An operation arc
/// does not hold leaves the arguments as given, for [`record_operation`] to
/// refuse. `arc mcp` passes JSON, whose integers and lists are already
/// integers and lists, and does not call this.
pub(crate) fn typed_arguments(
    long_name: &str,
    arguments: serde_json::Map<String, serde_json::Value>,
) -> Result<serde_json::Map<String, serde_json::Value>> {
    let Some(op) = operation(long_name) else {
        return Ok(arguments);
    };
    let schema = (op.parameters)();
    arguments
        .into_iter()
        .map(|(key, value)| {
            let property = &schema["properties"][key.as_str()];
            let typed = match value.as_str() {
                Some(text) if property["type"] == "integer" => whole_number(text),
                Some(text) if property["type"] == "number" => decimal_number(text),
                Some(text) if property["type"] == "boolean" => boolean_value(text),
                Some(text)
                    if property["type"] == "array" && property["items"]["type"] == "string" =>
                {
                    Some(list_of_strings(long_name, &key, text)?)
                }
                Some(text)
                    if property["type"] == "array" && property["items"]["type"] == "integer" =>
                {
                    Some(list_of_integers(long_name, &key, text)?)
                }
                Some(text)
                    if property["type"] == "array" && property["items"]["type"] == "object" =>
                {
                    Some(list_of_objects(long_name, &key, text)?)
                }
                _ => None,
            };
            Ok((key, typed.unwrap_or(value)))
        })
        .collect()
}

/// The command line's `text` for the list argument `key` of `long_name`, as
/// [`typed_arguments`] reads it: a JSON list when it opens with `[` after any
/// leading whitespace, as `using= ["a, b"]` does, refused when it does not read
/// as one, and otherwise split on each `,`, each item trimmed.
fn list_of_strings(long_name: &str, key: &str, text: &str) -> Result<serde_json::Value> {
    if !text.trim_start().starts_with('[') {
        return Ok(text.split(',').map(str::trim).collect::<Vec<_>>().into());
    }
    match serde_json::from_str::<serde_json::Value>(text) {
        Ok(list @ serde_json::Value::Array(_)) => Ok(list),
        _ => Err(refused(format!(
            "the argument `{key}` of `{long_name}` opens with `[` but is not a JSON list: \
             give its items comma-separated, or as a JSON list of strings such as \
             `{key}=[\"a, b\", \"c\"]`, which also gives an item opening with `[`"
        ))),
    }
}

/// The command line's `text` for the integer list argument `key` of
/// `long_name`: a JSON list when it opens with `[` after any leading
/// whitespace, refused when it does not read as one, and otherwise split on
/// each `,` with each trimmed item turned into a whole number where it reads as
/// one (leaving non-numbers as strings for [`Operation::admit_items`] to
/// refuse).
fn list_of_integers(long_name: &str, key: &str, text: &str) -> Result<serde_json::Value> {
    if text.trim_start().starts_with('[') {
        return match serde_json::from_str::<serde_json::Value>(text) {
            Ok(list @ serde_json::Value::Array(_)) => Ok(list),
            _ => Err(refused(format!(
                "the argument `{key}` of `{long_name}` opens with `[` but is not a JSON list: \
                 give its items comma-separated, or as a JSON list of integers such as \
                 `{key}=[4, 2, 2]`"
            ))),
        };
    }
    let items: Vec<serde_json::Value> = text
        .split(',')
        .map(str::trim)
        .map(|item| whole_number(item).unwrap_or_else(|| serde_json::Value::from(item)))
        .collect();
    Ok(serde_json::Value::Array(items))
}

/// The command line's `text` for an array-of-objects argument `key` of
/// `long_name`: parsed as a JSON list, refused when it does not read as one.
fn list_of_objects(long_name: &str, key: &str, text: &str) -> Result<serde_json::Value> {
    match serde_json::from_str::<serde_json::Value>(text) {
        Ok(list @ serde_json::Value::Array(_)) => Ok(list),
        _ => Err(refused(format!(
            "the argument `{key}` of `{long_name}` is a JSON list of objects, such as \
             `{key}=[{{\"to\":\"id\",\"from\":\"order_id\"}}]`"
        ))),
    }
}

/// `text` as a JSON boolean when it is `"true"` or `"false"`, else `None` so
/// [`Operation::admit`] refuses anything else as not a boolean.
fn boolean_value(text: &str) -> Option<serde_json::Value> {
    match text {
        "true" => Some(serde_json::Value::Bool(true)),
        "false" => Some(serde_json::Value::Bool(false)),
        _ => None,
    }
}

/// The `--read ROLE=TABLE` pairs the command line gives, in the order given, as
/// the `reads` of a request for the operation `long_name`, through
/// [`Operation::typed_reads`]. An operation arc does not hold reads no list
/// role, so each role given once is a name and one given twice a list, for
/// [`record_operation`] to refuse the operation. `arc mcp` passes JSON, whose
/// lists are already lists, and does not call this.
pub(crate) fn typed_reads(
    long_name: &str,
    pairs: &[(String, String)],
) -> serde_json::Map<String, serde_json::Value> {
    match operation(long_name) {
        Some(op) => op.typed_reads(pairs),
        None => reads_from_pairs(pairs, |_| false),
    }
}

/// `pairs` as a `reads` map: the tables of each role for which `list` holds
/// as a list of them, in order, one as a list of one; any other role's one
/// table as its name, and two or more as a list, which
/// [`Operation::admit_reads`] then refuses as a list for a single role, naming
/// it, rather than one table silently winning.
fn reads_from_pairs(
    pairs: &[(String, String)],
    list: impl Fn(&str) -> bool,
) -> serde_json::Map<String, serde_json::Value> {
    let mut reads = serde_json::Map::new();
    for (role, table) in pairs {
        match reads.get_mut(role) {
            None if list(role) => {
                reads.insert(role.clone(), serde_json::json!([table]));
            }
            None => {
                reads.insert(role.clone(), table.as_str().into());
            }
            Some(serde_json::Value::Array(tables)) => tables.push(table.as_str().into()),
            Some(one) => *one = serde_json::json!([one.take(), table]),
        }
    }
    reads
}

/// `text` as the JSON number it writes, when it reads as a finite number
/// (whole, decimal or scientific notation) with no surrounding whitespace.
/// Whole numbers keep their integer representation through [`whole_number`];
/// non-finite spellings (`"NaN"`, `"inf"`, `"infinity"`) return `None` so
/// [`Operation::admit`] refuses them as not a number. A numeric spelling that
/// overflows `f64` stands in as `+/-f64::MAX` so admit refuses it against its
/// bound.
fn decimal_number(text: &str) -> Option<serde_json::Value> {
    if text.is_empty() || text != text.trim() {
        return None;
    }
    if let Some(whole) = whole_number(text) {
        return Some(whole);
    }
    let body = text.strip_prefix(['+', '-']).unwrap_or(text);
    // Reject Rust float spellings like "inf", "infinity", "NaN": a number must
    // open with a digit or a decimal point followed by a digit.
    let opens_numeric = body.as_bytes().first().is_some_and(u8::is_ascii_digit)
        || (body.starts_with('.') && body.as_bytes().get(1).is_some_and(u8::is_ascii_digit));
    if !opens_numeric {
        return None;
    }
    let number = text.parse::<f64>().ok()?;
    let finite = if number.is_finite() {
        number
    } else {
        f64::MAX.copysign(number)
    };
    serde_json::Number::from_f64(finite).map(serde_json::Value::Number)
}

/// `text` as the JSON number it writes, when it reads as a whole number: an
/// `i64` where it fits, as `"+2"` and `"-1"` do; otherwise, where it is digits
/// alone after an optional sign, a `u64` where that fits and a float beyond it,
/// the largest finite float where the digits overflow even that. `None` for any
/// other text, `"ten"`, `" 2"` or `"1e3"`.
fn whole_number(text: &str) -> Option<serde_json::Value> {
    if let Ok(integer) = text.parse::<i64>() {
        return Some(integer.into());
    }
    let digits = text.strip_prefix(['+', '-']).unwrap_or(text);
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let integer = match text.parse::<u64>() {
        Ok(integer) => return Some(integer.into()),
        Err(_) => text.parse::<f64>().ok()?,
    };
    // Past about 309 digits the float is infinite, which JSON cannot hold; the
    // largest finite float of the same sign stands in, still beyond any bound.
    let finite = if integer.is_finite() {
        integer
    } else {
        f64::MAX.copysign(integer)
    };
    serde_json::Number::from_f64(finite).map(serde_json::Value::Number)
}

impl Operation {
    /// The `--read ROLE=TABLE` pairs as this operation's `reads`, a list role's
    /// as a list and any other's as a name: see [`reads_from_pairs`].
    fn typed_reads(
        &self,
        pairs: &[(String, String)],
    ) -> serde_json::Map<String, serde_json::Value> {
        reads_from_pairs(pairs, |name| {
            self.reads.iter().any(|role| role.name == name && role.list)
        })
    }

    /// The listing entry: the long name, the one line saying what it does, its
    /// stage, and what the operation catalogue calls it — its title, its
    /// sentence and the words other tools use for it.
    pub(crate) fn listing(&self) -> serde_json::Value {
        let mut entry = serde_json::json!({
            "long_name": self.long_name,
            "summary": self.summary,
        });
        self.add_words(&mut entry);
        entry
    }

    /// The full description: the listing entry, what the operation reads and
    /// writes, and a `parameters` JSON Schema of what it takes.
    pub(crate) fn description(&self) -> serde_json::Value {
        let mut entry = description(
            self.long_name,
            self.summary,
            self.reads,
            self.writes,
            (self.parameters)(),
        );
        self.add_words(&mut entry);
        entry
    }

    /// Put the operation's stage and the catalogue's words for it into
    /// `entry`. Every operation has words: `words`' tests hold the embedded
    /// catalogue to one entry per operation, so an operation without one fails
    /// the build's tests, not a user's command.
    fn add_words(&self, entry: &mut serde_json::Value) {
        let words = crate::words::of(self.long_name)
            .unwrap_or_else(|| panic!("operations.json has no entry for {}", self.long_name));
        entry["stage"] = self.stage.name().into();
        for (key, value) in words.fields() {
            entry[key] = value;
        }
    }
}

impl Role {
    /// The entry as a description prints it; `of` and `min_items` only where
    /// they are set.
    fn entry(&self) -> serde_json::Value {
        let mut entry = serde_json::json!({
            "name": self.name,
            "kind": self.kind,
            "list": self.list,
            "required": self.required,
            "description": self.description,
        });
        if let Some(of) = self.of {
            entry["of"] = of.into();
        }
        if let Some(min_items) = self.min_items {
            entry["min_items"] = min_items.into();
        }
        entry
    }
}

/// A description in the one shape an operation and an operator share: the
/// name, one sentence saying what it does, what its step reads and writes by
/// role, and a `parameters` JSON Schema of what it takes besides.
pub(crate) fn description(
    long_name: &str,
    summary: &str,
    reads: &[Role],
    writes: &[Role],
    parameters: serde_json::Value,
) -> serde_json::Value {
    serde_json::json!({
        "long_name": long_name,
        "summary": summary,
        "reads": reads.iter().map(Role::entry).collect::<Vec<_>>(),
        "writes": writes.iter().map(Role::entry).collect::<Vec<_>>(),
        "parameters": parameters,
    })
}

/// The description of the operation or the operator called `name`, or `None`
/// when this build holds neither. The one lookup `arc operation describe` and
/// `arc mcp`'s `operation_describe` both make, so the two ways of asking cannot
/// differ: the operation catalogue first, then the operator catalog.
pub(crate) fn describe(name: &str) -> Option<serde_json::Value> {
    operation(name)
        .map(Operation::description)
        .or_else(|| crate::operator::description(name))
}

// ------------------------------------------------ recognising a SQL statement

/// What `sql`, one SQL statement, is read as: the operation arc holds that it
/// is, as `operation`, `on`, `reads` and `arguments` — the long name, the table
/// the operation is applied to, the tables it reads in its other roles and its
/// arguments, the keys `arc mcp`'s `operation_record` takes under those names —
/// or `operation` `null` when DuckDB parses the statement and arc reads it as
/// none. `reads` is left out when the operation reads no table beside `on`, as
/// each that reads one table does, so their answers hold the three keys alone;
/// `operation_record` takes the answer as given either way. `arc sql recognise`
/// and `arc mcp`'s `sql_recognise` both answer from here, so the two cannot
/// differ. Each operation in the catalogue says how a statement is read as it.
///
/// The reading is DuckDB's own parse, asked of the DuckDB library arc is linked
/// with, so no `duckdb` executable is needed; it binds and runs nothing, and
/// writes no file — see [`Statement`].
///
/// Refused: text DuckDB cannot parse as a statement, an empty text and a comment
/// alone among it, and text DuckDB splits into more than one statement, each
/// counted by [`duckdb_statement_count`]; and, from [`Statement::parse`], a
/// DuckDB library that gives no tree.
pub(crate) fn recognise(sql: &str) -> Result<serde_json::Value> {
    Ok(match read_as_operation(sql)? {
        Some((operation, (on, reads, arguments))) => {
            let mut answer = serde_json::json!({
                "operation": operation,
                "on": on,
                "arguments": arguments,
            });
            if !reads.is_empty() {
                answer["reads"] = reads.into();
            }
            answer
        }
        None => serde_json::json!({ "operation": null }),
    })
}

/// The operation `sql` is read as, by its long name, with the [`Reading`] —
/// the table, the other reads and the arguments — or `None` when it is read as
/// none. The one reading [`recognise`] answers from and [`record_sql`] records
/// on, refused as [`recognise`] describes.
fn read_as_operation(sql: &str) -> Result<Option<(&'static str, Reading)>> {
    match duckdb_statement_count(sql) {
        1 => {}
        0 => {
            return Err(refused(
                "DuckDB cannot parse the text as a SQL statement, so arc cannot read it as one"
                    .to_string(),
            ));
        }
        count => {
            return Err(refused(format!(
                "the text holds more than one statement: DuckDB splits it into {count}, and \
                 arc reads one statement at a time"
            )));
        }
    }
    let statement = Statement::parse(sql)?;
    for op in CATALOGUE {
        let Some(recognised) = op.recognised else {
            continue;
        };
        if let Some(reading) = recognised(&statement) {
            return Ok(Some((op.long_name, reading)));
        }
    }
    Ok(None)
}

/// One SQL statement as typed and DuckDB's tree of it, with the connection the
/// tree was asked on, so that a reader can ask for the tree of another text and
/// compare the two.
///
/// A tree is `json_serialize_sql`'s, asked of the DuckDB library arc is linked
/// with on a fresh in-memory database, which parses the text and binds and runs
/// none of it. A `SELECT` gives its node. A statement DuckDB parses and does not
/// serialize — each that is not a `SELECT` — gives an error in its place, and so
/// does text it cannot parse; a tree with no node is read as no operation, so
/// a reader needs no arm for either.
struct Statement {
    /// The statement as typed.
    text: String,
    /// DuckDB's tree of `text`.
    tree: serde_json::Value,
    /// `tree` with no locations ([`unlocated`]): what [`Statement::reads_as`] compares.
    shape: serde_json::Value,
    /// The in-memory database `tree` was asked on.
    con: duckdb::Connection,
}

impl Statement {
    /// `text` and DuckDB's tree of it. Refused when the library gives no tree,
    /// as one with no `json_serialize_sql` does: reading no tree as no operation
    /// would read each filter as a statement arc holds none of.
    fn parse(text: &str) -> Result<Statement> {
        let refused_by = |reason: String| {
            Error::Io(std::io::Error::other(format!(
                "the DuckDB library arc is linked with {reason}, so arc cannot read the statement"
            )))
        };
        let con = crate::scratch_duckdb::open_in_memory()
            .map_err(|e| refused_by(format!("opened no in-memory database ({e})")))?;
        let Some(tree) = tree(&con, text) else {
            return Err(refused_by(
                "gave no tree from `json_serialize_sql`".to_string(),
            ));
        };
        Ok(Statement {
            text: text.to_string(),
            shape: unlocated(&tree),
            tree,
            con,
        })
    }

    /// Whether DuckDB reads `text` as this statement: whether its tree equals
    /// this one with each node's location left out ([`unlocated`]), since a
    /// location says where a node is written and not what it is. A text DuckDB cannot
    /// parse, or does not serialize, gives an error in place of a tree, which
    /// is not this statement's.
    fn reads_as(&self, text: &str) -> bool {
        tree(&self.con, text).is_some_and(|tree| unlocated(&tree) == self.shape)
    }
}

/// DuckDB's tree of `text`, from `json_serialize_sql` on `con`, or `None` when
/// the query fails or answers something other than JSON. The function takes a
/// `VARCHAR` and refuses a parameter of no type, and answers DuckDB's `JSON`
/// type, so each side is cast.
fn tree(con: &duckdb::Connection, text: &str) -> Option<serde_json::Value> {
    let query = "SELECT json_serialize_sql(?::VARCHAR)::VARCHAR";
    con.query_row(query, [text], |row| row.get::<_, String>(0))
        .ok()
        .and_then(|tree| serde_json::from_str(&tree).ok())
}

/// `tree` with each `query_location` and `query_location_length` key left out, at
/// every depth: DuckDB 2.0 gives a node the length of its text as well as where it
/// starts, and `"order"` is longer than `order`, or `*` than nothing.
fn unlocated(tree: &serde_json::Value) -> serde_json::Value {
    match tree {
        serde_json::Value::Object(node) => node
            .iter()
            .filter(|(key, _)| !matches!(key.as_str(), "query_location" | "query_location_length"))
            .map(|(key, value)| (key.clone(), unlocated(value)))
            .collect(),
        serde_json::Value::Array(items) => items.iter().map(unlocated).collect(),
        other => other.clone(),
    }
}

// ------------------------------------------------- recording an operation

/// An operation asked for as a step: what [`operation_model`] writes the model
/// of, and what `arc operation record` and `arc mcp`'s `operation_record` record.
/// The command line and `arc mcp` each build one from what they were given and
/// hand it over unchanged. Its fields are the keys `operation_record` takes, as
/// JSON: an argument `arc operation describe` types `integer` is a JSON integer
/// here, and a list role's tables are a JSON list.
#[derive(Debug, Clone, Copy)]
pub struct OperationRequest<'a> {
    /// The operation's long name, as `arc operation list` lists it.
    pub long_name: &'a str,
    /// The table the operation is applied to: shorthand for the role `table`
    /// in `reads`, so it is given there or here, not both. `None` when `reads`
    /// names it, or the operation reads no table.
    pub on: Option<&'a str>,
    /// Each table the operation reads, by the name of the role it plays, as
    /// `arc operation describe` lists them: a table name for a single role, a
    /// list of names for a list. Empty when `on` names the one table read.
    pub reads: &'a serde_json::Map<String, serde_json::Value>,
    /// The new step's name, which is also the name of the table it makes.
    pub name: &'a str,
    /// The operation's arguments.
    pub arguments: &'a serde_json::Map<String, serde_json::Value>,
    /// The step's `description:`, or `None` for a step with none.
    pub description: Option<&'a str>,
}

/// What [`record_operation`] recorded.
#[derive(Debug)]
pub(crate) struct Recorded {
    /// The model's path, relative to the protocol's directory.
    pub(crate) model: PathBuf,
    /// What the operation says of the recording, a sentence each, for the
    /// caller to pass on: empty for an operation that says nothing.
    pub(crate) notes: Vec<String>,
}

/// Record the operation `request.long_name`, reading the tables `request.on`
/// and `request.reads` name, as a new step named `request.name` at the end of
/// the protocol at `dir`, with `request.description` as its `description:`
/// when one is given, and return the model's path relative to `dir`, with
/// what the operation says of the recording.
///
/// The operation's SQL is written from its catalogue entry, so a caller names no
/// operation and no argument of its own: the command line and `arc mcp` hand
/// over what they were given, and an operation added to the catalogue is
/// recorded through both with no edit to either. The model's first line is the
/// long name and every table read, in role order, a list's in the order given,
/// written as [`provenance`] writes it, and nothing else; its second line is
/// the [`OPERATION_RECORD`], the operation, the tables and the arguments as
/// JSON with its keys sorted, which [`read_step`] reads back. So the same
/// request writes the same bytes whoever sends it; a description is the
/// caller's own words, written on the step as given, so it too is the same
/// whoever sends it. The step is recorded through
/// [`record_sql_step_with_history`](crate::history::record_sql_step_with_history),
/// with the model's bytes given, so each recording is a version of the
/// protocol, and it runs nothing.
///
/// Refused, with the protocol's directory untouched: an operation arc does not
/// hold; arguments the operation's `parameters` do not admit, whether one is
/// missing, one is not taken or one is of the wrong type; an argument given
/// without the one it depends on; a number beyond its bounds; a condition or an
/// order DuckDB's own parser reads as more than one statement, or cannot parse at
/// all (see [`one_statement`]); a SQL fragment its probe refuses (see
/// [`probed`]); what the operation's own `checks` refuse, such as a dedupe's key
/// and order that do not read as one window; reads the operation does not admit
/// (see [`Operation::admit_reads`]), and what its own `reads_checks` refuse,
/// such as a join of a table to itself; a table, in any role, that no step of the
/// protocol makes; and a description that is empty or spans lines (see
/// [`record_step`]). Each refusal's message names what was wrong.
pub(crate) fn record_operation(
    dir: &Path,
    request: &OperationRequest,
    history: &crate::history::LocalHistory,
) -> Result<Recorded> {
    let Some(op) = operation(request.long_name) else {
        return Err(not_held(request.long_name));
    };
    op.record(dir, request, history)
}

/// The model of an operation's step, as [`operation_model`] gives it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OperationModel {
    /// The model's bytes, as `arc operation record` writes them under `models/`:
    /// the [`GENERATED_MARKER`] line, the operation's record line, then the
    /// operation's SQL.
    pub model: String,
    /// What the operation says of the step, a sentence each, as `arc operation
    /// record` says them: empty for an operation that says nothing.
    pub notes: Vec<String>,
}

/// **The model arc would write for `request`, writing nothing**: the bytes
/// `arc operation record` writes under `models/` for the same request in any
/// Protocol it records it in, with the notes it says. It reads no file, opens no
/// Protocol's database and runs none of the step's SQL; a SQL fragment is
/// parsed and probed on an empty in-memory DuckDB, as the record path does.
///
/// A tool that previews an operation while a person fills in its arguments asks
/// for the model here, runs it on its own connection, and records the step
/// through `arc operation record` once the person keeps it. The model does not
/// depend on the Protocol: arc writes the same bytes for a request whichever
/// folder it is recorded in, so what is previewed is what is recorded.
///
/// Refused as `arc operation record` refuses the request, with each message in
/// its words: an operation arc does not hold; arguments the operation does not
/// admit; reads it does not admit; a step name or a description the record
/// path refuses (see [`record_step`]). What depends on a Protocol is not
/// checked, since there is none: whether a step makes each table read, and
/// whether a step already has the name. `arc operation record` still refuses
/// those.
///
/// # Errors
///
/// The refusals above, each naming what was wrong.
pub fn operation_model(request: &OperationRequest) -> Result<OperationModel> {
    let Some(op) = operation(request.long_name) else {
        return Err(not_held(request.long_name));
    };
    let OperationRequest {
        long_name: _,
        on,
        reads,
        name,
        arguments,
        description,
    } = *request;
    let (_, model) = op.model(on, reads, name, arguments)?;
    valid_step_name(name)?;
    if let Some(description) = description {
        valid_description(description)?;
    }
    // The splice the record path makes, onto a Protocol of no steps, so a name
    // or a description that would not read back as itself is refused here too.
    let recorded = RecordedStep {
        name: name.to_string(),
        sql: String::new(),
        provenance: String::new(),
        description: description.map(str::to_string),
    };
    spliced(
        "name: model\nsteps: []\n",
        &recorded,
        &format!("models/01_{}.sql", filename_slug(name)),
    )?;
    let notes = op.notes.map(|notes| notes(arguments)).unwrap_or_default();
    Ok(OperationModel { model, notes })
}

/// The refusal of a request for an operation arc does not hold, naming those it
/// does.
fn not_held(long_name: &str) -> Error {
    let held: Vec<&str> = CATALOGUE.iter().map(|op| op.long_name).collect();
    refused(format!(
        "no operation called `{long_name}`; the operations arc holds are {}",
        held.join(", ")
    ))
}

/// A model's provenance, the text after its [`GENERATED_MARKER`]: `long_name`,
/// then ` on ` and every table `reads` holds, in role order, `, ` between them,
/// or `long_name` alone for an operation that reads no table. The roles are
/// left out, and the names are written as given, unquoted, so the line is for a
/// person reading the model and not a format a program reads back: a name
/// holding `, ` reads ambiguously in it. A program reads the
/// [`OPERATION_RECORD`] line under it instead, through [`read_step`];
/// [`sql_is_generated`] reads the marker alone.
fn provenance(long_name: &str, reads: &Reads) -> String {
    let tables: Vec<&str> = reads.tables().collect();
    if tables.is_empty() {
        long_name.to_string()
    } else {
        format!("{long_name} on {}", tables.join(", "))
    }
}

impl Operation {
    /// [`record_operation`] for this operation, held or not, refused as that
    /// describes: the arguments admitted, then the reads, then the operation's
    /// own `reads_checks` of them, then each table read found among those a
    /// step makes, before anything is written.
    fn record(
        &self,
        dir: &Path,
        request: &OperationRequest,
        history: &crate::history::LocalHistory,
    ) -> Result<Recorded> {
        let OperationRequest {
            long_name: _,
            on,
            reads,
            name,
            arguments,
            description,
        } = *request;
        let (reads, contents) = self.model(on, reads, name, arguments)?;
        for table in reads.tables() {
            made_by_a_step(dir, table)?;
        }

        let step = SqlStep {
            name,
            description,
            contents: &contents,
        };
        let (model, _) = crate::history::record_sql_step_with_history(dir, &step, history)?;
        let notes = self.notes.map(|notes| notes(arguments)).unwrap_or_default();
        Ok(Recorded { model, notes })
    }

    /// The tables a recording of this operation reads, admitted, and the bytes of
    /// its model: the [`GENERATED_MARKER`] line with the [`provenance`], the
    /// [`OPERATION_RECORD`] line, then the operation's SQL. Refused as
    /// [`record_operation`] describes for the arguments and the reads, and for a
    /// provenance that spans lines; it reads no protocol, so whether a step makes
    /// each table is the caller's to ask.
    fn model(
        &self,
        on: Option<&str>,
        reads: &serde_json::Map<String, serde_json::Value>,
        name: &str,
        arguments: &serde_json::Map<String, serde_json::Value>,
    ) -> Result<(Reads, String)> {
        self.admit(arguments)?;
        let reads = self.admit_reads(on, reads)?;
        if let Some(reads_checks) = self.reads_checks {
            reads_checks(&reads)?;
        }
        let provenance = provenance(self.long_name, &reads);
        one_line(&provenance)?;
        let sql = (self.sql)(&Recording {
            name,
            on: reads.one("table"),
            reads: &reads,
            arguments,
        });
        let record = self.record_of(&reads, arguments);
        let mut contents =
            format!("{GENERATED_MARKER} {provenance}\n{OPERATION_RECORD} {record}\n{sql}");
        if !contents.ends_with('\n') {
            contents.push('\n');
        }
        Ok((reads, contents))
    }

    /// The record of a recording, as its model's [`OPERATION_RECORD`] line holds
    /// it: one line of JSON, an object of `operation`, the long name; `on`, the
    /// table in the role `table`, absent for an operation that reads none;
    /// `reads`, each other role filled, a table name for a single role and a list
    /// for a list, absent when there is none; and `arguments`, as admitted. These
    /// are the keys `operation_record` takes and `sql_recognise` answers. Each
    /// object's keys are sorted, at every depth, so the same request writes the
    /// same bytes whichever order its keys were sent in.
    fn record_of(
        &self,
        reads: &Reads,
        arguments: &serde_json::Map<String, serde_json::Value>,
    ) -> String {
        let mut record = serde_json::Map::new();
        record.insert("operation".to_string(), self.long_name.into());
        let on = reads.one("table");
        if !on.is_empty() {
            record.insert("on".to_string(), on.into());
        }
        let mut others = serde_json::Map::new();
        for role in self
            .reads
            .iter()
            .filter(|role| role.kind == "table" && role.name != "table")
        {
            let tables = reads.list(role.name);
            if let Some(first) = tables.first() {
                let value = if role.list {
                    serde_json::Value::from(tables.to_vec())
                } else {
                    serde_json::Value::from(first.as_str())
                };
                others.insert(role.name.to_string(), value);
            }
        }
        if !others.is_empty() {
            record.insert("reads".to_string(), others.into());
        }
        record.insert("arguments".to_string(), arguments.clone().into());
        sorted(&record.into()).to_string()
    }
}

/// `value` with each object's keys in sorted order, at every depth. arc's JSON
/// keeps the order keys were inserted in, so a record written from it is sorted
/// here to be the same bytes whatever order a caller gave.
fn sorted(value: &serde_json::Value) -> serde_json::Value {
    match value {
        serde_json::Value::Object(object) => {
            let mut keys: Vec<&String> = object.keys().collect();
            keys.sort();
            keys.into_iter()
                .map(|key| (key.clone(), sorted(&object[key])))
                .collect::<serde_json::Map<_, _>>()
                .into()
        }
        serde_json::Value::Array(items) => items.iter().map(sorted).collect(),
        other => other.clone(),
    }
}

// ------------------------------------------------ reading a recorded step back

/// The opening of the second line of a model [`record_operation`] writes: the
/// operation the step was recorded as and what it was recorded with, as one
/// line of JSON after it, for a program to read back. The [`GENERATED_MARKER`]
/// line above it is for a person, and names the tables unquoted; this line is
/// the one a program reads, through [`read_step`].
pub(crate) const OPERATION_RECORD: &str = "-- operation:";

/// What the step `step_name` of the protocol at `dir` was recorded as: the
/// object `arc operation read` prints and `arc mcp`'s `operation_read` answers.
///
/// For a step whose model carries the [`OPERATION_RECORD`] line under the
/// [`GENERATED_MARKER`], the answer is `step`, `model` (its path as the
/// manifest cites it), then the record's `operation`, `on`, `reads` and
/// `arguments` as [`Operation::record_of`] writes them, and no other key of
/// the line, so it is what
/// `operation_record` takes to record the step again; and `as_recorded`, true
/// when the model holds, byte for byte, what this arc writes for that record
/// under the step's name. It is false when the model was edited by hand under
/// the header, when it was written by an arc whose SQL for the operation
/// differs, or when this arc holds no operation of the record's name or does
/// not admit its arguments; the record is answered either way, and whether to
/// show its values for a model that is not as recorded is the caller's call.
///
/// Any other step answers `step` and `operation` null: an `op:` or `command:`
/// step, a SQL step recorded from a statement arc read as no operation, a
/// hand-written model, a model an older arc recorded before it wrote the
/// record, and one [`amend_step_sql`] rewrote, which writes no record.
///
/// Opens no database and runs nothing. Refused: a protocol arc cannot load, no
/// step of that name, a model the manifest cites that is not there, and a
/// record line that is not a JSON object naming its operation.
pub(crate) fn read_step(dir: &Path, step_name: &str) -> Result<serde_json::Value> {
    let manifest = Manifest::load(dir)?;
    let Some(step) = manifest.steps.iter().find(|s| s.name == step_name) else {
        let names: Vec<&str> = manifest.steps.iter().map(|s| s.name.as_str()).collect();
        return Err(refused(format!(
            "no step named `{step_name}`; the protocol's steps are {}",
            names.join(", ")
        )));
    };
    let none = serde_json::json!({ "step": step_name, "operation": null });
    let Some(sql_rel) = step.sql.as_deref() else {
        return Ok(none);
    };
    let sql_abs = dir.join(sql_rel);
    let model = std::fs::read_to_string(&sql_abs).map_err(|_| Error::SqlFileNotFound {
        step: step_name.to_string(),
        path: sql_abs.clone(),
    })?;
    if !sql_is_generated(&model) {
        return Ok(none);
    }
    let Some(line) = model
        .lines()
        .nth(1)
        .and_then(|line| line.strip_prefix(OPERATION_RECORD))
    else {
        return Ok(none);
    };
    let unreadable = || {
        refused(format!(
            "the `{OPERATION_RECORD}` line of {} is not a JSON object naming its operation, \
             as arc writes it",
            sql_abs.display()
        ))
    };
    let Ok(serde_json::Value::Object(record)) = serde_json::from_str(line.trim()) else {
        return Err(unreadable());
    };
    let Some(long_name) = record.get("operation").and_then(|v| v.as_str()) else {
        return Err(unreadable());
    };
    let empty = serde_json::Map::new();
    let object = |key: &str| match record.get(key) {
        Some(serde_json::Value::Object(object)) => Some(object),
        None => Some(&empty),
        Some(_) => None,
    };
    let on = match record.get("on") {
        None => Some(None),
        Some(serde_json::Value::String(on)) => Some(Some(on.as_str())),
        Some(_) => None,
    };
    let (Some(on), Some(reads), Some(arguments)) = (on, object("reads"), object("arguments"))
    else {
        return Err(unreadable());
    };
    let as_recorded = operation(long_name).is_some_and(|op| {
        op.model(on, reads, step_name, arguments)
            .is_ok_and(|(_, contents)| contents == model)
    });

    let mut answer = serde_json::Map::new();
    answer.insert("step".to_string(), step_name.into());
    answer.insert("model".to_string(), sql_rel.into());
    for key in ["operation", "on", "reads", "arguments"] {
        if let Some(value) = record.get(key) {
            answer.insert(key.to_string(), value.clone());
        }
    }
    answer.insert("as_recorded".to_string(), as_recorded.into());
    Ok(answer.into())
}

// ----------------------------------------------- recording an operator step

/// What a caller asks [`record_operator`] to record. The command line and `arc
/// mcp` each build one from what they were given and hand it over unchanged.
#[derive(Clone, Copy)]
pub(crate) struct OperatorRequest<'a> {
    /// The operator's name, as a step's `op:` names it.
    pub(crate) operator: &'a str,
    /// The new step's name.
    pub(crate) name: &'a str,
    /// The step's `with:` block, an object.
    pub(crate) with: &'a serde_json::Value,
    /// The step's `description:`, or `None` for a step with none.
    pub(crate) description: Option<&'a str>,
}

/// Record an `op:` step of the operator `request.operator`, named `request.name`
/// and configured by `request.with`, at the end of `steps` of the protocol at
/// `dir`, and return the validated spec now on disk.
///
/// The step is `name:`, `op:`, `with:` as a block mapping, then `description:`
/// when one is given, and nothing else. `with` is checked against the
/// operator's `with:` schema (see [`check_with`](crate::operator::check_with))
/// before anything is written, so a block that misses a required field or
/// carries a value of the wrong type is refused here, with the field named,
/// rather than at the next load. The splice is applied and gated in memory
/// first, then written through
/// [`record_validated_step_with_history`](crate::history::record_validated_step_with_history),
/// so the recording is a version of the protocol. Nothing runs.
///
/// Refused, with the protocol's directory untouched: an operator arc does not
/// hold; a `with` that is not an object or that the schema does not admit; a
/// step name or a description the record path refuses (see [`record_step`]);
/// and a result the loader refuses, a name a step already has among them. Each
/// refusal's message names what was wrong.
pub(crate) fn record_operator(
    dir: &Path,
    request: &OperatorRequest,
    history: &crate::history::LocalHistory,
) -> Result<ValidatedSpec> {
    let OperatorRequest {
        operator,
        name,
        with,
        description,
    } = *request;
    let Some(faults) = crate::operator::check_with(operator, with) else {
        return Err(refused(format!(
            "unknown operator `{operator}` — call operator_describe with no arguments to list the catalog"
        )));
    };
    if !faults.is_empty() {
        return Err(refused(format!(
            "`with` does not fit the schema of `{operator}`: {}",
            faults.join("; ")
        )));
    }
    valid_step_name(name)?;
    if let Some(description) = description {
        valid_description(description)?;
    }

    let manifest_path = dir.join(MANIFEST_FILENAME);
    if !manifest_path.exists() {
        return Err(Error::ManifestNotFound);
    }
    let original = std::fs::read_to_string(&manifest_path).map_err(|e| Error::FileRead {
        path: manifest_path.clone(),
        source: e,
    })?;
    let steps_before = Manifest::from_yaml_str(&original)?.steps.len();

    // `with` as a block mapping, every line pushed in under the step's keys. An
    // empty object has no block form and is written inline.
    let with_yaml = serde_yaml::to_string(with)
        .map_err(|e| refused(format!("`with` cannot be written as YAML: {e}")))?;
    let item = |indent: &str| {
        let mut item = format!("{indent}- name: {name}\n{indent}  op: {operator}\n");
        if with.as_object().is_some_and(|map| map.is_empty()) {
            item.push_str(&format!("{indent}  with: {{}}\n"));
        } else {
            item.push_str(&format!("{indent}  with:\n"));
            for line in with_yaml.lines() {
                item.push_str(&format!("{indent}    {line}\n"));
            }
        }
        if let Some(description) = description {
            item.push_str(&format!(
                "{indent}  description: {}\n",
                description_scalar(description)
            ));
        }
        item
    };
    let steps_path = vec![PathPart::Key("steps".to_string())];
    let edit = if steps_before == 0 {
        SpecEdit::Replace {
            path: steps_path,
            value: format!("\n{}", item("  ").trim_end_matches('\n')),
        }
    } else {
        SpecEdit::Append {
            item: item(&sequence_item_indent(&original, &steps_path)?),
            path: steps_path,
        }
    };
    let validated = apply_edits(&original, &[edit])?;

    // The reloaded document is the arbiter, as it is for [`record_step`].
    let manifest = validated.manifest();
    let wanted = serde_yaml::to_value(with).ok();
    let faithful = manifest.steps.len() == steps_before + 1
        && manifest.steps.last().is_some_and(|last| {
            last.name == name
                && last.op.as_deref() == Some(operator)
                && last.with == wanted
                && last.description.as_deref() == description
        });
    if !faithful {
        return Err(Error::EditTarget {
            path: "(step)".to_string(),
            detail: format!(
                "the step {name:?} does not record faithfully — spliced into the manifest it \
                 reads back as something other than itself; use a plain single-line name"
            ),
        });
    }
    crate::history::record_validated_step_with_history(dir, name, validated, history)
}

// ------------------------------------------------- recording a SQL statement

/// What a caller asks [`record_sql`] to record. The command line and `arc mcp`
/// each build one from what they were given and hand it over unchanged.
#[derive(Clone, Copy)]
pub(crate) struct SqlRequest<'a> {
    /// One SQL statement, as typed.
    pub(crate) sql: &'a str,
    /// The new step's name. It is also the name of the table the step makes,
    /// for a statement read as an operation and for a `SELECT`.
    pub(crate) name: &'a str,
    /// The step's `description:`, or `None` for a step with none.
    pub(crate) description: Option<&'a str>,
}

/// What [`record_sql`] recorded a statement as.
pub(crate) struct SqlRecorded {
    /// The model's path, relative to the protocol's directory.
    pub(crate) model: PathBuf,
    /// The operation the statement was recorded as and the table it was applied
    /// to, or `None` when it was recorded as a SQL step.
    pub(crate) operation: Option<(&'static str, String)>,
}

/// A step whose model's bytes are given: what [`record_sql_step`] writes.
#[derive(Clone, Copy)]
pub(crate) struct SqlStep<'a> {
    /// The step's name, as [`RecordedStep::name`] is gated.
    pub(crate) name: &'a str,
    /// The step's `description:`, or `None` for a step with none.
    pub(crate) description: Option<&'a str>,
    /// The bytes of the model, written as given.
    pub(crate) contents: &'a str,
}

/// Record the SQL statement `request.sql` as a new step named `request.name` at
/// the end of the protocol at `dir`, with `request.description` as its
/// `description:` when one is given, and say what it was recorded as.
///
/// A statement [`recognise`] reads as an operation is recorded by
/// [`record_operation`], on the table and with the arguments of that reading, so
/// it leaves the bytes the same request for that operation leaves, whichever way
/// it was asked for. Any other statement DuckDB parses is recorded as a SQL step:
/// a model of the bytes [`sql_step_contents`] makes, which carries no
/// [`GENERATED_MARKER`], so [`amend_step_sql`] reads it as the analyst's own text
/// and refuses to rewrite it. Either way the step is recorded through local
/// history and nothing runs.
///
/// Refused, with the protocol's directory untouched: text DuckDB cannot parse and
/// text it splits into more than one statement (see [`recognise`]); a statement
/// read as an operation that [`record_operation`] refuses, a table no step makes
/// among them; a step name or a description the record path refuses; and a
/// statement [`sql_step_contents`] refuses. Each refusal's message names what was
/// wrong.
pub(crate) fn record_sql(
    dir: &Path,
    request: &SqlRequest,
    history: &crate::history::LocalHistory,
) -> Result<SqlRecorded> {
    let SqlRequest {
        sql,
        name,
        description,
    } = *request;
    if let Some((long_name, (on, reads, arguments))) = read_as_operation(sql)? {
        let operation = OperationRequest {
            long_name,
            on: Some(&on),
            reads: &reads,
            name,
            arguments: &arguments,
            description,
        };
        let Recorded { model, .. } = record_operation(dir, &operation, history)?;
        return Ok(SqlRecorded {
            model,
            operation: Some((long_name, on)),
        });
    }
    let contents = sql_step_contents(name, sql)?;
    let step = SqlStep {
        name,
        description,
        contents: &contents,
    };
    let (model, _) = crate::history::record_sql_step_with_history(dir, &step, history)?;
    Ok(SqlRecorded {
        model,
        operation: None,
    })
}

/// [`record_step`] for a model whose bytes are given: the same gates on the name
/// and the description, the same order of writes, and no marker line.
pub(crate) fn record_sql_step(dir: &Path, step: &SqlStep) -> Result<(PathBuf, ValidatedSpec)> {
    valid_step_name(step.name)?;
    if let Some(description) = step.description {
        valid_description(description)?;
    }
    let recorded = RecordedStep {
        name: step.name.to_string(),
        sql: String::new(),
        provenance: String::new(),
        description: step.description.map(str::to_string),
    };
    write_recorded(dir, &recorded, step.contents)
}

/// The bytes of the model of a SQL step recorded from `sql`, one statement as
/// typed, for the step `name`.
///
/// The statement is written as typed, then one final newline when it ends in
/// none. Where `CREATE OR REPLACE TABLE "<name>" AS`, a line and a newline, in
/// front of the statement is text DuckDB parses, the line is written first, so
/// the step makes a table of the step's name when it runs: a bare `SELECT` runs
/// and prints its rows and makes no table. That is each `SELECT` DuckDB reads, a
/// `WITH` and a statement that opens with `FROM` among them, and on DuckDB 2.0 a
/// `DESCRIBE`, a `SHOW` and a `SUMMARIZE` too. A statement the line cannot go in
/// front of — a `CREATE TABLE`, an `UPDATE`, an `INSERT` — is written as typed, and
/// what it makes, it makes itself. It is DuckDB's parse of the line and the
/// statement together that decides, and not whether DuckDB gives the statement a
/// tree: DuckDB 1.5 gave one for a `DESCRIBE` and refused the line in front of it.
///
/// No `-- generated:` line is written: that line licenses [`amend_step_sql`] to
/// rewrite a file, and the statement is the analyst's own text. So a statement
/// written as typed whose own first line opens with it is refused, since the file
/// would read as one arc may rewrite.
fn sql_step_contents(name: &str, sql: &str) -> Result<String> {
    let tabled = format!("CREATE OR REPLACE TABLE {} AS\n{sql}", quote_ident(name));
    let mut contents = if duckdb_statement_count(&tabled) == 1 {
        tabled
    } else {
        sql.to_string()
    };
    if !contents.ends_with('\n') {
        contents.push('\n');
    }
    if sql_is_generated(&contents) {
        return Err(refused(format!(
            "the statement opens with `{GENERATED_MARKER}`, the line that marks a file arc may \
             rewrite, and arc does not write your own text under it; remove the line"
        )));
    }
    Ok(contents)
}

// --------------------------------------- rewriting a SQL step's model in place

/// The operation a model is a step of, by its long name, and the table it is
/// applied to, `None` for an operation that reads no table.
type AsOperation = Option<(&'static str, Option<String>)>;

/// What [`rewrite_sql`] wrote.
#[derive(Debug)]
pub(crate) struct SqlRewritten {
    /// The model's path as the manifest cites it.
    pub(crate) model: PathBuf,
    /// The operation the model is a step of and the table it is applied to,
    /// `None` for an operation that reads no table; or `None` when the model is
    /// the analyst's own SQL.
    pub(crate) operation: AsOperation,
    /// Whether the model's bytes changed. `false` when the file already held
    /// what the SQL is written as, in which case nothing was written or recorded.
    pub(crate) changed: bool,
}

/// Rewrite the model of the SQL step `step_name` of the Protocol at `dir` from
/// `sql`, in place: the step keeps its name, its place among the steps and the
/// file the manifest cites, and the manifest is not touched.
///
/// `sql` is one statement or a whole script. What the file then holds is what
/// recording the same SQL would write:
///
/// - **One statement [`recognise`] reads as an operation** is written as that
///   operation's generated model, its [`GENERATED_MARKER`] line and its
///   [`OPERATION_RECORD`] line first, so the step stays (or becomes) that
///   operation's step and [`read_step`] reads its new arguments back.
/// - **Any other statement**, including an edit that takes a generated step past
///   what its operation covers, is written as the analyst's own SQL, with no
///   marker and no record, as [`sql_step_contents`] writes it: a `SELECT` behind
///   `CREATE OR REPLACE TABLE "<step>" AS`, anything else as typed.
/// - **A script of several statements** (macros, variables, a transaction) is
///   written as typed, also as the analyst's own SQL.
///
/// `sql` may be the model's text as it stands, edited: a leading
/// [`GENERATED_MARKER`] line and the [`OPERATION_RECORD`] line under it are
/// dropped, and one statement that opens with the
/// `CREATE OR REPLACE TABLE "<step>" AS` line arc writes is read without it,
/// so an editor can send back the whole file and an unchanged file is written
/// as the same bytes.
///
/// The SQL is parsed by the DuckDB library arc is linked with before anything is
/// written; nothing runs. The file is replaced atomically, and the text it held
/// is first kept in that file's own local history (no checkpoint, no write),
/// since the model being replaced may be an analyst's own text. A rewrite that
/// leaves the bytes as they are writes and records nothing.
///
/// Refused, with the Protocol untouched: a Protocol arc cannot load; no step of
/// that name; a `command:` or `op:` step, which has no SQL file; a model path
/// that leaves the Protocol's folder by name or through a link; a model that is
/// not there; SQL DuckDB cannot parse, or that holds no statement; a statement
/// read as an operation the record path refuses, a table no step makes among
/// them; and a statement whose first line is the [`GENERATED_MARKER`] once the
/// header arc writes is taken off.
pub(crate) fn rewrite_sql(
    dir: &Path,
    step_name: &str,
    sql: &str,
    history: &crate::history::LocalHistory,
) -> Result<SqlRewritten> {
    use crate::protocol_files::{replace_file_with_history, resolves_inside, stays_inside_by_name};

    let manifest = Manifest::load(dir)?;
    let Some(step) = manifest.steps.iter().find(|s| s.name == step_name) else {
        let names: Vec<&str> = manifest.steps.iter().map(|s| s.name.as_str()).collect();
        return Err(refused(format!(
            "no step named `{step_name}`; the protocol's steps are {}",
            names.join(", ")
        )));
    };
    let Some(sql_rel) = step.sql.as_deref() else {
        return Err(refused(format!(
            "step `{step_name}` has no `sql:` file to rewrite; only a SQL step's model is \
             rewritten in place"
        )));
    };
    let outside = || {
        refused(format!(
            "step `{step_name}` cites {sql_rel}, which is outside the Protocol folder {}; arc \
             rewrites only a model inside it",
            dir.display()
        ))
    };
    if !stays_inside_by_name(Path::new(sql_rel)) {
        return Err(outside());
    }
    let sql_abs = dir.join(sql_rel);
    if !resolves_inside(dir, &sql_abs)? {
        return Err(outside());
    }
    let current = std::fs::read_to_string(&sql_abs).map_err(|_| Error::SqlFileNotFound {
        step: step_name.to_string(),
        path: sql_abs.clone(),
    })?;

    // The file sent back exactly as it stands is no change, whatever it holds:
    // an operation arc does not yet read a statement as keeps its header.
    if sql == current {
        return Ok(SqlRewritten {
            model: PathBuf::from(sql_rel),
            operation: recorded_operation(&current),
            changed: false,
        });
    }
    let (contents, operation) = rewritten_contents(dir, step_name, sql)?;
    let changed = contents != current;
    if changed {
        replace_file_with_history(&sql_abs, &contents, history)?;
    }
    Ok(SqlRewritten {
        model: PathBuf::from(sql_rel),
        operation,
        changed,
    })
}

/// The bytes [`rewrite_sql`] writes for the step `name` from `sql`, and the
/// operation they were written as, refused as that describes.
fn rewritten_contents(dir: &Path, name: &str, sql: &str) -> Result<(String, AsOperation)> {
    let body = without_generated_header(sql);
    let body = query_of_step_table(name, body).unwrap_or(body);
    match duckdb_statement_count(body) {
        0 => {
            return Err(refused(
                "DuckDB cannot parse the SQL, or it holds no statement, so arc does not write it"
                    .to_string(),
            ));
        }
        1 => {
            if let Some((long_name, (on, reads, arguments))) = read_as_operation(body)? {
                let op = operation(long_name).ok_or_else(|| not_held(long_name))?;
                let (reads, contents) = op.model(Some(&on), &reads, name, &arguments)?;
                for table in reads.tables() {
                    made_by_a_step_before(dir, table, Some(name))?;
                }
                return Ok((contents, Some((long_name, Some(on)))));
            }
        }
        _ => {}
    }
    Ok((sql_step_contents(name, body)?, None))
}

/// The operation a model's [`OPERATION_RECORD`] line names, when it is one arc
/// holds, with the table under its `on`; `None` for a model with no such line.
fn recorded_operation(model: &str) -> AsOperation {
    if !sql_is_generated(model) {
        return None;
    }
    let line = model.lines().nth(1)?.strip_prefix(OPERATION_RECORD)?;
    let record: serde_json::Value = serde_json::from_str(line.trim()).ok()?;
    let op = operation(record.get("operation")?.as_str()?)?;
    let on = record
        .get("on")
        .and_then(|on| on.as_str())
        .map(str::to_string);
    Some((op.long_name, on))
}

/// `sql` without the header arc writes on a generated model: its
/// [`GENERATED_MARKER`] line, and the [`OPERATION_RECORD`] line when it is the
/// next. `sql` as given when its first line is not the marker.
fn without_generated_header(sql: &str) -> &str {
    fn rest(text: &str) -> &str {
        text.split_once('\n').map_or("", |(_, rest)| rest)
    }
    if !sql_is_generated(sql) {
        return sql;
    }
    let body = rest(sql);
    if body
        .lines()
        .next()
        .is_some_and(|line| line.trim_start().starts_with(OPERATION_RECORD))
    {
        rest(body)
    } else {
        body
    }
}

/// The query of `sql` when `sql` is one statement that opens with the
/// `CREATE OR REPLACE TABLE "<name>" AS` arc writes in front of a step's
/// `SELECT`, the name written as [`quote_ident`] writes it, and the rest is one
/// statement too; `None` otherwise.
fn query_of_step_table<'a>(name: &str, sql: &'a str) -> Option<&'a str> {
    let opening = format!("CREATE OR REPLACE TABLE {} AS", quote_ident(name));
    let rest = sql.trim_start().strip_prefix(&opening)?;
    if !rest.starts_with(char::is_whitespace) {
        return None;
    }
    let query = rest.trim_start();
    (duckdb_statement_count(sql) == 1 && duckdb_statement_count(query) == 1).then_some(query)
}

impl Operation {
    /// Whether `arguments` are what the operation's `parameters` schema admits:
    /// each required argument present, no argument the schema does not name when
    /// it is closed, and each value of the type the schema gives it. A value
    /// annotated with a clause `x-kind` — a `condition` or an `order` — is also
    /// checked as that clause, through [`one_statement`]; one annotated with a
    /// probed `x-kind` — an `expression`, a `type`, a `select-list` or a
    /// `partition` — is checked in its probe, through [`probed`]; one annotated
    /// as a `column`, a name and not SQL, is checked only to be a name at all,
    /// not empty or blank, since [`column_ident`] carries any other name as
    /// written; and one annotated as a `path`, written as a literal, is checked
    /// to be not empty or blank and to hold no control character. An argument
    /// the schema's `dependentRequired` ties to others is refused without them,
    /// a value outside its property's `enum` is refused naming those it takes, a
    /// list is held to its property's `minItems` and `items`
    /// ([`Operation::admit_items`]), a number below its property's `minimum` or
    /// above its `maximum` is refused naming the argument and the bound, before
    /// its type is checked, so a whole number too large for an integer is
    /// refused as too large and not as no integer; and the operation's own
    /// `checks`, when it has them, run last, on the arguments together.
    fn admit(&self, arguments: &serde_json::Map<String, serde_json::Value>) -> Result<()> {
        let schema = (self.parameters)();
        let empty = serde_json::Map::new();
        let properties = schema["properties"].as_object().unwrap_or(&empty);
        let taken = || {
            properties
                .keys()
                .map(|key| format!("`{key}`"))
                .collect::<Vec<_>>()
                .join(", ")
        };

        if schema["additionalProperties"] == serde_json::Value::Bool(false) {
            for key in arguments.keys() {
                if !properties.contains_key(key) {
                    return Err(refused(format!(
                        "`{}` takes no argument `{key}`; it takes {}",
                        self.long_name,
                        taken()
                    )));
                }
            }
        }
        let required = schema["required"].as_array().into_iter().flatten();
        for required in required.filter_map(serde_json::Value::as_str) {
            if !arguments.contains_key(required) {
                return Err(refused(format!(
                    "`{}` needs the argument `{required}`, and none was given",
                    self.long_name
                )));
            }
        }
        let dependent = schema["dependentRequired"]
            .as_object()
            .into_iter()
            .flatten();
        for (given, needs) in dependent.filter(|(given, _)| arguments.contains_key(*given)) {
            let needs = needs.as_array().into_iter().flatten();
            for needed in needs.filter_map(serde_json::Value::as_str) {
                if !arguments.contains_key(needed) {
                    return Err(refused(format!(
                        "the argument `{given}` of `{}` needs `{needed}` as well, and none was given",
                        self.long_name
                    )));
                }
            }
        }
        for (key, value) in arguments {
            let Some(property) = properties.get(key) else {
                continue;
            };
            for (bound, beyond, limit) in [
                ("minimum", Ordering::Less, &property["minimum"]),
                ("maximum", Ordering::Greater, &property["maximum"]),
            ] {
                if compare_numbers(value, limit) == Some(beyond) {
                    return Err(refused(format!(
                        "the argument `{key}` of `{}` has a {bound} of {limit}, not {value}",
                        self.long_name
                    )));
                }
            }
            if matches!(
                compare_numbers(value, &property["exclusiveMinimum"]),
                Some(Ordering::Less | Ordering::Equal)
            ) {
                return Err(refused(format!(
                    "the argument `{key}` of `{}` must be greater than {}, not {value}",
                    self.long_name, property["exclusiveMinimum"]
                )));
            }
            if matches!(
                compare_numbers(value, &property["exclusiveMaximum"]),
                Some(Ordering::Greater | Ordering::Equal)
            ) {
                return Err(refused(format!(
                    "the argument `{key}` of `{}` must be less than {}, not {value}",
                    self.long_name, property["exclusiveMaximum"]
                )));
            }
            if let Some(ty) = property["type"].as_str()
                && !is_of_type(value, ty)
            {
                return Err(refused(format!(
                    "the argument `{key}` of `{}` is {} {ty}, not {value}",
                    self.long_name,
                    article(ty)
                )));
            }
            if let Some(allowed) = property["enum"].as_array()
                && !allowed.contains(value)
            {
                let allowed: Vec<String> = allowed
                    .iter()
                    .map(|v| {
                        v.as_str()
                            .map_or_else(|| v.to_string(), |v| format!("`{v}`"))
                    })
                    .collect();
                return Err(refused(format!(
                    "the argument `{key}` of `{}` is one of {}, not {value}",
                    self.long_name,
                    allowed.join(", ")
                )));
            }
            if let Some(items) = value.as_array() {
                self.admit_items(key, property, items)?;
            }
            if let Some(clause) = Clause::of(&property["x-kind"])
                && let Some(text) = value.as_str()
            {
                one_statement(key, clause, text)?;
            }
            if let Some(probe) = Probe::of(&property["x-kind"])
                && let Some(text) = value.as_str()
            {
                probed(self.long_name, key, probe, text)?;
            }
            if property["x-kind"] == "column"
                && value.as_str().is_some_and(|name| name.trim().is_empty())
            {
                return Err(refused(format!(
                    "the column `{key}` of `{}` is empty or blank",
                    self.long_name
                )));
            }
            if property["x-kind"] == "path"
                && let Some(path) = value.as_str()
            {
                let wrong = if path.trim().is_empty() {
                    Some("is empty or blank")
                } else if path.chars().any(char::is_control) {
                    Some("holds a control character")
                } else {
                    None
                };
                if let Some(wrong) = wrong {
                    return Err(refused(format!(
                        "the path `{key}` of `{}` {wrong}",
                        self.long_name
                    )));
                }
            }
        }
        self.checks.map_or(Ok(()), |checks| checks(arguments))
    }

    /// Whether `items`, the list given for the argument `key`, is what its
    /// `property` admits: at least its `minItems`, each item within any numeric
    /// bounds and of the type its `items` gives, each `column` item not empty
    /// or blank, and each object item admitted against its nested `properties`,
    /// `required` and `additionalProperties`.
    fn admit_items(
        &self,
        key: &str,
        property: &serde_json::Value,
        items: &[serde_json::Value],
    ) -> Result<()> {
        let long_name = self.long_name;
        let shape = &property["items"];
        if let Some(min_items) = property["minItems"].as_u64()
            && (items.len() as u64) < min_items
        {
            return Err(refused(format!(
                "the list `{key}` of `{long_name}` is shorter than its `minItems` of {min_items}: {}",
                serde_json::Value::from(items)
            )));
        }
        for (index, item) in items.iter().enumerate() {
            for (bound, beyond, limit) in [
                ("minimum", Ordering::Less, &shape["minimum"]),
                ("maximum", Ordering::Greater, &shape["maximum"]),
            ] {
                if compare_numbers(item, limit) == Some(beyond) {
                    return Err(refused(format!(
                        "each item of the argument `{key}` of `{long_name}` has a {bound} of {limit}, not {item}"
                    )));
                }
            }
            if let Some(ty) = shape["type"].as_str()
                && !is_of_type(item, ty)
            {
                return Err(refused(format!(
                    "each item of the argument `{key}` of `{long_name}` is {} {ty}, not {item}",
                    article(ty)
                )));
            }
            if shape["x-kind"] == "column" && item.as_str().is_some_and(|n| n.trim().is_empty()) {
                return Err(refused(format!(
                    "the column `{key}` of `{long_name}` holds a name that is empty or blank: {}",
                    serde_json::Value::from(items)
                )));
            }
            if shape["type"] == "object"
                && let Some(object) = item.as_object()
            {
                self.admit_object_item(key, index, shape, object)?;
            }
        }
        Ok(())
    }

    /// Whether one object item at `index` inside the list argument `key` fits
    /// its nested JSON Schema `shape`, applying the same closed-object,
    /// required, type, enum, bound and `x-kind` checks as [`Operation::admit`].
    fn admit_object_item(
        &self,
        key: &str,
        index: usize,
        shape: &serde_json::Value,
        object: &serde_json::Map<String, serde_json::Value>,
    ) -> Result<()> {
        let long_name = self.long_name;
        let empty = serde_json::Map::new();
        let properties = shape["properties"].as_object().unwrap_or(&empty);
        let item_label = format!("{key}[{index}]");
        if shape["additionalProperties"] == serde_json::Value::Bool(false) {
            let taken: Vec<String> = properties.keys().map(|k| format!("`{k}`")).collect();
            for field in object.keys() {
                if !properties.contains_key(field) {
                    return Err(refused(format!(
                        "entry `{item_label}` of `{long_name}` takes no field `{field}`; it takes {}",
                        taken.join(", ")
                    )));
                }
            }
        }
        for required in shape["required"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(serde_json::Value::as_str)
        {
            if !object.contains_key(required) {
                return Err(refused(format!(
                    "entry `{item_label}` of `{long_name}` needs the field `{required}`, and none was given"
                )));
            }
        }
        for (field, value) in object {
            let Some(property) = properties.get(field) else {
                continue;
            };
            let qualified = format!("{item_label}.{field}");
            for (bound, beyond, limit) in [
                ("minimum", Ordering::Less, &property["minimum"]),
                ("maximum", Ordering::Greater, &property["maximum"]),
            ] {
                if compare_numbers(value, limit) == Some(beyond) {
                    return Err(refused(format!(
                        "the field `{qualified}` of `{long_name}` has a {bound} of {limit}, not {value}"
                    )));
                }
            }
            if let Some(ty) = property["type"].as_str()
                && !is_of_type(value, ty)
            {
                return Err(refused(format!(
                    "the field `{qualified}` of `{long_name}` is {} {ty}, not {value}",
                    article(ty)
                )));
            }
            if let Some(allowed) = property["enum"].as_array()
                && !allowed.contains(value)
            {
                let allowed: Vec<String> = allowed
                    .iter()
                    .map(|v| {
                        v.as_str()
                            .map_or_else(|| v.to_string(), |v| format!("`{v}`"))
                    })
                    .collect();
                return Err(refused(format!(
                    "the field `{qualified}` of `{long_name}` is one of {}, not {value}",
                    allowed.join(", ")
                )));
            }
            if let Some(clause) = Clause::of(&property["x-kind"])
                && let Some(text) = value.as_str()
            {
                one_statement(&qualified, clause, text)?;
            }
            if let Some(probe) = Probe::of(&property["x-kind"])
                && let Some(text) = value.as_str()
            {
                probed(long_name, &qualified, probe, text)?;
            }
            if property["x-kind"] == "column"
                && value.as_str().is_some_and(|name| name.trim().is_empty())
            {
                return Err(refused(format!(
                    "the column `{qualified}` of `{long_name}` is empty or blank"
                )));
            }
        }
        Ok(())
    }

    /// The tables a request names for the operation to read, `on` and `reads`,
    /// as [`Reads`]: `on` fills the role `table`, and each key of `reads` names
    /// a role of kind `table` the operation reads, its value a table name for a
    /// single role or a list of names for a list.
    ///
    /// Refused, each naming the role: `on` beside `reads.table`, since both
    /// name the one table (`on` beside any other role is admitted); a role the
    /// operation does not read; a role of another kind, such as the `column` a
    /// table operation is asked from, which is supplied by where the operation
    /// is asked from and not by the request; a value that is neither a name
    /// nor a list of names; a list for a single role, and one name for a list;
    /// a list shorter than its role's `min_items`; and a required role left
    /// empty. An operation that reads no table refuses `on` and any role at
    /// all. Whether a step makes each table is not asked here: see
    /// [`made_by_a_step`].
    fn admit_reads(
        &self,
        on: Option<&str>,
        reads: &serde_json::Map<String, serde_json::Value>,
    ) -> Result<Reads> {
        let long_name = self.long_name;
        let tables: Vec<&Role> = self.reads.iter().filter(|r| r.kind == "table").collect();
        if tables.is_empty() {
            if on.is_some() || !reads.is_empty() {
                return Err(refused(format!(
                    "`{long_name}` reads no table, so it takes no `on` and no table in `reads`"
                )));
            }
            return Ok(Reads::default());
        }
        if on.is_some() && reads.contains_key("table") {
            return Err(refused(format!(
                "`on` and `reads` both name the table `{long_name}` reads as `table`; give it in one"
            )));
        }
        let read = || {
            tables
                .iter()
                .map(|role| format!("`{}`", role.name))
                .collect::<Vec<_>>()
                .join(", ")
        };
        for role_name in reads.keys() {
            match self.reads.iter().find(|r| r.name == role_name) {
                None => {
                    return Err(refused(format!(
                        "`{long_name}` reads no role `{role_name}`; the tables it reads are in {}",
                        read()
                    )));
                }
                Some(role) if role.kind != "table" => {
                    return Err(refused(format!(
                        "the role `{role_name}` of `{long_name}` is a {}, which a request does \
                         not fill; the tables it reads are in {}",
                        role.kind,
                        read()
                    )));
                }
                Some(_) => {}
            }
        }

        let mut admitted = Vec::new();
        for role in tables {
            let on = on
                .filter(|_| role.name == "table")
                .map(serde_json::Value::from);
            let Some(value) = on.as_ref().or_else(|| reads.get(role.name)) else {
                if role.required {
                    let shorthand = if role.name == "table" {
                        ": `on` is required (`--on`), or `table` in `reads` (`--read table=`)"
                    } else {
                        ""
                    };
                    return Err(refused(format!(
                        "`{long_name}` reads a table in the role `{}`, and none was given{shorthand}",
                        role.name
                    )));
                }
                continue;
            };
            let named = match value {
                serde_json::Value::String(table) => Some((false, vec![table.clone()])),
                serde_json::Value::Array(items) => items
                    .iter()
                    .map(|item| item.as_str().map(str::to_string))
                    .collect::<Option<Vec<_>>>()
                    .map(|tables| (true, tables)),
                _ => None,
            };
            let Some((is_list, named)) = named else {
                return Err(refused(format!(
                    "the role `{}` of `{long_name}` takes a table name or a list of names, not \
                     {value}",
                    role.name
                )));
            };
            if is_list && !role.list {
                return Err(refused(format!(
                    "the role `{}` of `{long_name}` reads one table, not a list: {value}",
                    role.name
                )));
            }
            if !is_list && role.list {
                return Err(refused(format!(
                    "the role `{}` of `{long_name}` reads a list of tables, not one name: give \
                     [{value}]",
                    role.name
                )));
            }
            if let Some(min_items) = role.min_items
                && (named.len() as u64) < min_items
            {
                return Err(refused(format!(
                    "the role `{}` of `{long_name}` reads at least {min_items} tables, not {}",
                    role.name,
                    named.len()
                )));
            }
            admitted.push((role.name, named));
        }
        Ok(Reads(admitted))
    }
}

/// `value` compared with `bound`, two JSON numbers: exactly when both are
/// integers, so a `maximum` of the largest `BIGINT` holds against one past it,
/// and as floating point otherwise. `None` when either is not a number, as a
/// bound a property does not set is not.
fn compare_numbers(value: &serde_json::Value, bound: &serde_json::Value) -> Option<Ordering> {
    let integer = |v: &serde_json::Value| {
        v.as_i64()
            .map(i128::from)
            .or_else(|| v.as_u64().map(i128::from))
    };
    match (integer(value), integer(bound)) {
        (Some(value), Some(bound)) => Some(value.cmp(&bound)),
        _ => value.as_f64()?.partial_cmp(&bound.as_f64()?),
    }
}

/// The indefinite article a refusal puts before the JSON Schema type `ty`.
fn article(ty: &str) -> &'static str {
    if ty.starts_with(['a', 'e', 'i', 'o', 'u']) {
        "an"
    } else {
        "a"
    }
}

/// Whether `value` is of the JSON Schema type `ty`. A type the schema language
/// does not name admits any value.
fn is_of_type(value: &serde_json::Value, ty: &str) -> bool {
    match ty {
        "string" => value.is_string(),
        "boolean" => value.is_boolean(),
        "integer" => value.is_i64() || value.is_u64(),
        "number" => value.is_number(),
        "array" => value.is_array(),
        "object" => value.is_object(),
        "null" => value.is_null(),
        _ => true,
    }
}

/// The SQL clause an annotated argument is written into, which fixes both the
/// probe [`one_statement`] parses it inside and the word a refusal calls it by.
/// `filter-rows`' `where` is a `WHERE` condition; `sort-rows`' `order_by` is an
/// `ORDER BY` order. A value whose `x-kind` names neither has no clause and is
/// not checked as one: a probed kind, such as an `expression`, is gated in its
/// probe by [`probed`], and a `column` is a name, not SQL, which
/// [`Operation::admit`] checks apart.
struct Clause {
    /// The SQL keyword the value follows in the one-statement probe.
    keyword: &'static str,
    /// What a refusal calls the value.
    noun: &'static str,
}

impl Clause {
    /// The clause a value carrying this `x-kind` is written into, or `None` when
    /// the annotation names no clause arc parse-checks.
    fn of(x_kind: &serde_json::Value) -> Option<Clause> {
        match x_kind.as_str() {
            Some("condition") => Some(Clause {
                keyword: "WHERE",
                noun: "condition",
            }),
            Some("order") => Some(Clause {
                keyword: "ORDER BY",
                noun: "order",
            }),
            _ => None,
        }
    }
}

/// A clause goes into the step's SQL verbatim, so arc records it only when DuckDB
/// reads `SELECT 1 <clause> <value>` as exactly one statement — `SELECT 1 WHERE
/// amount > 100` for a `filter-rows` condition, `SELECT 1 ORDER BY amount desc`
/// for a `sort-rows` order. The value is put after `clause.keyword` in that probe
/// and handed to [`duckdb_statement_count`], which asks DuckDB to split the text
/// into statements without binding or running any of them. The two other
/// outcomes are refused at record time, the directory untouched:
///
/// * DuckDB reads more than one statement — a `;` outside every string and
///   comment, with SQL after it, such as `amount > 100; DROP TABLE orders` or
///   `amount desc; DROP TABLE orders` — which would make the recorded step do
///   more than the operation.
/// * DuckDB cannot parse the probe at all (`duckdb_statement_count` is `0`).
///   `arc run` hands the recorded file to the `duckdb` CLI's `-f`, which runs
///   each statement it can read before it reaches the part it cannot, so a
///   runnable `;`-terminated prefix followed by an unparseable tail —
///   `amount > 100; DROP TABLE orders; zzz`, or the same closing with a `.`
///   dot-command — would still drop `orders` on a run
///   (`arc_run_runs_a_valid_prefix_before_an_unparseable_tail` in
///   `tests/operation_record.rs` shows the run doing exactly that). arc will
///   not record a value it cannot confirm is a single statement.
///
/// Because DuckDB's own parser draws the line, however it reads a string or a
/// comment — `E'\''` backslash escapes and a `--` comment ended by a carriage
/// return included — a `;` inside one stays in the one statement. A value ending
/// in a bare `;` with nothing after it, such as `amount > 100;`, is a single
/// statement and is recorded. Whether a value also binds to the table, rather
/// than only parsing as one statement, is a later parse's to judge, so
/// `amount > 100 UNION ALL SELECT * FROM orders` and `amount desc LIMIT 1` — each
/// one statement — are recorded as written.
fn one_statement(key: &str, clause: Clause, value: &str) -> Result<()> {
    let probe = format!("SELECT 1 {} {value}", clause.keyword);
    match duckdb_statement_count(&probe) {
        1 => Ok(()),
        0 => Err(refused(format!(
            "the {} `{key}` is not one SQL statement DuckDB can parse, so arc cannot \
             record it as one: {value}",
            clause.noun
        ))),
        _ => Err(second_statement(clause.noun, key, value)),
    }
}

/// Whether `value`, written after `opening` as the step writes it, leaves the
/// statement it is written into whole: `Ok`, or the [`second_statement`] refusal
/// when it holds a `;` outside every string and comment that ends the statement.
/// DuckDB is asked twice, neither time binding or running anything: whether it
/// reads `<opening><value>` as more than one statement, a `;` with SQL after it;
/// and whether it reads two once a select is put on the line after, a `;` with
/// nothing after it, which in the step would end the statement before the SQL
/// the step writes after the value. A value with no such `;` does not parse with
/// the select after it, and counts `0` there. [`probed`] asks it of each probed
/// fragment after `SELECT `; [`dedupe_rows_checks`] and [`limit_rows_checks`] of
/// an order after `SELECT 1 ORDER BY `, before they probe it where the step
/// writes it, so `amount desc;` is refused for its `;`.
fn ends_no_statement(opening: &str, noun: &str, key: &str, value: &str) -> Result<()> {
    let written = format!("{opening}{value}");
    if duckdb_statement_count(&written) > 1
        || duckdb_statement_count(&format!("{written}\nSELECT 1")) > 1
    {
        return Err(second_statement(noun, key, value));
    }
    Ok(())
}

/// The refusal of a value whose probe DuckDB reads as more than one statement:
/// a `;` outside every string and comment, with SQL after it, or, where the step
/// writes SQL after the value, with nothing after it. [`one_statement`] and
/// [`ends_no_statement`] give it in the one wording, `noun` saying what the value
/// is.
fn second_statement(noun: &str, key: &str, value: &str) -> Error {
    refused(format!(
        "the {noun} `{key}` holds a `;` outside a string or a comment, which would end \
         the step's statement and begin another: {value}"
    ))
}

/// The alias each probe ends in. A trailing `--` comment swallows it and a comma
/// list puts another item after it, so a probe whose last item is not called this
/// is one in which the value did not stay where the step puts it.
const SENTINEL: &str = "__arc_probe";

/// A SQL fragment an annotated argument is, gated in a probe that reproduces what
/// follows the fragment in the step: what a refusal calls it, the probe it is
/// written into, and what the probe's select list must be for the fragment to be
/// admitted. A `condition` and an `order` are gated as a [`Clause`] instead, by
/// [`one_statement`] alone.
struct Probe {
    /// What a refusal calls the value.
    noun: &'static str,
    /// The probe `value` is written into, ending in the [`SENTINEL`] alias.
    probe: fn(value: &str) -> String,
    /// Whether the select list DuckDB reads in the probe is the one the fragment
    /// should give: `Ok`, or what the fragment is instead, as a refusal says it
    /// after the value's name.
    admits: fn(items: &[serde_json::Value]) -> std::result::Result<(), &'static str>,
}

/// What a refusal says of a fragment whose probe is not the one select its kind
/// gives, after the value's name.
const NOT_ONE: &str = "is not one SQL";

/// The probe of an `expression`: `SELECT 1, <value> AS __arc_probe`, which must
/// read as exactly two items, the probe's own `1` and then one called
/// [`SENTINEL`] that is one value for each row ([`one_value_per_row`]). The value
/// follows a comma, as it does in each step that writes one — `SELECT *, <value>`
/// in `derive-column`, `coalesce(<column>, <value>)` in `fill-nulls` — so a
/// leading `ALL`, which DuckDB reads as the select's own `SELECT ALL` when the
/// value opens the list, does not parse here as it does not in the step.
/// `1 FROM orders` and `a UNION SELECT b` are not a bare select, `amount, note`
/// is three items, and `amount * 2 -- double` leaves the last item without the
/// alias.
const EXPRESSION: Probe = Probe {
    noun: "expression",
    probe: |value| format!("SELECT 1, {value} AS {SENTINEL}"),
    admits: |items| match items {
        [_, item] if item["alias"] == SENTINEL => {
            one_value_per_row(item).map_err(|spread| match spread {
                Spread::Columns => "expands to several columns, where the step adds one",
                Spread::Rows => "changes the number of rows, where the step keeps every row",
            })
        }
        _ => Err(NOT_ONE),
    },
};

/// The probe of a `select-list`: `SELECT 1, <value>, 1 AS __arc_probe`, which
/// must read as at least three items: the probe's own `1`, then the value's, each
/// one value for each row ([`one_value_per_row`]), and last one called
/// [`SENTINEL`]. The value may list several items, each with an alias. It follows
/// a comma, as `summarise-rows`' `aggregates` does after a `group_by`, so a
/// leading `ALL`, which DuckDB reads as the select's own `SELECT ALL` when the
/// value opens the list, is refused; a list that opens the step's select could
/// take one, but gains nothing by it. `count(*) FROM other` and
/// `a UNION SELECT b` are not a bare select, and `count(*) AS n -- all` swallows
/// the sentinel item. A star would widen the list to every column of the table,
/// and an `unnest` would change the number of rows the step groups or
/// summarises, so each is refused. The number of items DuckDB reads between the
/// probe's own two is the number [`summarise_rows_sql`] groups by.
const SELECT_LIST: Probe = Probe {
    noun: "select list",
    probe: |value| format!("SELECT 1, {value}, 1 AS {SENTINEL}"),
    admits: |items| match items {
        [_, listed @ .., last] if !listed.is_empty() && last["alias"] == SENTINEL => listed
            .iter()
            .try_for_each(one_value_per_row)
            .map_err(|spread| match spread {
                Spread::Columns => {
                    "has an item that expands to several columns, where each item gives one"
                }
                Spread::Rows => "changes the number of rows the step reads",
            }),
        _ => Err(NOT_ONE),
    },
};

/// The probe of a `partition` key: the [`SELECT_LIST`] probe and its check, in
/// the words of a partition key. A `)` that would close the window the key is
/// written into does not parse in it, a clause such as `ORDER BY` is not a bare
/// select, and a star or an `unnest` is refused as in a select list. An alias,
/// which a select list takes and `PARTITION BY` does not, passes here and is
/// refused by [`dedupe_rows_checks`], which probes the key in its window.
const PARTITION: Probe = Probe {
    noun: "partition key",
    ..SELECT_LIST
};

/// The probe of a `type`: `SELECT CAST(NULL AS <value>) AS __arc_probe`, which
/// must read as exactly one item, a `CAST`, called [`SENTINEL`], whose child is
/// the probe's own `NULL`. `INTEGER) AS x, (1` closes the cast and adds an item,
/// so the select lists two; `INTEGER) --` leaves the item without the alias; and
/// `INTEGER)::DECIMAL(10,2` is one `CAST` item too, but of a cast, so the step
/// would convert through `INTEGER` first. None is a type.
const TYPE: Probe = Probe {
    noun: "type",
    probe: |value| format!("SELECT CAST(NULL AS {value}) AS {SENTINEL}"),
    admits: |items| match items {
        [item]
            if item["alias"] == SENTINEL
                && item["class"] == "CAST"
                && item["child"]["class"] == "CONSTANT" =>
        {
            Ok(())
        }
        _ => Err(NOT_ONE),
    },
};

/// Whether `node`, an item of DuckDB's tree, gives one value for each row it is
/// written into: `Ok`, or why not. A star — `*`, `orders.*`, `* EXCLUDE (..)`,
/// `COLUMNS(..)`, alone or inside a function — and a `*COLUMNS(..)` unpacked into
/// a call read as one item in the probe but expand to several columns in the
/// step; an `unnest`, an `unlist` or a `generate_subscripts` gives several rows
/// for one, the last a row for each index of a list. A subquery is not
/// looked inside: its star reads its own `FROM`, and it gives one value, so
/// `EXISTS (SELECT * FROM orders)` is admitted. `count(*)` holds no star node.
/// Each probe that walks an item says in its own words what the [`Spread`] would
/// do to its step.
fn one_value_per_row(node: &serde_json::Value) -> std::result::Result<(), Spread> {
    match node {
        serde_json::Value::Object(fields) => {
            if node["class"] == "SUBQUERY" {
                return Ok(());
            }
            if node["class"] == "STAR" || node["type"] == "OPERATOR_UNPACK" {
                return Err(Spread::Columns);
            }
            if node["class"] == "FUNCTION"
                && node["function_name"].as_str().is_some_and(|name| {
                    ["unnest", "unlist", "generate_subscripts"]
                        .iter()
                        .any(|spreading| name.eq_ignore_ascii_case(spreading))
                })
            {
                return Err(Spread::Rows);
            }
            fields.values().try_for_each(one_value_per_row)
        }
        serde_json::Value::Array(items) => items.iter().try_for_each(one_value_per_row),
        _ => Ok(()),
    }
}

/// How an item that is not one value for each row spreads, as
/// [`one_value_per_row`] finds it.
enum Spread {
    /// A star or an unpacked `COLUMNS(..)`: one item in the probe, several
    /// columns in the step.
    Columns,
    /// An `unnest`, an `unlist` or a `generate_subscripts`: several rows for one.
    Rows,
}

impl Probe {
    /// The probe a value carrying this `x-kind` is gated in, or `None` when the
    /// annotation names no fragment arc probes.
    fn of(x_kind: &serde_json::Value) -> Option<Probe> {
        match x_kind.as_str() {
            Some("expression") => Some(EXPRESSION),
            Some("type") => Some(TYPE),
            Some("select-list") => Some(SELECT_LIST),
            Some("partition") => Some(PARTITION),
            _ => None,
        }
    }
}

/// Whether `value`, the argument `key` of the operation `operation`, is the one
/// fragment `probe` gates. Refused, the directory untouched, when:
///
/// * it holds [`SENTINEL`], in any case, since a value that supplies the alias
///   itself could hide what follows it behind a comment and still pass;
/// * it holds a `;` that ends `SELECT <value>`, with SQL after it or with
///   nothing ([`ends_no_statement`]), in the wording [`one_statement`] gives the
///   same `;`. The value is counted on its own and not in its probe, since what
///   the probe puts after it can stop a second statement from parsing —
///   `amount; DROP TABLE orders AS __arc_probe` — and the `;` would then be
///   refused as something else;
/// * DuckDB cannot parse the probe, or reads it as anything but a bare select
///   ([`bare_select`]) whose select list `probe.admits`, with the reason
///   `admits` gives.
fn probed(operation: &str, key: &str, probe: Probe, value: &str) -> Result<()> {
    if value.to_ascii_lowercase().contains(SENTINEL) {
        return Err(refused(format!(
            "the {} `{key}` of `{operation}` holds `{SENTINEL}`, the name arc's check of it \
             reserves: {value}",
            probe.noun
        )));
    }
    ends_no_statement("SELECT ", probe.noun, key, value)?;
    let noun = probe.noun;
    let admitted = probe_items(&(probe.probe)(value))
        .ok_or(NOT_ONE)
        .and_then(|items| (probe.admits)(&items));
    admitted.map_err(|reason| {
        let reason = if reason == NOT_ONE {
            format!("{NOT_ONE} {noun}")
        } else {
            reason.to_string()
        };
        refused(format!(
            "the {noun} `{key}` of `{operation}` {reason}: {value}"
        ))
    })
}

/// The select list of `probe`, when DuckDB reads it as one statement whose tree
/// [`bare_select`] accepts; `None` when DuckDB cannot parse it, reads more than
/// one statement in it, or reads a select that does more than list its items. It
/// is asked on the thread's [`on_reader`] database, and binds and runs nothing.
/// The statements are counted in the tree itself: DuckDB gives a tree for each
/// statement of a text that is all selects, and an error for a text that does not
/// parse or holds anything else, so no second parse is needed.
fn probe_items(probe: &str) -> Option<Vec<serde_json::Value>> {
    let tree = on_reader(|con| tree(con, probe))??;
    if !bare_select(&tree) {
        return None;
    }
    tree["statements"][0]["node"]["select_list"]
        .as_array()
        .cloned()
}

/// Whether `tree`, DuckDB's tree of a text, is one statement that is a bare
/// select: a `SELECT_NODE` that reads no table and has no `WHERE`, `GROUP BY`,
/// `HAVING`, `QUALIFY`, sample, modifier (`ORDER BY`, `LIMIT`, `DISTINCT`) or
/// CTE. `false` for any other tree, a parse error's included. A `GROUP BY ALL`
/// leaves the grouping lists empty and is told by the node's aggregate handling,
/// which a bare select leaves standard.
fn bare_select(tree: &serde_json::Value) -> bool {
    let Some([statement]) = tree["statements"].as_array().map(Vec::as_slice) else {
        return false;
    };
    let node = &statement["node"];
    let empty = |field: &serde_json::Value| field.as_array().is_some_and(Vec::is_empty);
    node["type"] == "SELECT_NODE"
        && node["from_table"]["type"] == "EMPTY"
        && ["where_clause", "having", "qualify", "sample"]
            .iter()
            .all(|field| node[field].is_null())
        && ["group_expressions", "group_sets", "modifiers"]
            .iter()
            .all(|field| empty(&node[field]))
        && empty(&node["cte_map"]["map"])
        && node["aggregate_handling"] == "STANDARD_HANDLING"
}

/// The number of SQL statements DuckDB parses in `sql`, or `0` when DuckDB
/// cannot parse it (a parse error, or a string DuckDB's C API cannot take
/// because it holds a NUL). It asks DuckDB's own parser through the `duckdb`
/// crate arc already links, on a fresh in-memory database that binds and runs
/// nothing: `duckdb_extract_statements` splits a query into statements, and this
/// reads only the count it returns. No extracted statement is prepared, bound or
/// executed, so a condition carrying `DROP TABLE orders` after a `;` is counted,
/// never run, by this check. A parse error and a statement count share one
/// return, `usize`: [`one_statement`] admits only a `1` and refuses both a `0`
/// and a count above one, with a distinct message for each, so the two need not
/// be told apart by the type.
fn duckdb_statement_count(sql: &str) -> usize {
    use duckdb::ffi;
    // A NUL byte cannot reach DuckDB's C API, so such a string cannot be parsed
    // into statements here; it counts `0`, which the caller refuses.
    let Ok(query) = std::ffi::CString::new(sql) else {
        return 0;
    };
    // SAFETY: `db` and `con` are null until DuckDB fills them and are checked
    // for success before use; each is destroyed exactly once, in reverse order
    // of creation, before returning. The connection is in-memory, and the only
    // call made on it is `duckdb_extract_statements`, which parses the query and
    // does not prepare, bind or execute any statement in it.
    unsafe {
        let mut db: ffi::duckdb_database = std::ptr::null_mut();
        if ffi::duckdb_open(std::ptr::null(), &mut db) != ffi::DuckDBSuccess {
            ffi::duckdb_close(&mut db);
            return 0;
        }
        let mut con: ffi::duckdb_connection = std::ptr::null_mut();
        if ffi::duckdb_connect(db, &mut con) != ffi::DuckDBSuccess {
            ffi::duckdb_disconnect(&mut con);
            ffi::duckdb_close(&mut db);
            return 0;
        }
        let mut extracted: ffi::duckdb_extracted_statements = std::ptr::null_mut();
        // `duckdb_extract_statements` returns 0 on a parse error, else the
        // number of statements it split the query into.
        let count = ffi::duckdb_extract_statements(con, query.as_ptr(), &mut extracted);
        ffi::duckdb_destroy_extracted(&mut extracted);
        ffi::duckdb_disconnect(&mut con);
        ffi::duckdb_close(&mut db);
        count as usize
    }
}

/// Whether a step of the protocol at `dir` makes the table `on`, as `arc run`
/// reads what each step makes. A table name matches in any case, as DuckDB's
/// does; a file a step writes is not a table.
fn made_by_a_step(dir: &Path, on: &str) -> Result<()> {
    made_by_a_step_before(dir, on, None)
}

/// [`made_by_a_step`], counting only the steps before the step named `before`
/// when one is named: a step rewritten in place reads only what the steps ahead
/// of it make, not its own table or a later step's.
fn made_by_a_step_before(dir: &Path, on: &str, before: Option<&str>) -> Result<()> {
    let manifest = Manifest::load(dir)?;
    let graph = crate::asset::AssetGraph::build(&manifest, dir);
    for unreadable in &graph.unreadable {
        eprintln!("warning: {}", unreadable.warning());
    }
    let ahead: Vec<&str> = manifest
        .steps
        .iter()
        .map(|s| s.name.as_str())
        .take_while(|name| Some(*name) != before)
        .collect();
    let wanted = on.to_lowercase();
    let made = graph.steps.iter().any(|(name, assets)| {
        ahead.contains(&name.as_str())
            && assets.produces.contains(&wanted)
            && assets.declared_kind.get(&wanted) == Some(&crate::asset_kind::AssetKind::Table)
    });
    if !made {
        return Err(refused(match before {
            Some(step) => format!(
                "no step before it makes a table called `{on}`; a step rewritten as an \
                 operation reads a table a step ahead of `{step}` makes"
            ),
            None => format!(
                "no step of the protocol makes a table called `{on}`; an operation is applied \
                 to a table a step makes"
            ),
        }));
    }
    Ok(())
}

/// A request to record an operation that is refused before anything is written.
pub(crate) fn refused(message: String) -> Error {
    Error::Io(std::io::Error::new(
        std::io::ErrorKind::InvalidInput,
        message,
    ))
}

// --------------------------------------------------------------------- tests

#[cfg(test)]
mod tests {
    use super::*;

    /// A `models` that is a file and not a folder is refused when the folder is
    /// made, before any model is written, and the manifest and the file are left
    /// as they were.
    #[test]
    fn a_models_that_is_a_file_is_refused_where_the_folder_is_made() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path();
        let manifest = "name: p\nsteps: []\n";
        std::fs::write(dir.join(MANIFEST_FILENAME), manifest).unwrap();
        std::fs::write(dir.join("models"), "not a folder").unwrap();
        let step = RecordedStep {
            name: "kept".to_string(),
            sql: "SELECT 1".to_string(),
            provenance: "test".to_string(),
            description: None,
        };
        let error = record_step(dir, &step).expect_err("refused");
        assert!(
            matches!(&error, Error::Io(e) if e.kind() == std::io::ErrorKind::AlreadyExists),
            "not the refusal of making `models`: {error:?}"
        );
        assert_eq!(
            std::fs::read_to_string(dir.join(MANIFEST_FILENAME)).unwrap(),
            manifest
        );
        assert_eq!(
            std::fs::read_to_string(dir.join("models")).unwrap(),
            "not a folder"
        );
    }

    #[test]
    fn the_marker_is_read_from_the_first_line_only() {
        assert!(sql_is_generated(
            "-- generated: grid filter on tides\nSELECT 1"
        ));
        assert!(sql_is_generated(
            "  -- generated: indented marker\nSELECT 1"
        ));
        assert!(!sql_is_generated("SELECT 1\n-- generated: too late"));
        assert!(!sql_is_generated("-- a hand comment\nSELECT 1"));
        assert!(!sql_is_generated(""));
    }

    #[test]
    fn slugs_keep_safe_characters_and_degrade_to_step() {
        assert_eq!(filename_slug("filter_tides"), "filter_tides");
        assert_eq!(filename_slug("top-10 ports!"), "top-10_ports_");
        assert_eq!(filename_slug("///"), "step");
        assert_eq!(filename_slug(""), "step");
    }

    #[test]
    fn numbering_continues_from_the_highest_numbered_model() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(
            next_model_number(dir.path()),
            1,
            "an absent dir starts at 1"
        );

        std::fs::create_dir_all(dir.path().join("models")).unwrap();
        let models = dir.path().join("models");
        assert_eq!(next_model_number(&models), 1, "an empty dir starts at 1");

        std::fs::write(models.join("load_data.sql"), "SELECT 1").unwrap();
        assert_eq!(
            next_model_number(&models),
            1,
            "unnumbered models don't count"
        );

        std::fs::write(models.join("03_filter.sql"), "SELECT 1").unwrap();
        std::fs::write(models.join("01_seed.sql"), "SELECT 1").unwrap();
        assert_eq!(next_model_number(&models), 4, "continues past the highest");
    }

    #[test]
    fn model_contents_normalises_only_the_final_newline() {
        assert_eq!(
            model_contents("grid filter", "SELECT 1"),
            "-- generated: grid filter\nSELECT 1\n"
        );
        let terminated = model_contents("v", "SELECT 1\n");
        assert_eq!(terminated, "-- generated: v\nSELECT 1\n");
    }

    /// The read-back check holds each part of the recorded step on its own: a
    /// manifest that differs from the request in any one of them is refused,
    /// naming the part, and one that matches is not. No input reaches these
    /// refusals through `record_step` today, because the name and description
    /// gates refuse first, so the check is driven here with manifests built to
    /// disagree.
    #[test]
    fn reads_back_refuses_a_manifest_that_differs_from_the_request_in_any_part() {
        let manifest = |steps: &str| {
            Manifest::from_yaml_str(&format!("name: shop\nsteps:\n{steps}"))
                .expect("the manifest loads")
        };
        let first = "  - name: orders\n    sql: models/01_orders.sql\n";
        let step = RecordedStep {
            name: "big".to_string(),
            sql: "SELECT 1;".to_string(),
            provenance: "test".to_string(),
            description: Some("Keep the big ones".to_string()),
        };
        let sql = "models/02_big.sql";
        let recorded =
            "  - name: big\n    sql: models/02_big.sql\n    description: Keep the big ones\n";
        assert!(
            reads_back(&manifest(&format!("{first}{recorded}")), 1, &step, sql).is_ok(),
            "the manifest that carries exactly the request is refused"
        );

        for (what, steps, expected) in [
            (
                "another name",
                format!(
                    "{first}  - name: small\n    sql: models/02_big.sql\n    description: Keep the big ones\n"
                ),
                "(name)",
            ),
            (
                "another file",
                format!(
                    "{first}  - name: big\n    sql: models/03_big.sql\n    description: Keep the big ones\n"
                ),
                "(name)",
            ),
            (
                "two new steps",
                format!("{first}  - name: extra\n    sql: models/09_extra.sql\n{recorded}"),
                "(name)",
            ),
            ("no new step", first.to_string(), "(name)"),
            (
                "another description",
                format!(
                    "{first}  - name: big\n    sql: models/02_big.sql\n    description: Keep the small ones\n"
                ),
                "(description)",
            ),
            (
                "no description",
                format!("{first}  - name: big\n    sql: models/02_big.sql\n"),
                "(description)",
            ),
        ] {
            match reads_back(&manifest(&steps), 1, &step, sql) {
                Err(Error::EditTarget { path, .. }) => assert_eq!(path, expected, "{what}"),
                other => panic!("{what}: expected the {expected} refusal, got {other:?}"),
            }
        }

        let undescribed = RecordedStep {
            description: None,
            ..step.clone()
        };
        assert!(
            reads_back(
                &manifest(&format!(
                    "{first}  - name: big\n    sql: models/02_big.sql\n"
                )),
                1,
                &undescribed,
                sql
            )
            .is_ok(),
            "a step asked for with no description is refused when it reads back with none"
        );
        match reads_back(
            &manifest(&format!("{first}{recorded}")),
            1,
            &undescribed,
            sql,
        ) {
            Err(Error::EditTarget { path, .. }) => assert_eq!(path, "(description)"),
            other => panic!("a description nobody asked for: got {other:?}"),
        }
    }

    /// The read-back check is wired into the record path: a name or a
    /// description the gates would have refused, handed straight to the splice,
    /// reads back as something else and is refused by the check, naming the
    /// part, with the directory untouched.
    #[test]
    fn past_the_gates_a_step_that_does_not_read_back_is_refused_with_the_directory_untouched() {
        for (what, name, description, expected) in [
            ("a name holding ` #`", "big # draft", None, "(name)"),
            (
                "a description that spans lines",
                "big",
                Some("Keep the big ones\n      and no others"),
                "(description)",
            ),
        ] {
            let dir = tempfile::tempdir().expect("tempdir");
            let manifest = dir.path().join(MANIFEST_FILENAME);
            std::fs::write(
                &manifest,
                "name: shop\nsteps:\n  - name: orders\n    sql: models/01_orders.sql\n",
            )
            .unwrap();
            let step = RecordedStep {
                name: name.to_string(),
                sql: "SELECT 1;".to_string(),
                provenance: "test".to_string(),
                description: description.map(str::to_string),
            };
            match record_gated(dir.path(), &step) {
                Err(Error::EditTarget { path, .. }) => assert_eq!(path, expected, "{what}"),
                other => panic!("{what}: expected the {expected} refusal, got {other:?}"),
            }
            assert_eq!(
                std::fs::read_to_string(&manifest).unwrap(),
                "name: shop\nsteps:\n  - name: orders\n    sql: models/01_orders.sql\n",
                "{what}: the manifest changed"
            );
            assert!(
                !dir.path().join("models").exists(),
                "{what}: a model was written"
            );
        }
    }

    #[test]
    fn a_sql_step_gets_the_line_where_the_line_and_the_statement_parse() {
        for (sql, expected) in [
            // Each form of `SELECT`: bare, ended by a `;`, with a trailing comment,
            // a `WITH`, and a statement that opens with `FROM`.
            ("SELECT 1", "CREATE OR REPLACE TABLE \"t\" AS\nSELECT 1\n"),
            ("SELECT 1;", "CREATE OR REPLACE TABLE \"t\" AS\nSELECT 1;\n"),
            (
                "SELECT 1 -- one",
                "CREATE OR REPLACE TABLE \"t\" AS\nSELECT 1 -- one\n",
            ),
            (
                "WITH x AS (SELECT 1) SELECT * FROM x",
                "CREATE OR REPLACE TABLE \"t\" AS\nWITH x AS (SELECT 1) SELECT * FROM x\n",
            ),
            (
                "FROM orders SELECT id",
                "CREATE OR REPLACE TABLE \"t\" AS\nFROM orders SELECT id\n",
            ),
            // A final newline the statement has is the one it keeps.
            ("SELECT 1\n", "CREATE OR REPLACE TABLE \"t\" AS\nSELECT 1\n"),
            // DuckDB 2.0 parses `CREATE TABLE … AS DESCRIBE …` and `… AS SHOW TABLES`,
            // and runs them, so these get the line too.
            (
                "DESCRIBE orders",
                "CREATE OR REPLACE TABLE \"t\" AS\nDESCRIBE orders\n",
            ),
            (
                "SHOW TABLES\n",
                "CREATE OR REPLACE TABLE \"t\" AS\nSHOW TABLES\n",
            ),
            // A statement the line cannot go in front of is written as typed, with
            // one final newline: the line before it is a parser error.
            (
                "CREATE TABLE t2 AS SELECT 1",
                "CREATE TABLE t2 AS SELECT 1\n",
            ),
            (
                "UPDATE orders SET amount = 0",
                "UPDATE orders SET amount = 0\n",
            ),
            (
                "INSERT INTO orders VALUES (1)\n",
                "INSERT INTO orders VALUES (1)\n",
            ),
        ] {
            assert_eq!(
                sql_step_contents("t", sql).expect("the statement is recorded"),
                expected,
                "{sql:?}"
            );
        }
    }

    #[test]
    fn the_line_quotes_a_name_that_would_read_as_sql() {
        assert_eq!(
            sql_step_contents("a\"b c", "SELECT 1").unwrap(),
            "CREATE OR REPLACE TABLE \"a\"\"b c\" AS\nSELECT 1\n"
        );
    }

    #[test]
    fn a_statement_written_as_typed_never_opens_with_the_generated_line() {
        for sql in [
            "-- generated: mine\nUPDATE orders SET amount = 0",
            "  -- generated: mine\nINSERT INTO orders VALUES (1)",
        ] {
            let refusal = sql_step_contents("t", sql)
                .expect_err("refused")
                .to_string();
            assert!(refusal.contains("-- generated:"), "{sql:?}: {refusal}");
        }
        // A `SELECT`'s file, and on DuckDB 2.0 a `DESCRIBE`'s, opens with the line arc
        // adds, so it never reads so.
        for sql in [
            "-- generated: mine\nSELECT 1",
            "-- generated: mine\nDESCRIBE orders",
        ] {
            let contents = sql_step_contents("t", sql).unwrap();
            assert!(!sql_is_generated(&contents), "{contents:?}");
        }
    }

    #[test]
    fn a_multi_line_provenance_is_refused() {
        match one_line("line one\nline two") {
            Err(Error::EditTarget { path, .. }) => assert_eq!(path, "(provenance)"),
            other => panic!("expected EditTarget, got {other:?}"),
        }
    }

    #[test]
    fn names_that_would_not_read_back_as_themselves_are_refused() {
        for hostile in [
            "",                      // nothing to record
            "x\n    timeout_sec: 1", // field injection
            "x\n  - name: injected", // step injection
            "x\ry",                  // carriage return is a break too
            "x\ty",                  // tab is a control character
            "top10 # draft",         // '#' silently truncates
            "a: b",                  // ':' opens a mapping
            " padded",               // YAML drops the padding
            "padded ",               // ... on either side
            "- item",                // leading indicator
            "[list]",                // leading indicator
            "*anchor",               // leading indicator
        ] {
            match valid_step_name(hostile) {
                Err(Error::EditTarget { path, .. }) => assert_eq!(path, "(name)", "{hostile:?}"),
                other => panic!("expected {hostile:?} refused, got {other:?}"),
            }
        }
    }

    #[test]
    fn plain_names_pass_the_gate() {
        for plain in ["filter_tides", "top-10 ports", "dover", "Reprise 2", "café"] {
            assert!(valid_step_name(plain).is_ok(), "{plain:?} should pass");
        }
    }

    #[test]
    fn rollback_removes_the_model_and_a_directory_this_promotion_created() {
        let dir = tempfile::tempdir().unwrap();
        let models = dir.path().join("models");
        std::fs::create_dir_all(&models).unwrap();
        let model = models.join("01_x.sql");
        std::fs::write(&model, "SELECT 1;").unwrap();

        remove_orphan_model(&model, &models, true);
        assert!(
            !models.exists(),
            "a created dir is taken back out with the model"
        );
    }

    #[test]
    fn rollback_leaves_a_pre_existing_models_directory_in_place() {
        let dir = tempfile::tempdir().unwrap();
        let models = dir.path().join("models");
        std::fs::create_dir_all(&models).unwrap();
        let model = models.join("01_x.sql");
        std::fs::write(&model, "SELECT 1;").unwrap();

        remove_orphan_model(&model, &models, false);
        assert!(!model.exists(), "the orphan model is removed");
        assert!(
            models.exists(),
            "a directory the promotion found is not its to remove"
        );
    }

    #[test]
    fn rollback_never_takes_out_a_directory_something_else_now_occupies() {
        let dir = tempfile::tempdir().unwrap();
        let models = dir.path().join("models");
        std::fs::create_dir_all(&models).unwrap();
        let model = models.join("01_x.sql");
        std::fs::write(&model, "SELECT 1;").unwrap();
        let bystander = models.join("theirs.sql");
        std::fs::write(&bystander, "SELECT 2;").unwrap();

        remove_orphan_model(&model, &models, true);
        assert!(!model.exists(), "the orphan model is removed");
        assert!(bystander.exists(), "the bystander survives");
        assert!(models.exists(), "a non-empty directory is left standing");
    }

    // ------------------------------------------------------- the catalogue

    /// `text` is one sentence: it opens with a capital, ends at its one full
    /// stop, and holds no line break. The panel prints it on its own line.
    fn is_one_sentence(text: &str) -> bool {
        let Some(body) = text.strip_suffix('.') else {
            return false;
        };
        text.chars().next().is_some_and(char::is_uppercase)
            && !text.contains('\n')
            && !body.contains(['.', '?', '!'])
    }

    #[test]
    fn the_sentence_check_refuses_what_is_not_one_sentence() {
        assert!(is_one_sentence("The table whose rows are kept."));
        for not_one in [
            "",
            "the table.",
            "The table",
            "The table. The rows.",
            "The table\nwhose rows.",
            "Is it? Yes.",
        ] {
            assert!(
                !is_one_sentence(not_one),
                "{not_one:?} was read as one sentence"
            );
        }
    }

    #[test]
    fn every_long_name_is_lower_case_hyphenated_and_appears_once() {
        let mut seen = std::collections::BTreeSet::new();
        for op in operations() {
            assert!(
                !op.long_name.is_empty()
                    && op
                        .long_name
                        .chars()
                        .all(|c| c.is_ascii_lowercase() || c == '-'),
                "`{}` is not a lower case, hyphenated long name",
                op.long_name
            );
            assert!(
                seen.insert(op.long_name),
                "`{}` is held twice, so a lookup could not tell them apart",
                op.long_name
            );
            assert!(
                is_one_sentence(op.summary),
                "`{}` has no one-sentence summary: {:?}",
                op.long_name,
                op.summary
            );
        }
    }

    /// The name of every operation and every operator this build describes.
    fn described_names() -> Vec<&'static str> {
        operations()
            .iter()
            .map(|op| op.long_name)
            .chain(crate::operator::catalog_names())
            .collect()
    }

    /// The kinds a role may be of: the five kinds of asset arc records, a column,
    /// and `any`, for a role whose kind each value decides.
    const ROLE_KINDS: [&str; 7] = [
        "table",
        "file",
        "directory",
        "pattern",
        "remote",
        "column",
        "any",
    ];

    // Every description, of an operation or of an operator, is read the same way
    // by a caller: the same five keys (and an operation's `stage`, `title`,
    // `sentence` and `aliases`, or an operator's `wraps` and `example`), and each role in `reads` and `writes` named
    // once, of a kind arc knows, with a sentence to print, an `of` that points back
    // at an earlier read that holds columns, and `min_items` on a list alone. An
    // operation reads nothing, or reads first one required table called `table`,
    // which `on` fills; an operator may read nothing.
    #[test]
    fn every_description_names_each_role_once_in_the_one_shape() {
        for name in described_names() {
            let description =
                describe(name).unwrap_or_else(|| panic!("`{name}` is held but has no description"));
            let mut keys: Vec<&str> = description
                .as_object()
                .expect("a description is an object")
                .keys()
                .map(String::as_str)
                .collect();
            keys.sort_unstable();
            // An operation's description adds its stage and the catalogue's
            // words to the five, and an operator's adds `wraps` and `example`.
            let expected: &[&str] = if operation(name).is_some() {
                &[
                    "aliases",
                    "long_name",
                    "parameters",
                    "reads",
                    "sentence",
                    "stage",
                    "summary",
                    "title",
                    "writes",
                ]
            } else {
                &[
                    "example",
                    "long_name",
                    "parameters",
                    "reads",
                    "summary",
                    "wraps",
                    "writes",
                ]
            };
            assert_eq!(
                keys, expected,
                "`{name}`: the description holds a key the shape does not name:\n{description}"
            );
            assert_eq!(description["long_name"], name, "`{name}`: {description}");
            assert!(
                description["summary"].as_str().is_some_and(is_one_sentence),
                "`{name}` has no one-sentence summary: {}",
                description["summary"]
            );
            assert_eq!(
                description["parameters"]["type"], "object",
                "`{name}`: `parameters` is not an object schema"
            );

            let reads = description["reads"].as_array().expect("`reads` is a list");
            let writes = description["writes"]
                .as_array()
                .expect("`writes` is a list");
            if operation(name).is_some()
                && let Some(first) = reads.first()
            {
                assert_eq!(
                    (
                        &first["name"],
                        &first["kind"],
                        &first["list"],
                        &first["required"]
                    ),
                    (
                        &serde_json::json!("table"),
                        &serde_json::json!("table"),
                        &serde_json::json!(false),
                        &serde_json::json!(true),
                    ),
                    "`{name}` is an operation that reads, and its first role is not one \
                     required table called `table`: {first}"
                );
            }
            for (direction, roles) in [("reads", reads), ("writes", writes)] {
                let mut seen: Vec<&str> = Vec::new();
                for role in roles {
                    let role_name = role["name"].as_str().expect("a role has a name");
                    let kind = role["kind"].as_str().expect("a role has a kind");
                    let list = role["list"].as_bool().expect("`list` is a boolean");
                    assert!(
                        role["required"].is_boolean(),
                        "`{name}` {direction} `{role_name}`: `required` is not a boolean"
                    );
                    assert!(
                        ROLE_KINDS.contains(&kind),
                        "`{name}` {direction} `{role_name}` has kind `{kind}`, which arc does not know"
                    );
                    assert!(
                        !seen.contains(&role_name),
                        "`{name}` {direction} `{role_name}` twice"
                    );
                    assert!(
                        role["description"].as_str().is_some_and(is_one_sentence),
                        "`{name}` {direction} `{role_name}`, which has no one-sentence description: {}",
                        role["description"]
                    );
                    let mut expected = vec!["description", "kind", "list", "name", "required"];
                    if kind == "column" {
                        expected.push("of");
                    }
                    if list {
                        expected.push("min_items");
                    }
                    expected.sort_unstable();
                    let mut held: Vec<&str> = role
                        .as_object()
                        .expect("a role is an object")
                        .keys()
                        .map(String::as_str)
                        .collect();
                    held.sort_unstable();
                    assert_eq!(
                        held, expected,
                        "`{name}` {direction} `{role_name}`: `of` belongs on a column alone and \
                         `min_items` on a list alone:\n{role}"
                    );
                    if kind == "column" {
                        let of = role["of"].as_str().expect("`of` is a string");
                        assert!(
                            reads
                                .iter()
                                .take_while(|r| *r != role)
                                .any(|r| r["name"] == of
                                    && ["table", "file"]
                                        .contains(&r["kind"].as_str().unwrap_or(""))),
                            "`{name}` {direction} the column `{role_name}` `of` `{of}`, which is no \
                             earlier read of a table or a file"
                        );
                    }
                    seen.push(role_name);
                }
            }
        }
    }

    // One lookup answers for both catalogues, so a name held in both would be
    // answered as the operation and the operator would never be described.
    #[test]
    fn no_operation_is_called_what_an_operator_is_called() {
        for op in operations() {
            assert!(
                !crate::operator::catalog_names().contains(&op.long_name)
                    && crate::operator::with_schema(op.long_name).is_none(),
                "`{}` is the long name of an operation and the name of an operator, so \
                 describing it can answer for only one of them",
                op.long_name
            );
        }
    }

    #[test]
    fn an_operation_is_found_by_its_exact_long_name_and_no_other_spelling() {
        assert_eq!(
            operation(FILTER_ROWS).map(|op| op.long_name),
            Some(FILTER_ROWS)
        );
        for near_miss in ["", "Filter-Rows", "filter", "filter-rows ", "filter_rows"] {
            assert!(
                operation(near_miss).is_none(),
                "`{near_miss}` was found as if it were `{FILTER_ROWS}`"
            );
        }
    }

    #[test]
    fn a_description_extends_the_listing_with_what_it_reads_and_writes_and_its_schema() {
        let op = operation(FILTER_ROWS).expect("the filter is held");
        let listing = op.listing();
        let description = op.description();

        assert_eq!(listing["long_name"], FILTER_ROWS);
        assert_eq!(description["long_name"], listing["long_name"]);
        assert_eq!(description["summary"], listing["summary"]);
        assert_eq!(listing["summary"], op.summary);
        assert_eq!(
            description["reads"],
            serde_json::json!([
                {
                    "name": "table",
                    "kind": "table",
                    "list": false,
                    "required": true,
                    "description": op.reads[0].description,
                },
                {
                    "name": "column",
                    "kind": "column",
                    "list": false,
                    "required": false,
                    "of": "table",
                    "description": op.reads[1].description,
                },
            ]),
            "the filter reads a table, then a column of that table"
        );
        assert_eq!(
            description["writes"],
            serde_json::json!([
                {
                    "name": "out",
                    "kind": "table",
                    "list": false,
                    "required": true,
                    "description": STEP_TABLE.description,
                },
            ]),
            "the filter writes the one table its step makes"
        );
        assert_eq!(description["parameters"], filter_rows_parameters());
        assert_eq!(describe(FILTER_ROWS), Some(description));
    }

    #[test]
    fn the_filter_takes_one_required_condition_and_no_other_key() {
        let schema = filter_rows_parameters();
        let where_ = &schema["properties"]["where"];

        assert_eq!(
            schema["required"],
            serde_json::json!(["where"]),
            "`where` is the one required parameter"
        );
        assert_eq!(
            schema["additionalProperties"],
            serde_json::json!(false),
            "the schema is closed to any other key"
        );
        assert_eq!(
            schema["properties"].as_object().map(|p| p.len()),
            Some(1),
            "`where` is the one parameter; the column is not an argument"
        );
        assert_eq!(where_["type"], "string", "`where` is a string");
        assert_eq!(
            where_["x-kind"], "condition",
            "`where` does not say its value is a condition"
        );
        assert!(
            where_["description"]
                .as_str()
                .is_some_and(|d| is_one_sentence(d.split_inclusive(". ").next().unwrap().trim())),
            "`where` has no description whose first sentence the panel can print: {where_}"
        );
        for constraint in ["enum", "pattern"] {
            assert!(
                where_.get(constraint).is_none(),
                "`where` holds `{constraint}`, which would hold the condition to it: {where_}"
            );
        }
    }

    #[test]
    fn the_condition_offers_six_comparisons_by_word_and_sign_in_order() {
        let schema = filter_rows_parameters();
        assert_eq!(
            schema["properties"]["where"]["x-comparisons"],
            serde_json::json!([
                { "word": "is", "sign": "=" },
                { "word": "is not", "sign": "!=" },
                { "word": "over", "sign": ">" },
                { "word": "under", "sign": "<" },
                { "word": "between", "sign": "between" },
                { "word": "is null", "sign": "is null" },
            ]),
            "the comparisons offered, in order, as a word and a sign"
        );
    }

    #[test]
    fn the_sort_takes_one_required_order_and_no_other_key() {
        let schema = sort_rows_parameters();
        let order_by = &schema["properties"]["order_by"];

        assert_eq!(
            schema["required"],
            serde_json::json!(["order_by"]),
            "`order_by` is the one required parameter"
        );
        assert_eq!(
            schema["additionalProperties"],
            serde_json::json!(false),
            "the schema is closed to any other key"
        );
        assert_eq!(
            schema["properties"].as_object().map(|p| p.len()),
            Some(1),
            "`order_by` is the one parameter; the column is not an argument"
        );
        assert_eq!(order_by["type"], "string", "`order_by` is a string");
        assert_eq!(
            order_by["x-kind"], "order",
            "`order_by` does not say its value is an order"
        );
        assert!(
            order_by["description"]
                .as_str()
                .is_some_and(|d| !d.trim().is_empty()),
            "`order_by` has no description: {order_by}"
        );
        // Described by its key, recorded as written: no `title`, and nothing that
        // would hold the order to a column or to the directions listed.
        for absent in ["title", "enum", "pattern", "x-comparisons"] {
            assert!(
                order_by.get(absent).is_none(),
                "`order_by` holds `{absent}`, which it must not: {order_by}"
            );
        }
    }

    #[test]
    fn the_order_offers_two_directions_by_word_and_sign_in_order() {
        let schema = sort_rows_parameters();
        assert_eq!(
            schema["properties"]["order_by"]["x-directions"],
            serde_json::json!([
                { "word": "ascending", "sign": "asc" },
                { "word": "descending", "sign": "desc" },
            ]),
            "the directions offered, in order, as a word and a sign"
        );
    }

    #[test]
    fn the_hide_takes_one_required_column_and_no_other_key() {
        let schema = hide_column_parameters();
        let column = &schema["properties"]["column"];

        assert_eq!(
            schema["required"],
            serde_json::json!(["column"]),
            "`column` is not the one required parameter"
        );
        assert_eq!(
            schema["additionalProperties"],
            serde_json::json!(false),
            "the schema is open to a key it does not name"
        );
        assert_eq!(
            schema["properties"].as_object().map(|p| p.len()),
            Some(1),
            "the schema takes a parameter besides `column`"
        );
        assert_eq!(column["type"], "string", "`column` is not a string");
        assert_eq!(
            column["x-kind"], "column",
            "`column` does not say its value is a column name"
        );
        assert!(
            column["description"]
                .as_str()
                .is_some_and(|d| !d.trim().is_empty()),
            "`column` has no description: {column}"
        );
    }

    #[test]
    fn a_column_is_written_bare_only_when_duckdb_reads_it_bare_as_that_column() {
        // A plain name DuckDB reads bare as the column is written bare.
        assert_eq!(column_ident("amount"), "amount");
        assert_eq!(column_ident("big_amount"), "big_amount");
        // A reserved word, a name holding a space or a `"`, and one opening with a
        // digit are quoted, each `"` doubled. Writing any of them bare reddens this.
        assert_eq!(column_ident("order"), "\"order\"");
        assert_eq!(column_ident("my col"), "\"my col\"");
        assert_eq!(column_ident("a\"b"), "\"a\"\"b\"");
        assert_eq!(column_ident("1st"), "\"1st\"");
        // A plain word DuckDB parses as something other than a column — a
        // constant — is quoted too, so it is read as the column it names.
        assert_eq!(column_ident("true"), "\"true\"");
    }

    #[test]
    fn the_hide_writes_the_column_into_an_exclude_of_every_column() {
        let arguments = arguments(serde_json::json!({ "column": "note" }));
        let recording = Recording {
            name: "no_note",
            on: "orders",
            reads: &Reads::default(),
            arguments: &arguments,
        };
        assert_eq!(
            hide_column_sql(&recording),
            "CREATE OR REPLACE TABLE \"no_note\" AS\nSELECT * EXCLUDE (note)\nFROM orders;\n"
        );
    }

    #[test]
    fn an_empty_or_blank_column_is_refused_naming_the_argument_and_the_operation() {
        let op = operation(HIDE_COLUMN).unwrap();
        for blank in ["", " "] {
            let err = op
                .admit(&arguments(serde_json::json!({ "column": blank })))
                .unwrap_err()
                .to_string();
            assert!(
                err.contains("the column `column` of `hide-column` is empty or blank"),
                "{blank:?} was refused with another message: {err}"
            );
        }
        assert!(
            op.admit(&arguments(serde_json::json!({ "column": "note" })))
                .is_ok(),
            "a column with a name was refused"
        );
    }

    #[test]
    fn every_column_argument_says_whether_it_names_a_column_of_a_read_or_a_new_one() {
        let mut seen = 0;
        for op in CATALOGUE {
            let tables: Vec<&str> = op
                .reads
                .iter()
                .filter(|role| role.kind == "table")
                .map(|role| role.name)
                .collect();
            let schema = (op.parameters)();
            let properties = schema["properties"].as_object().expect("properties");
            let mut check_column = |at: String, shape: &serde_json::Value| {
                if shape["x-kind"] != "column" {
                    return;
                }
                seen += 1;
                match (shape.get("x-of"), shape.get("x-new")) {
                    (Some(of), None) => {
                        let of = of.as_array().expect("`x-of` is a list");
                        assert!(!of.is_empty(), "{at} has an empty `x-of`");
                        for role in of {
                            assert!(
                                role.as_str().is_some_and(|r| tables.contains(&r)),
                                "{at} names {role} in `x-of`, which is no table it reads"
                            );
                        }
                    }
                    (None, Some(new)) => {
                        assert_eq!(new, true, "{at} has an `x-new` other than `true`");
                    }
                    (of, new) => panic!(
                        "{at} needs exactly one of `x-of` and `x-new`, and has {of:?} and {new:?}"
                    ),
                }
            };
            for (key, property) in properties {
                let shape = if property["type"] == "array" {
                    &property["items"]
                } else {
                    property
                };
                if shape["type"] == "object"
                    && let Some(nested) = shape["properties"].as_object()
                {
                    for (field, nested_prop) in nested {
                        check_column(
                            format!("`{}`'s `{key}[].{field}`", op.long_name),
                            nested_prop,
                        );
                    }
                } else {
                    check_column(format!("`{}`'s `{key}`", op.long_name), shape);
                }
            }
        }
        assert_eq!(seen, 46, "the column arguments the catalogue holds changed");
        let new_ones = |op: &str| -> Vec<String> {
            let schema = (operation(op).unwrap().parameters)();
            schema["properties"]
                .as_object()
                .unwrap()
                .iter()
                .filter(|(_, p)| p["x-new"] == true)
                .map(|(k, _)| k.clone())
                .collect()
        };
        assert_eq!(new_ones(RENAME_COLUMN), ["to"]);
        assert_eq!(new_ones(DERIVE_COLUMN), ["column"]);
        assert_eq!(new_ones(SAMPLE_ROWS), ["split_column"]);
        assert_eq!(new_ones(NUMBER_ROWS), ["column"]);
        assert_eq!(new_ones(EXPAND_ROWS), ["into"]);
        assert!(new_ones(HIDE_COLUMN).is_empty());
        assert!(new_ones(FILL_ROWS).is_empty());
        assert!(new_ones(PATCH_ROWS).is_empty());
    }

    #[test]
    fn the_rename_takes_a_required_column_and_to_and_no_other_key() {
        let schema = rename_column_parameters();

        assert_eq!(
            schema["required"],
            serde_json::json!(["column", "to"]),
            "`column` and `to` are not the required parameters"
        );
        assert_eq!(
            schema["additionalProperties"],
            serde_json::json!(false),
            "the schema is open to a key it does not name"
        );
        assert_eq!(
            schema["properties"].as_object().map(|p| p.len()),
            Some(2),
            "the schema takes a parameter besides `column` and `to`"
        );
        for key in ["column", "to"] {
            let property = &schema["properties"][key];
            assert_eq!(property["type"], "string", "`{key}` is not a string");
            assert_eq!(
                property["x-kind"], "column",
                "`{key}` does not say its value is a column name"
            );
            assert!(
                property["description"]
                    .as_str()
                    .is_some_and(|d| !d.trim().is_empty()),
                "`{key}` has no description: {property}"
            );
        }
    }

    #[test]
    fn the_rename_copies_the_table_then_renames_the_column_with_an_alter() {
        let arguments = arguments(serde_json::json!({ "column": "note", "to": "order" }));
        let recording = Recording {
            name: "relabelled",
            on: "orders",
            reads: &Reads::default(),
            arguments: &arguments,
        };
        assert_eq!(
            rename_column_sql(&recording),
            "BEGIN TRANSACTION;\nCREATE OR REPLACE TABLE \"relabelled\" AS\nSELECT *\nFROM orders;\nALTER TABLE \"relabelled\" RENAME COLUMN note TO \"order\";\nCOMMIT;\n"
        );
    }

    #[test]
    fn an_empty_or_blank_new_name_is_refused_naming_the_argument_and_the_operation() {
        let op = operation(RENAME_COLUMN).unwrap();
        for blank in ["", " "] {
            let err = op
                .admit(&arguments(
                    serde_json::json!({ "column": "note", "to": blank }),
                ))
                .unwrap_err()
                .to_string();
            assert!(
                err.contains("the column `to` of `rename-column` is empty or blank"),
                "{blank:?} was refused with another message: {err}"
            );
        }
        assert!(
            op.admit(&arguments(
                serde_json::json!({ "column": "note", "to": "label" })
            ))
            .is_ok(),
            "a rename to a name was refused"
        );
    }

    #[test]
    fn the_derive_takes_a_required_column_and_expression_and_no_other_key() {
        let schema = derive_column_parameters();

        assert_eq!(
            schema["required"],
            serde_json::json!(["column", "expression"]),
            "`column` and `expression` are not the required parameters"
        );
        assert_eq!(
            schema["additionalProperties"],
            serde_json::json!(false),
            "the schema is open to a key it does not name"
        );
        assert_eq!(
            schema["properties"].as_object().map(|p| p.len()),
            Some(2),
            "the schema takes a parameter besides `column` and `expression`"
        );
        for (key, kind) in [("column", "column"), ("expression", "expression")] {
            let property = &schema["properties"][key];
            assert_eq!(property["type"], "string", "`{key}` is not a string");
            assert_eq!(property["x-kind"], kind, "`{key}` is not marked a {kind}");
            assert!(
                property["description"]
                    .as_str()
                    .is_some_and(|d| !d.trim().is_empty()),
                "`{key}` has no description: {property}"
            );
        }
        assert!(
            schema["properties"]["column"]["description"]
                .as_str()
                .is_some_and(|d| d.contains("new column")),
            "`column` does not say it names the new column"
        );
    }

    #[test]
    fn the_derive_adds_the_expression_under_a_temporary_name_then_renames_it_with_an_alter() {
        let arguments = arguments(serde_json::json!({
            "column": "order",
            "expression": "amount * 2",
        }));
        let recording = Recording {
            name: "doubled_orders",
            on: "orders",
            reads: &Reads::default(),
            arguments: &arguments,
        };
        assert_eq!(
            derive_column_sql(&recording),
            "BEGIN TRANSACTION;\nCREATE OR REPLACE TABLE \"doubled_orders\" AS\nSELECT *, amount * 2 AS __arc_derived\nFROM orders;\nALTER TABLE \"doubled_orders\" RENAME COLUMN __arc_derived TO \"order\";\nCOMMIT;\n"
        );
    }

    #[test]
    fn an_expression_duckdb_reads_as_one_item_of_a_bare_select_is_admitted() {
        let op = operation(DERIVE_COLUMN).unwrap();
        for expression in [
            "amount * 2",
            "upper(note)",
            "CASE WHEN amount > 100 THEN 'big' ELSE 'small' END",
            "regexp_replace(note, 'a', 'b')",
            "EXISTS (SELECT * FROM orders)", // a star inside a subquery reads its own FROM
            "count(*) OVER ()",              // `count(*)` holds no star
        ] {
            let admitted = op.admit(&arguments(
                serde_json::json!({ "column": "derived", "expression": expression }),
            ));
            assert!(admitted.is_ok(), "{expression:?} was refused: {admitted:?}");
        }
    }

    #[test]
    fn what_is_not_one_expression_is_refused_naming_the_argument() {
        let op = operation(DERIVE_COLUMN).unwrap();
        for expression in [
            "1 FROM orders",              // a select that reads a table
            "amount; DROP TABLE orders",  // a second statement
            "1) FROM orders WHERE (1",    // parentheses that close around the step
            "",                           // nothing at all
            "amount, note",               // two items
            "amount * 2 -- double",       // a comment that swallows the alias
            "amount AS __arc_probe -- c", // the alias supplied by the caller
            "1 UNION SELECT 2",           // a set operation, not a select
            "amount ORDER BY 1",          // a modifier
            "*",
            "orders.*",
            "* EXCLUDE (amount)",
            "* REPLACE (0 AS amount)",
            "COLUMNS(*)",
            "coalesce(COLUMNS('amount|id'), 0)",
            "unnest([1, 2])",
            "ALL 1", // the select's own `ALL`, which does not parse after the step's `*,`
        ] {
            let err = op
                .admit(&arguments(
                    serde_json::json!({ "column": "derived", "expression": expression }),
                ))
                .expect_err(expression)
                .to_string();
            assert!(
                err.contains("`expression`"),
                "{expression:?}: the refusal does not name the argument: {err}"
            );
        }
    }

    #[test]
    fn an_expression_that_is_not_one_is_refused_in_the_expression_wording() {
        let err = probed(DERIVE_COLUMN, "expression", EXPRESSION, "amount, note")
            .unwrap_err()
            .to_string();
        assert!(
            err.contains(
                "the expression `expression` of `derive-column` is not one SQL expression"
            ),
            "{err}"
        );
    }

    #[test]
    fn a_second_statement_in_an_expression_keeps_the_wording_a_clause_gives_it() {
        for expression in ["amount; SELECT 2", "amount; DROP TABLE orders"] {
            let err = probed(DERIVE_COLUMN, "expression", EXPRESSION, expression)
                .unwrap_err()
                .to_string();
            assert!(
                err.contains(
                    "the expression `expression` holds a `;` outside a string or a comment, \
                     which would end the step's statement and begin another"
                ),
                "{expression:?}: {err}"
            );
        }
    }

    #[test]
    fn a_star_or_an_unnest_is_refused_saying_what_it_would_do_to_the_step() {
        for (expression, reason) in [
            ("*", "expands to several columns"),
            ("orders.*", "expands to several columns"),
            ("* EXCLUDE (amount)", "expands to several columns"),
            ("* REPLACE (0 AS amount)", "expands to several columns"),
            ("COLUMNS(*)", "expands to several columns"),
            (
                "coalesce(COLUMNS('amount|id'), 0)",
                "expands to several columns",
            ),
            ("concat(*COLUMNS(*))", "expands to several columns"),
            ("unnest([1, 2])", "changes the number of rows"),
            ("UNLIST([1, 2]) + 1", "changes the number of rows"),
            (
                "generate_subscripts([1, 2], 1)",
                "changes the number of rows",
            ),
        ] {
            let err = probed(DERIVE_COLUMN, "expression", EXPRESSION, expression)
                .unwrap_err()
                .to_string();
            assert!(
                err.contains(&format!(
                    "the expression `expression` of `derive-column` {reason}"
                )),
                "{expression:?} was refused with another message: {err}"
            );
        }
    }

    #[test]
    fn a_type_duckdb_reads_as_the_one_type_of_a_cast_is_admitted() {
        let op = operation(CAST_COLUMN).unwrap();
        for type_name in ["VARCHAR", "DECIMAL(10, 2)", "INTEGER[]"] {
            let admitted = op.admit(&arguments(
                serde_json::json!({ "column": "amount", "type": type_name }),
            ));
            assert!(admitted.is_ok(), "{type_name:?} was refused: {admitted:?}");
        }
    }

    #[test]
    fn what_is_not_one_type_is_refused_naming_the_argument() {
        let op = operation(CAST_COLUMN).unwrap();
        for type_name in [
            "INTEGER) AS x, (1",
            "INTEGER; DROP TABLE orders",
            "",
            "INTEGER) AS __arc_probe -- c",
            "INTEGER) -- c",
            "INTEGER)::DECIMAL(10,2",
            "INTEGER)::VARCHAR::DECIMAL(10,2",
            "INTEGER)::VARCHAR(1",
        ] {
            let err = op
                .admit(&arguments(
                    serde_json::json!({ "column": "amount", "type": type_name }),
                ))
                .expect_err(type_name)
                .to_string();
            assert!(
                err.contains("`type`"),
                "{type_name:?}: the refusal does not name the argument: {err}"
            );
        }
    }

    #[test]
    fn the_summary_takes_a_required_aggregates_an_optional_group_by_and_no_other_key() {
        let schema = summarise_rows_parameters();

        assert_eq!(
            schema["required"],
            serde_json::json!(["aggregates"]),
            "`aggregates` is not the one required parameter"
        );
        assert_eq!(
            schema["additionalProperties"],
            serde_json::json!(false),
            "the schema is open to a key it does not name"
        );
        assert_eq!(
            schema["properties"].as_object().map(|p| p.len()),
            Some(2),
            "the schema takes a parameter besides `aggregates` and `group_by`"
        );
        for key in ["aggregates", "group_by"] {
            let property = &schema["properties"][key];
            assert_eq!(property["type"], "string", "`{key}` is not a string");
            assert_eq!(
                property["x-kind"], "select-list",
                "`{key}` is not marked a select list"
            );
            assert!(
                property["description"]
                    .as_str()
                    .is_some_and(|d| d.contains("select list") && d.contains("alias")),
                "`{key}` does not say it is a select list that may carry aliases: {property}"
            );
        }
        assert!(
            schema["properties"]["group_by"]["description"]
                .as_str()
                .is_some_and(|d| d.contains("GROUP BY 1, 2") && d.contains("GROUP BY ()")),
            "`group_by` does not say how the step groups with and without it"
        );
    }

    #[test]
    fn the_summary_groups_by_the_places_of_its_group_by_or_by_nothing_without_one() {
        let grouped = arguments(serde_json::json!({
            "group_by": "amount > 100 AS big",
            "aggregates": "count(*) AS n",
        }));
        let recording = Recording {
            name: "order_counts",
            on: "orders",
            reads: &Reads::default(),
            arguments: &grouped,
        };
        assert_eq!(
            summarise_rows_sql(&recording),
            "CREATE OR REPLACE TABLE \"order_counts\" AS\nSELECT amount > 100 AS big, count(*) AS n\nFROM orders\nGROUP BY 1;\n"
        );
        let whole = arguments(serde_json::json!({ "aggregates": "count(*) AS n" }));
        let recording = Recording {
            name: "order_counts",
            on: "orders",
            reads: &Reads::default(),
            arguments: &whole,
        };
        assert_eq!(
            summarise_rows_sql(&recording),
            "CREATE OR REPLACE TABLE \"order_counts\" AS\nSELECT count(*) AS n\nFROM orders\nGROUP BY ();\n"
        );
        let two = arguments(serde_json::json!({
            "group_by": "amount > 100 AS big, concat(note, ',') AS tagged",
            "aggregates": "count(*) AS n",
        }));
        let recording = Recording {
            name: "order_counts",
            on: "orders",
            reads: &Reads::default(),
            arguments: &two,
        };
        assert!(
            summarise_rows_sql(&recording).contains("\nGROUP BY 1, 2;\n"),
            "a group_by of two items, one holding a comma in a string, is not grouped by two places"
        );
    }

    #[test]
    fn a_select_list_duckdb_reads_as_the_items_of_a_bare_select_is_admitted() {
        let op = operation(SUMMARISE_ROWS).unwrap();
        for (aggregates, group_by) in [
            ("count(*) AS n, sum(amount) AS total", None),
            ("count(*)", Some("note")),
            ("count(*) AS n", Some("amount > 100 AS big, note")),
            (
                "count(*) AS n",
                Some("date_trunc('month', DATE '2026-01-02') AS month"),
            ),
            ("max(amount) FILTER (WHERE id > 1) AS top", None),
            ("count(*) AS n", Some("(SELECT max(id) FROM orders) AS m")),
        ] {
            let mut given = serde_json::json!({ "aggregates": aggregates });
            if let Some(group_by) = group_by {
                given["group_by"] = group_by.into();
            }
            let admitted = op.admit(&arguments(given));
            assert!(
                admitted.is_ok(),
                "{aggregates:?} by {group_by:?} was refused: {admitted:?}"
            );
        }
    }

    #[test]
    fn what_is_not_one_select_list_is_refused_naming_the_argument() {
        let op = operation(SUMMARISE_ROWS).unwrap();
        for aggregates in [
            "count(*) FROM other",             // a select that reads a table
            "a UNION SELECT b",                // a set operation, not a select
            "count(*); DROP TABLE orders",     // a second statement
            "count(*) AS n -- all",            // a comment that swallows the sentinel item
            "",                                // nothing at all
            "count(*) AS n, 1 AS __arc_probe", // the sentinel supplied by the caller
            "*",                               // a star that widens the list to every column
            "count(*), orders.*",
            "COLUMNS('amount|id')",
            "unnest([1, 2]) AS u", // more rows for the summary
            "ALL count(*)", // the select's own `ALL`, which does not parse after a `group_by`
        ] {
            let err = op
                .admit(&arguments(serde_json::json!({ "aggregates": aggregates })))
                .expect_err(aggregates)
                .to_string();
            assert!(
                err.contains("`aggregates`"),
                "{aggregates:?}: the refusal does not name the argument: {err}"
            );
        }
        for group_by in ["big -- by size", "*", "unnest([1, 2])", "note FROM other"] {
            let err = op
                .admit(&arguments(serde_json::json!({
                    "aggregates": "count(*) AS n",
                    "group_by": group_by,
                })))
                .expect_err(group_by)
                .to_string();
            assert!(
                err.contains("`group_by`"),
                "{group_by:?}: the refusal does not name the argument: {err}"
            );
        }
    }

    #[test]
    fn a_constant_in_the_group_by_is_refused_naming_group_by() {
        let op = operation(SUMMARISE_ROWS).unwrap();
        for group_by in ["2", "'note'", "note, 2"] {
            let err = op
                .admit(&arguments(serde_json::json!({
                    "aggregates": "count(*) AS n",
                    "group_by": group_by,
                })))
                .expect_err(group_by)
                .to_string();
            assert!(
                err.contains(
                    "the select list `group_by` of `summarise-rows` holds a constant, \
                     a number or a string that is the same value for every row, not a column, \
                     so it groups nothing (alone, it would make the whole table one group)"
                ),
                "{group_by:?} was refused with another message: {err}"
            );
        }
        for group_by in ["note", "amount > 100 AS big", "amount + 0"] {
            let admitted = op.admit(&arguments(serde_json::json!({
                "aggregates": "count(*) AS n",
                "group_by": group_by,
            })));
            assert!(admitted.is_ok(), "{group_by:?} was refused: {admitted:?}");
        }
    }

    #[test]
    fn a_select_list_that_is_not_one_is_refused_in_the_select_list_wording() {
        for (list, reason) in [
            ("count(*) AS n -- all", "is not one SQL select list"),
            ("note, *", "has an item that expands to several columns"),
            ("unnest([1, 2])", "changes the number of rows"),
            (
                "generate_subscripts([1, 2], 1) AS i",
                "changes the number of rows",
            ),
        ] {
            let err = probed(SUMMARISE_ROWS, "group_by", SELECT_LIST, list)
                .unwrap_err()
                .to_string();
            assert!(
                err.contains(&format!(
                    "the select list `group_by` of `summarise-rows` {reason}"
                )),
                "{list:?} was refused with another message: {err}"
            );
        }
    }

    #[test]
    fn the_dedupe_takes_a_key_and_an_order_each_needing_the_other_and_no_other_key() {
        let schema = dedupe_rows_parameters();

        assert_eq!(
            schema.get("required"),
            None,
            "the dedupe requires an argument, where both are optional"
        );
        assert_eq!(
            schema["dependentRequired"],
            serde_json::json!({ "key": ["order_by"], "order_by": ["key"] }),
            "`key` and `order_by` do not each need the other"
        );
        assert_eq!(
            schema["additionalProperties"],
            serde_json::json!(false),
            "the schema is open to a key it does not name"
        );
        assert_eq!(schema["properties"]["key"]["x-kind"], "partition");
        assert_eq!(schema["properties"]["order_by"]["x-kind"], "order");
        assert_eq!(
            schema["properties"]["order_by"]["x-directions"],
            sort_rows_parameters()["properties"]["order_by"]["x-directions"],
            "the dedupe's order does not offer the directions a sort's does"
        );
    }

    #[test]
    fn the_dedupe_keeps_distinct_rows_or_the_first_of_each_key() {
        let whole = arguments(serde_json::json!({}));
        let recording = Recording {
            name: "unique_orders",
            on: "orders",
            reads: &Reads::default(),
            arguments: &whole,
        };
        assert_eq!(
            dedupe_rows_sql(&recording),
            "CREATE OR REPLACE TABLE \"unique_orders\" AS\nSELECT DISTINCT *\nFROM orders;\n"
        );
        let keyed = arguments(serde_json::json!({ "key": "note", "order_by": "amount desc" }));
        let recording = Recording {
            name: "unique_orders",
            on: "orders",
            reads: &Reads::default(),
            arguments: &keyed,
        };
        assert_eq!(
            dedupe_rows_sql(&recording),
            "CREATE OR REPLACE TABLE \"unique_orders\" AS\nSELECT *\nFROM orders\nQUALIFY row_number() OVER (PARTITION BY note ORDER BY amount desc\n) = 1;\n"
        );
    }

    #[test]
    fn a_key_and_an_order_that_read_as_one_window_are_admitted() {
        let op = operation(DEDUPE_ROWS).unwrap();
        for (key, order_by) in [
            ("note", "amount desc"),
            ("lower(note), id", "amount, id desc NULLS LAST"),
            ("note", "amount desc -- the largest first"),
            ("note", "id * -1"),
            // constant by other means than a literal, which is the analyst's to avoid
            ("note", "(SELECT max(id) FROM orders)"),
        ] {
            let admitted = op.admit(&arguments(
                serde_json::json!({ "key": key, "order_by": order_by }),
            ));
            assert!(
                admitted.is_ok(),
                "{key:?} by {order_by:?} was refused: {admitted:?}"
            );
        }
        assert!(op.admit(&arguments(serde_json::json!({}))).is_ok());
    }

    #[test]
    fn a_key_or_an_order_given_alone_is_refused_naming_both() {
        let op = operation(DEDUPE_ROWS).unwrap();
        for (given, needed) in [("key", "order_by"), ("order_by", "key")] {
            let err = op
                .admit(&arguments(serde_json::json!({ (given): "note" })))
                .expect_err(given)
                .to_string();
            assert!(
                err.contains(&format!(
                    "`{given}` of `dedupe-rows` needs `{needed}` as well"
                )),
                "{given} alone was refused with another message: {err}"
            );
        }
    }

    #[test]
    fn a_key_or_an_order_that_does_not_stay_in_the_window_is_refused() {
        let op = operation(DEDUPE_ROWS).unwrap();
        for (key, order_by, named) in [
            ("note AS n", "amount", "`order_by`"), // an alias, which PARTITION BY does not take
            ("note ORDER BY amount", "amount", "`key`"), // a clause of the key's own
            (
                "note) = 1 OR TRUE OR row_number() OVER (PARTITION BY note",
                "amount",
                "`key`",
            ), // a key that closes the window
            ("*", "amount", "`key`"),              // every column at once
            ("note -- by note", "amount", "`key`"), // a comment that swallows the order
            ("note", "amount LIMIT 1", "`order_by`"), // a clause after the order
            ("note", "amount) = 1 OR (1", "`order_by`"), // an order that closes the window
            ("note", "amount ROWS UNBOUNDED PRECEDING", "`order_by`"), // a frame
            ("note", "amount; DROP TABLE orders", "`order_by`"),
            (
                "note",
                "amount desc;",
                "the order `order_by` holds a `;` outside a string or a comment",
            ), // a `;` that ends the step inside the window
            (
                "1",
                "amount",
                "the partition key `key` of `dedupe-rows` holds a constant",
            ),
            (
                "note",
                "2 desc",
                "the order `order_by` of `dedupe-rows` holds a constant",
            ),
            (
                "note",
                "'x'",
                "the order `order_by` of `dedupe-rows` holds a constant",
            ),
        ] {
            let err = op
                .admit(&arguments(
                    serde_json::json!({ "key": key, "order_by": order_by }),
                ))
                .expect_err(key)
                .to_string();
            assert!(
                err.contains(named),
                "{key:?} by {order_by:?}: the refusal does not name {named}: {err}"
            );
        }
    }

    #[test]
    fn a_pair_that_is_not_one_window_is_refused_naming_both_arguments() {
        for (key, order_by) in [
            ("note AS n", "amount"),
            ("note", "amount LIMIT 1"),
            ("note", "amount) = 1 OR (1"),
            ("note", "amount ROWS UNBOUNDED PRECEDING"),
            ("note", "amount\n) AS __arc_probe --"),
        ] {
            let err = dedupe_rows_checks(&arguments(
                serde_json::json!({ "key": key, "order_by": order_by }),
            ))
            .unwrap_err()
            .to_string();
            assert!(
                err.contains(
                    "the partition key `key` and the order `order_by` of `dedupe-rows` do not read as one `row_number()` window"
                ),
                "{key:?} by {order_by:?} was refused with another message: {err}"
            );
        }
    }

    #[test]
    fn a_partition_key_that_is_not_one_is_refused_in_the_partition_key_wording() {
        for (key, reason) in [
            ("note -- by note", "is not one SQL partition key"),
            ("note, *", "has an item that expands to several columns"),
            ("unnest([1, 2])", "changes the number of rows"),
        ] {
            let err = probed(DEDUPE_ROWS, "key", PARTITION, key)
                .unwrap_err()
                .to_string();
            assert!(
                err.contains(&format!(
                    "the partition key `key` of `dedupe-rows` {reason}"
                )),
                "{key:?} was refused with another message: {err}"
            );
        }
    }

    #[test]
    fn the_limit_takes_a_count_an_offset_and_an_optional_order() {
        let schema = limit_rows_parameters();
        assert!(schema.get("required").is_none());
        assert_eq!(
            schema["additionalProperties"],
            serde_json::json!(false),
            "the schema is open to a key it does not name"
        );
        for key in ["count", "offset"] {
            assert_eq!(schema["properties"][key]["type"], "integer", "{key}");
            assert_eq!(schema["properties"][key]["minimum"], 0, "{key}");
            assert_eq!(schema["properties"][key]["maximum"], i64::MAX, "{key}");
        }
        assert_eq!(schema["properties"]["order_by"]["x-kind"], "order");
        assert_eq!(
            schema["properties"]["order_by"]["x-directions"],
            sort_rows_parameters()["properties"]["order_by"]["x-directions"],
            "the limit's order does not offer the directions a sort's does"
        );
    }

    #[test]
    fn the_limit_keeps_or_skips_rows_in_the_order_or_as_they_come() {
        for (given, query) in [
            (
                serde_json::json!({ "count": 2 }),
                "SELECT *\nFROM orders\nLIMIT 2",
            ),
            (
                serde_json::json!({ "count": 2, "order_by": "amount desc" }),
                "SELECT *\nFROM orders\nORDER BY amount desc\nLIMIT 2",
            ),
            (
                serde_json::json!({ "count": 0, "order_by": "amount -- c" }),
                "SELECT *\nFROM orders\nORDER BY amount -- c\nLIMIT 0",
            ),
            (
                serde_json::json!({ "count": 2, "offset": 3 }),
                "SELECT *\nFROM orders\nLIMIT 2 OFFSET 3",
            ),
            (
                serde_json::json!({ "count": 2, "offset": 3, "order_by": "amount desc" }),
                "SELECT *\nFROM orders\nORDER BY amount desc\nLIMIT 2 OFFSET 3",
            ),
            (
                serde_json::json!({ "offset": 3 }),
                "SELECT *\nFROM orders\nOFFSET 3",
            ),
            (
                serde_json::json!({ "offset": 3, "order_by": "amount -- c" }),
                "SELECT *\nFROM orders\nORDER BY amount -- c\nOFFSET 3",
            ),
        ] {
            let given = arguments(given);
            let recording = Recording {
                name: "top_orders",
                on: "orders",
                reads: &Reads::default(),
                arguments: &given,
            };
            assert_eq!(
                limit_rows_sql(&recording),
                format!("CREATE OR REPLACE TABLE \"top_orders\" AS\n{query};\n")
            );
        }
    }

    #[test]
    fn decimal_number_parses_finite_numbers_and_rejects_non_numbers() {
        assert_eq!(decimal_number("25"), Some(serde_json::json!(25)));
        assert_eq!(decimal_number("12.5"), Some(serde_json::json!(12.5)));
        assert_eq!(decimal_number("0.25"), Some(serde_json::json!(0.25)));
        assert_eq!(decimal_number(".5"), Some(serde_json::json!(0.5)));
        assert_eq!(decimal_number("-1.5"), Some(serde_json::json!(-1.5)));
        assert_eq!(decimal_number("1e2"), Some(serde_json::json!(100.0)));
        assert_eq!(decimal_number("1e400"), Some(serde_json::json!(f64::MAX)));
        for bad in [
            "", " 1.5", "1.5 ", "ten", "NaN", "nan", "inf", "-inf", "infinity", ".",
        ] {
            assert_eq!(decimal_number(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn typed_arguments_turn_an_integer_argument_into_an_integer_and_leave_the_rest() {
        let typed = typed_arguments(
            LIMIT_ROWS,
            arguments(serde_json::json!({ "count": "2", "order_by": "1" })),
        )
        .unwrap();
        assert_eq!(
            serde_json::Value::Object(typed),
            serde_json::json!({ "count": 2, "order_by": "1" })
        );
        for (given, typed) in [
            ("+2", serde_json::json!(2)),
            (
                "9223372036854775808",
                serde_json::json!(9_223_372_036_854_775_808_u64),
            ),
            ("100000000000000000000", serde_json::json!(1e20)),
            (&"9".repeat(400), serde_json::json!(f64::MAX)),
            (
                &format!("-{}", "9".repeat(400)),
                serde_json::json!(-f64::MAX),
            ),
        ] {
            assert_eq!(
                typed_arguments(LIMIT_ROWS, arguments(serde_json::json!({ "count": given })))
                    .unwrap()["count"],
                typed,
                "{given:?}"
            );
        }
        for (operation, given) in [
            (LIMIT_ROWS, serde_json::json!({ "count": "ten" })),
            (LIMIT_ROWS, serde_json::json!({ "count": "2.5" })),
            (LIMIT_ROWS, serde_json::json!({ "count": " 2" })),
            (LIMIT_ROWS, serde_json::json!({ "count": "1e3" })),
            (LIMIT_ROWS, serde_json::json!({ "count": "+" })),
            (FILTER_ROWS, serde_json::json!({ "where": "2" })),
            ("no-such-operation", serde_json::json!({ "count": "2" })),
        ] {
            let typed = typed_arguments(operation, arguments(given.clone())).unwrap();
            assert_eq!(serde_json::Value::Object(typed), given, "{operation}");
        }
    }

    #[test]
    fn a_count_below_its_minimum_or_not_an_integer_is_refused_naming_count() {
        let op = operation(LIMIT_ROWS).unwrap();
        for (given, named) in [
            (
                serde_json::json!({ "count": -1 }),
                "the argument `count` of `limit-rows` has a minimum of 0, not -1",
            ),
            (
                serde_json::json!({ "count": 9_223_372_036_854_775_808_u64 }),
                "the argument `count` of `limit-rows` has a maximum of 9223372036854775807, \
                 not 9223372036854775808",
            ),
            (
                serde_json::json!({ "count": 1e20 }),
                "the argument `count` of `limit-rows` has a maximum of 9223372036854775807",
            ),
            (
                serde_json::json!({ "count": f64::MAX }),
                "the argument `count` of `limit-rows` has a maximum of 9223372036854775807",
            ),
            (
                serde_json::json!({ "count": "ten" }),
                "the argument `count` of `limit-rows` is an integer",
            ),
            (
                serde_json::json!({ "count": 2.5 }),
                "the argument `count` of `limit-rows` is an integer",
            ),
            (
                serde_json::json!({ "offset": -1 }),
                "the argument `offset` of `limit-rows` has a minimum of 0, not -1",
            ),
            (
                serde_json::json!({ "offset": "ten" }),
                "the argument `offset` of `limit-rows` is an integer",
            ),
            (
                serde_json::json!({ "order_by": "amount" }),
                "`limit-rows` needs `count`, `offset`, or both, and neither was given",
            ),
            (
                serde_json::json!({}),
                "`limit-rows` needs `count`, `offset`, or both, and neither was given",
            ),
        ] {
            let err = op
                .admit(&arguments(given.clone()))
                .expect_err(named)
                .to_string();
            assert!(
                err.contains(named),
                "{given} was refused with another message: {err}"
            );
        }
    }

    #[test]
    fn a_limit_order_is_admitted_unless_it_brings_a_clause_the_limit_cannot_follow() {
        let op = operation(LIMIT_ROWS).unwrap();
        for order_by in [
            "amount desc",
            "amount -- c",
            "2 desc",
            "amount, id desc NULLS LAST",
        ] {
            let admitted = op.admit(&arguments(
                serde_json::json!({ "count": 2, "order_by": order_by }),
            ));
            assert!(admitted.is_ok(), "{order_by:?} was refused: {admitted:?}");
        }
        assert!(
            op.admit(&arguments(serde_json::json!({ "count": 2 })))
                .is_ok()
        );
        assert!(
            op.admit(&arguments(serde_json::json!({ "offset": 3 })))
                .is_ok()
        );
        assert!(
            op.admit(&arguments(
                serde_json::json!({ "count": 2, "offset": 3, "order_by": "amount desc" })
            ))
            .is_ok()
        );
        for order_by in [
            "amount LIMIT 1",
            "amount OFFSET 2",
            "amount LIMIT 1 OFFSET 2",
        ] {
            let err = op
                .admit(&arguments(
                    serde_json::json!({ "count": 2, "order_by": order_by }),
                ))
                .expect_err(order_by)
                .to_string();
            assert!(
                err.contains(
                    "the order `order_by` of `limit-rows` does not read as one `ORDER BY` the step's `LIMIT` can follow"
                ),
                "{order_by:?} was refused with another message: {err}"
            );
        }
        for order_by in ["amount; DROP TABLE orders", "amount desc;"] {
            let err = op
                .admit(&arguments(
                    serde_json::json!({ "count": 2, "order_by": order_by }),
                ))
                .expect_err(order_by)
                .to_string();
            assert!(
                err.contains(
                    "the order `order_by` holds a `;` outside a string or a comment, \
                     which would end the step's statement and begin another"
                ),
                "{order_by:?} was refused with another message: {err}"
            );
        }
    }

    #[test]
    fn the_sample_takes_count_or_percent_method_seed_stratify_or_split() {
        let schema = sample_rows_parameters();
        assert!(schema.get("required").is_none());
        assert_eq!(schema["additionalProperties"], serde_json::json!(false));
        assert_eq!(schema["properties"]["count"]["type"], "integer");
        assert_eq!(schema["properties"]["count"]["minimum"], 0);
        assert_eq!(schema["properties"]["percent"]["type"], "number");
        assert_eq!(schema["properties"]["percent"]["minimum"], 0);
        assert_eq!(schema["properties"]["percent"]["maximum"], 100);
        assert_eq!(
            schema["properties"]["method"]["enum"],
            serde_json::json!(SAMPLE_METHODS)
        );
        assert_eq!(schema["properties"]["seed"]["type"], "integer");
        assert_eq!(schema["properties"]["stratify_by"]["x-kind"], "partition");
        assert_eq!(schema["properties"]["split_column"]["x-kind"], "column");
        assert_eq!(schema["properties"]["split_column"]["x-new"], true);
        assert_eq!(
            schema["properties"]["validation_percent"]["exclusiveMinimum"],
            0
        );
    }

    #[test]
    fn the_sample_writes_using_sample_stratified_and_split_sql() {
        let sql_of = |given: serde_json::Value| {
            let given = arguments(given);
            sample_rows_sql(&Recording {
                name: "sampled",
                on: "orders",
                reads: &Reads::default(),
                arguments: &given,
            })
        };
        assert_eq!(
            sql_of(serde_json::json!({ "count": 4, "seed": 42 })),
            "CREATE OR REPLACE TABLE \"sampled\" AS\nSELECT *\nFROM orders\nUSING SAMPLE reservoir(4 ROWS) REPEATABLE (42);\n"
        );
        assert_eq!(
            sql_of(serde_json::json!({ "percent": 25.5 })),
            "CREATE OR REPLACE TABLE \"sampled\" AS\nSELECT *\nFROM orders\nUSING SAMPLE bernoulli(25.5 PERCENT);\n"
        );
        assert_eq!(
            sql_of(serde_json::json!({ "percent": 50, "method": "system", "seed": 7 })),
            "CREATE OR REPLACE TABLE \"sampled\" AS\nSELECT *\nFROM orders\nUSING SAMPLE system(50 PERCENT) REPEATABLE (7);\n"
        );
        assert_eq!(
            sql_of(serde_json::json!({ "count": 2, "stratify_by": "product", "seed": 7 })),
            "CREATE OR REPLACE TABLE \"sampled\" AS\nSELECT __arc_src.*\nFROM orders AS __arc_src\nQUALIFY row_number() OVER (PARTITION BY product\nORDER BY hash(__arc_src, 7)) <= 2;\n"
        );
        let split_sql = sql_of(serde_json::json!({
            "split_column": "split",
            "percent": 60,
            "validation_percent": 20,
            "seed": 42,
        }));
        assert!(split_sql.starts_with("BEGIN TRANSACTION;\n"));
        assert!(split_sql.contains("THEN 'train' WHEN __arc_rn <= round(__arc_n * (60 + 20) / 100.0) THEN 'validation' ELSE 'test'"));
        assert!(
            split_sql.ends_with(
                "ALTER TABLE \"sampled\" RENAME COLUMN __arc_split TO split;\nCOMMIT;\n"
            )
        );
    }

    #[test]
    fn sample_rows_admits_valid_requests_and_refuses_invalid_combinations() {
        let op = operation(SAMPLE_ROWS).unwrap();
        for ok_case in [
            serde_json::json!({ "count": 0 }),
            serde_json::json!({ "count": 4, "seed": 42 }),
            serde_json::json!({ "count": 4, "method": "system" }),
            serde_json::json!({ "percent": 25.5, "method": "bernoulli", "seed": 1 }),
            serde_json::json!({ "percent": 20, "stratify_by": "region, product" }),
            serde_json::json!({ "split_column": "split", "percent": 80, "seed": 42 }),
            serde_json::json!({ "split_column": "split", "percent": 60, "validation_percent": 20, "stratify_by": "product" }),
        ] {
            let res = op.admit(&arguments(ok_case.clone()));
            assert!(res.is_ok(), "{ok_case} refused: {res:?}");
        }
        for (bad, expected) in [
            (
                serde_json::json!({}),
                "`sample-rows` needs `count` or `percent`, and neither was given",
            ),
            (
                serde_json::json!({ "count": 5, "percent": 50 }),
                "`sample-rows` takes `count` or `percent`, not both",
            ),
            (
                serde_json::json!({ "count": 5, "method": "bernoulli" }),
                "cannot use method `bernoulli` with `count`",
            ),
            (
                serde_json::json!({ "count": 5, "stratify_by": "region", "method": "reservoir" }),
                "with `stratify_by` does not use `USING SAMPLE`",
            ),
            (
                serde_json::json!({ "percent": 50, "validation_percent": 10 }),
                "needs `split_column` as well",
            ),
            (
                serde_json::json!({ "split_column": "split", "count": 5 }),
                "labels every row by `percent` and does not take `count`",
            ),
            (
                serde_json::json!({ "split_column": "split" }),
                "needs `percent` for the training share",
            ),
            (
                serde_json::json!({ "split_column": "split", "percent": 80, "method": "bernoulli" }),
                "with `split_column` does not use `USING SAMPLE`",
            ),
            (
                serde_json::json!({ "split_column": "split", "percent": 70, "validation_percent": 40 }),
                "add up to more than 100",
            ),
            (
                serde_json::json!({ "split_column": "split", "percent": 70, "validation_percent": 0 }),
                "must be greater than 0",
            ),
            (
                serde_json::json!({ "percent": 101 }),
                "has a maximum of 100",
            ),
            (
                serde_json::json!({ "count": 2, "stratify_by": "1" }),
                "holds a constant",
            ),
            (
                serde_json::json!({ "count": 2, "stratify_by": "region AS r" }),
                "does not read as one `PARTITION BY` clause",
            ),
        ] {
            let err = op
                .admit(&arguments(bad.clone()))
                .expect_err(expected)
                .to_string();
            assert!(err.contains(expected), "{bad}: got {err}");
        }
    }

    #[test]
    fn the_number_rows_takes_column_kind_order_partition_buckets_and_start() {
        let schema = number_rows_parameters();
        assert_eq!(schema["required"], serde_json::json!(["column"]));
        assert_eq!(schema["additionalProperties"], serde_json::json!(false));
        assert_eq!(schema["properties"]["column"]["x-kind"], "column");
        assert_eq!(schema["properties"]["column"]["x-new"], true);
        assert_eq!(
            schema["properties"]["kind"]["enum"],
            serde_json::json!(NUMBER_KINDS)
        );
        assert_eq!(schema["properties"]["kind"]["default"], "row_number");
        assert_eq!(schema["properties"]["order_by"]["x-kind"], "order");
        assert_eq!(schema["properties"]["partition_by"]["x-kind"], "partition");
        assert_eq!(schema["properties"]["buckets"]["minimum"], 1);
        assert_eq!(schema["properties"]["start"]["type"], "integer");
    }

    #[test]
    fn the_number_rows_writes_window_sql_in_a_transaction() {
        let sql_of = |given: serde_json::Value| {
            let given = arguments(given);
            number_rows_sql(&Recording {
                name: "numbered",
                on: "orders",
                reads: &Reads::default(),
                arguments: &given,
            })
        };
        assert_eq!(
            sql_of(serde_json::json!({ "column": "rn" })),
            "BEGIN TRANSACTION;\nCREATE OR REPLACE TABLE \"numbered\" AS\nSELECT *, row_number() OVER () AS __arc_numbered\nFROM orders;\nALTER TABLE \"numbered\" RENAME COLUMN __arc_numbered TO rn;\nCOMMIT;\n"
        );
        assert_eq!(
            sql_of(serde_json::json!({ "column": "rn", "order_by": "amount desc", "start": 0 })),
            "BEGIN TRANSACTION;\nCREATE OR REPLACE TABLE \"numbered\" AS\nSELECT *, row_number() OVER (ORDER BY amount desc\n) - 1 AS __arc_numbered\nFROM orders;\nALTER TABLE \"numbered\" RENAME COLUMN __arc_numbered TO rn;\nCOMMIT;\n"
        );
        assert_eq!(
            sql_of(serde_json::json!({ "column": "rn", "start": 10 })),
            "BEGIN TRANSACTION;\nCREATE OR REPLACE TABLE \"numbered\" AS\nSELECT *, row_number() OVER () + 9 AS __arc_numbered\nFROM orders;\nALTER TABLE \"numbered\" RENAME COLUMN __arc_numbered TO rn;\nCOMMIT;\n"
        );
        assert_eq!(
            sql_of(
                serde_json::json!({ "column": "q", "kind": "ntile", "buckets": 4, "partition_by": "region", "order_by": "amount" })
            ),
            "BEGIN TRANSACTION;\nCREATE OR REPLACE TABLE \"numbered\" AS\nSELECT *, ntile(4) OVER (PARTITION BY region\nORDER BY amount\n) AS __arc_numbered\nFROM orders;\nALTER TABLE \"numbered\" RENAME COLUMN __arc_numbered TO q;\nCOMMIT;\n"
        );
    }

    #[test]
    fn number_rows_admits_valid_requests_and_refuses_invalid_ones() {
        let op = operation(NUMBER_ROWS).unwrap();
        for ok_case in [
            serde_json::json!({ "column": "rn" }),
            serde_json::json!({ "column": "rn", "start": 0, "partition_by": "region" }),
            serde_json::json!({ "column": "rk", "kind": "rank", "order_by": "amount desc" }),
            serde_json::json!({ "column": "drk", "kind": "dense_rank", "order_by": "amount desc", "partition_by": "region" }),
            serde_json::json!({ "column": "q", "kind": "ntile", "buckets": 4, "order_by": "amount" }),
            serde_json::json!({ "column": "pr", "kind": "percent_rank", "order_by": "amount" }),
            serde_json::json!({ "column": "cd", "kind": "cume_dist", "order_by": "amount" }),
        ] {
            let res = op.admit(&arguments(ok_case.clone()));
            assert!(res.is_ok(), "{ok_case} refused: {res:?}");
        }
        for (bad, expected) in [
            (
                serde_json::json!({}),
                "`number-rows` needs the argument `column`",
            ),
            (
                serde_json::json!({ "column": "q", "kind": "ntile", "order_by": "amount" }),
                "with kind `ntile` needs `buckets`",
            ),
            (
                serde_json::json!({ "column": "rn", "buckets": 4 }),
                "`buckets` of `number-rows` is only for kind `ntile`",
            ),
            (
                serde_json::json!({ "column": "rk", "kind": "rank", "order_by": "amount", "start": 0 }),
                "`start` of `number-rows` is only for kind `row_number`",
            ),
            (
                serde_json::json!({ "column": "rk", "kind": "rank" }),
                "with kind `rank` needs `order_by`",
            ),
            (
                serde_json::json!({ "column": "rn", "partition_by": "1" }),
                "holds a constant",
            ),
            (
                serde_json::json!({ "column": "rn", "order_by": "2 desc" }),
                "holds a constant",
            ),
            (
                serde_json::json!({ "column": "rn", "order_by": "amount LIMIT 1" }),
                "do not read as one `row_number` window",
            ),
            (
                serde_json::json!({ "column": "rn", "partition_by": "region AS r" }),
                "do not read as one `row_number` window",
            ),
        ] {
            let err = op
                .admit(&arguments(bad.clone()))
                .expect_err(expected)
                .to_string();
            assert!(err.contains(expected), "{bad}: got {err}");
        }
    }

    #[test]
    fn fill_rows_writes_down_up_and_blank_down_sql_and_validates_inputs() {
        let op = operation(FILL_ROWS).unwrap();
        let schema = fill_rows_parameters();
        assert_eq!(schema["required"], serde_json::json!(["columns"]));
        assert_eq!(schema["additionalProperties"], serde_json::json!(false));
        assert_eq!(
            schema["properties"]["direction"]["enum"],
            serde_json::json!(FILL_DIRECTIONS)
        );

        let sql_of = |given: serde_json::Value| {
            let given = arguments(given);
            fill_rows_sql(&Recording {
                name: "filled",
                on: "orders",
                reads: &Reads::default(),
                arguments: &given,
            })
        };
        assert_eq!(
            sql_of(serde_json::json!({ "columns": ["region"], "order_by": "id" })),
            "CREATE OR REPLACE TABLE \"filled\" AS\nSELECT * REPLACE (last_value(region IGNORE NULLS) OVER (ORDER BY id\nROWS BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW) AS region)\nFROM orders;\n"
        );
        assert_eq!(
            sql_of(
                serde_json::json!({ "columns": ["region"], "direction": "up", "partition_by": "product", "order_by": "id" })
            ),
            "CREATE OR REPLACE TABLE \"filled\" AS\nSELECT * REPLACE (first_value(region IGNORE NULLS) OVER (PARTITION BY product\nORDER BY id\nROWS BETWEEN CURRENT ROW AND UNBOUNDED FOLLOWING) AS region)\nFROM orders;\n"
        );
        let blank = sql_of(
            serde_json::json!({ "columns": ["region"], "direction": "blank_down", "order_by": "id" }),
        );
        assert!(blank.contains("IS NOT DISTINCT FROM lag(region)"));

        for ok_case in [
            serde_json::json!({ "columns": ["region"] }),
            serde_json::json!({ "columns": ["region", "product"], "direction": "up", "order_by": "id" }),
            serde_json::json!({ "columns": ["region"], "direction": "blank_down", "partition_by": "product", "order_by": "id" }),
        ] {
            let res = op.admit(&arguments(ok_case.clone()));
            assert!(res.is_ok(), "{ok_case} refused: {res:?}");
        }
        for (bad, expected) in [
            (
                serde_json::json!({ "columns": [] }),
                "shorter than its `minItems`",
            ),
            (
                serde_json::json!({ "columns": ["region", "REGION"] }),
                "in `columns` of `fill-rows` twice",
            ),
            (
                serde_json::json!({ "columns": ["region"], "direction": "sideways" }),
                "is one of",
            ),
            (
                serde_json::json!({ "columns": ["region"], "order_by": "1" }),
                "holds a constant",
            ),
            (
                serde_json::json!({ "columns": ["region"], "partition_by": "'x'" }),
                "holds a constant",
            ),
            (
                serde_json::json!({ "columns": ["region"], "order_by": "id LIMIT 1" }),
                "do not read as one `last_value` window",
            ),
        ] {
            let err = op
                .admit(&arguments(bad.clone()))
                .expect_err(expected)
                .to_string();
            assert!(err.contains(expected), "{bad}: got {err}");
        }
    }

    #[test]
    fn expand_rows_writes_list_split_and_range_sql_and_validates_inputs() {
        let op = operation(EXPAND_ROWS).unwrap();
        let sql_of = |given: serde_json::Value| {
            let given = arguments(given);
            expand_rows_sql(&Recording {
                name: "expanded",
                on: "orders",
                reads: &Reads::default(),
                arguments: &given,
            })
        };
        assert_eq!(
            sql_of(serde_json::json!({ "column": "items" })),
            "CREATE OR REPLACE TABLE \"expanded\" AS\nSELECT * REPLACE (unnest(items) AS items)\nFROM orders;\n"
        );
        assert_eq!(
            sql_of(
                serde_json::json!({ "column": "tags", "separator": "|", "into": "tag", "keep_empty": true })
            ),
            "BEGIN TRANSACTION;\nCREATE OR REPLACE TABLE \"expanded\" AS\nSELECT *, unnest(CASE WHEN len(string_split(tags, '|')) > 0 THEN string_split(tags, '|') ELSE [NULL] END) AS __arc_expanded\nFROM orders;\nALTER TABLE \"expanded\" RENAME COLUMN __arc_expanded TO tag;\nCOMMIT;\n"
        );
        assert_eq!(
            sql_of(
                serde_json::json!({ "range_start": "start_d", "range_stop": "end_d", "range_step": "INTERVAL 1 DAY", "into": "day" })
            ),
            "BEGIN TRANSACTION;\nCREATE OR REPLACE TABLE \"expanded\" AS\nSELECT *, unnest(generate_series(start_d, end_d, INTERVAL 1 DAY)) AS __arc_expanded\nFROM orders;\nALTER TABLE \"expanded\" RENAME COLUMN __arc_expanded TO day;\nCOMMIT;\n"
        );

        for ok_case in [
            serde_json::json!({ "column": "items" }),
            serde_json::json!({ "column": "items", "keep_empty": true }),
            serde_json::json!({ "column": "tags", "separator": ",", "into": "tag" }),
            serde_json::json!({ "range_start": "1", "range_stop": "copies", "into": "copy" }),
            serde_json::json!({ "range_start": "start_d", "range_stop": "end_d", "range_step": "INTERVAL 1 DAY", "into": "day", "keep_empty": true }),
        ] {
            let res = op.admit(&arguments(ok_case.clone()));
            assert!(res.is_ok(), "{ok_case} refused: {res:?}");
        }
        for (bad, expected) in [
            (
                serde_json::json!({}),
                "needs either `column` or both `range_start` and `range_stop`",
            ),
            (
                serde_json::json!({ "column": "items", "range_start": "1", "range_stop": "3", "into": "x" }),
                "expands either `column` or a range",
            ),
            (
                serde_json::json!({ "separator": "|" }),
                "needs either `column` or both `range_start` and `range_stop`",
            ),
            (
                serde_json::json!({ "range_start": "1", "range_stop": "3", "separator": "|", "into": "x" }),
                "`separator` of `expand-rows` needs `column` as well",
            ),
            (
                serde_json::json!({ "range_start": "1", "into": "x" }),
                "range mode needs both `range_start` and `range_stop`",
            ),
            (
                serde_json::json!({ "range_start": "1", "range_stop": "3" }),
                "range mode needs `into` to name the new column",
            ),
            (
                serde_json::json!({ "column": "tags", "separator": "a\0b" }),
                "holds a NUL byte",
            ),
            (
                serde_json::json!({ "column": "items", "keep_empty": "yes" }),
                "is a boolean",
            ),
        ] {
            let err = op
                .admit(&arguments(bad.clone()))
                .expect_err(expected)
                .to_string();
            assert!(err.contains(expected), "{bad}: got {err}");
        }
    }

    #[test]
    fn patch_rows_writes_join_and_action_sql_and_validates_reads_and_args() {
        let op = operation(PATCH_ROWS).unwrap();
        let reads = Reads(vec![
            ("table", vec!["orders".to_string()]),
            ("patch", vec!["edits".to_string()]),
        ]);
        let sql_of = |given: serde_json::Value| {
            let given = arguments(given);
            patch_rows_sql(&Recording {
                name: "patched",
                on: "orders",
                reads: &reads,
                arguments: &given,
            })
        };
        assert_eq!(
            sql_of(serde_json::json!({ "keys": ["order_id"], "columns": ["amount"] })),
            "BEGIN TRANSACTION;\nSELECT CASE WHEN EXISTS (SELECT 1 FROM edits GROUP BY order_id HAVING count(*) > 1) THEN error('patch-rows: duplicate keys in patch table') END;\nCREATE OR REPLACE TABLE \"patched\" AS\nSELECT __arc_base.* REPLACE (coalesce(__arc_patch.amount, __arc_base.amount) AS amount)\nFROM orders AS __arc_base\nLEFT JOIN edits AS __arc_patch USING (order_id);\nCOMMIT;\n"
        );
        let with_action = sql_of(serde_json::json!({
            "keys": ["order_id"],
            "columns": ["amount"],
            "action_column": "_action",
        }));
        assert!(with_action.contains("unknown action value"));
        assert!(with_action.contains("duplicate keys in patch table"));
        assert!(with_action.contains("CASE WHEN __arc_patch._action = 'replace'"));
        assert!(with_action.contains("WHERE _action IS DISTINCT FROM 'insert'"));
        assert!(with_action.contains("WHERE __arc_patch._action IS DISTINCT FROM 'delete'"));
        assert!(with_action.contains(
            "UNION ALL BY NAME\nSELECT * EXCLUDE (_action)\nFROM edits\nWHERE _action = 'insert';\nCOMMIT;\n"
        ));

        let delete_insert_only = sql_of(serde_json::json!({
            "keys": ["order_id"],
            "action_column": "_action",
        }));
        assert!(
            delete_insert_only
                .contains("action requires columns unless every patch row is delete or insert")
        );
        assert!(delete_insert_only.contains("SELECT __arc_base.*\nFROM orders AS __arc_base"));

        for ok_case in [
            serde_json::json!({ "keys": ["order_id"], "columns": ["amount", "region"] }),
            serde_json::json!({ "keys": ["order_id"], "action_column": "_action" }),
            serde_json::json!({ "keys": ["order_id"], "columns": ["amount"], "action_column": "_action" }),
        ] {
            let res = op.admit(&arguments(ok_case.clone()));
            assert!(res.is_ok(), "{ok_case} refused: {res:?}");
        }
        for (bad, expected) in [
            (
                serde_json::json!({ "keys": ["order_id"] }),
                "needs `columns`, `action_column`, or both",
            ),
            (
                serde_json::json!({ "keys": ["id", "ID"], "columns": ["amount"] }),
                "in `keys` of `patch-rows` twice",
            ),
            (
                serde_json::json!({ "keys": ["id"], "columns": ["a", "A"] }),
                "in `columns` of `patch-rows` twice",
            ),
            (
                serde_json::json!({ "keys": ["id"], "columns": ["ID"] }),
                "in both `keys` and `columns`",
            ),
            (
                serde_json::json!({ "keys": ["id"], "columns": ["amount"], "action_column": "ID" }),
                "also in `keys`",
            ),
            (
                serde_json::json!({ "keys": ["id"], "columns": ["amount"], "action_column": "AMOUNT" }),
                "also in `columns`",
            ),
        ] {
            let err = op
                .admit(&arguments(bad.clone()))
                .expect_err(expected)
                .to_string();
            assert!(err.contains(expected), "{bad}: got {err}");
        }

        // Self-patch refused
        let self_reads = Reads(vec![
            ("table", vec!["orders".to_string()]),
            ("patch", vec!["ORDERS".to_string()]),
        ]);
        let err = patch_rows_reads_checks(&self_reads)
            .expect_err("self-patch refused")
            .to_string();
        assert!(err.contains("both `table` and `patch`"), "{err}");
    }

    #[test]
    fn typed_arguments_coerces_number_and_boolean_arguments() {
        let typed = typed_arguments(
            SAMPLE_ROWS,
            arguments(serde_json::json!({ "percent": "25.5", "seed": "42" })),
        )
        .unwrap();
        assert_eq!(
            serde_json::Value::Object(typed),
            serde_json::json!({ "percent": 25.5, "seed": 42 })
        );
        let typed = typed_arguments(
            EXPAND_ROWS,
            arguments(serde_json::json!({ "column": "items", "keep_empty": "true" })),
        )
        .unwrap();
        assert_eq!(
            serde_json::Value::Object(typed),
            serde_json::json!({ "column": "items", "keep_empty": true })
        );
        let kept = typed_arguments(
            EXPAND_ROWS,
            arguments(serde_json::json!({ "column": "items", "keep_empty": "yes" })),
        )
        .unwrap();
        assert_eq!(kept["keep_empty"], serde_json::json!("yes"));
    }

    #[test]
    fn the_fill_takes_a_required_column_and_value_and_no_other_key() {
        let schema = fill_nulls_parameters();
        assert_eq!(
            schema["required"],
            serde_json::json!(["column", "value"]),
            "`column` and `value` are not the required parameters"
        );
        assert_eq!(
            schema["additionalProperties"],
            serde_json::json!(false),
            "the schema is open to a key it does not name"
        );
        assert_eq!(
            schema["properties"].as_object().map(|p| p.len()),
            Some(2),
            "the schema takes a parameter besides `column` and `value`"
        );
        for (key, kind) in [("column", "column"), ("value", "expression")] {
            let property = &schema["properties"][key];
            assert_eq!(property["type"], "string", "`{key}` is not a string");
            assert_eq!(property["x-kind"], kind, "`{key}` is not marked a {kind}");
        }
        let value = schema["properties"]["value"]["description"]
            .as_str()
            .unwrap_or_default();
        assert!(
            value.contains("SQL expression") && value.contains("fails the run"),
            "`value` does not say it is SQL, or that a type DuckDB cannot combine fails the run: {value}"
        );
    }

    #[test]
    fn the_fill_replaces_the_column_with_its_coalesce_with_the_value() {
        let arguments = arguments(serde_json::json!({ "column": "order", "value": "0" }));
        let recording = Recording {
            name: "filled_orders",
            on: "orders",
            reads: &Reads::default(),
            arguments: &arguments,
        };
        assert_eq!(
            fill_nulls_sql(&recording),
            "CREATE OR REPLACE TABLE \"filled_orders\" AS\nSELECT * REPLACE (coalesce(\"order\", 0) AS \"order\")\nFROM orders;\n"
        );
    }

    #[test]
    fn a_fill_value_duckdb_reads_as_one_expression_is_admitted() {
        let op = operation(FILL_NULLS).unwrap();
        for value in ["0", "'unknown'", "id", "amount * 2", "NULL"] {
            let admitted = op.admit(&arguments(
                serde_json::json!({ "column": "amount", "value": value }),
            ));
            assert!(admitted.is_ok(), "{value:?} was refused: {admitted:?}");
        }
    }

    #[test]
    fn a_fill_value_that_is_not_one_expression_is_refused_naming_value() {
        let op = operation(FILL_NULLS).unwrap();
        for (value, named) in [
            ("0 --", "the expression `value` of `fill-nulls`"), // a comment that swallows the close
            ("0) , (1", "the expression `value` of `fill-nulls`"), // parentheses that close the coalesce
            ("0; DROP TABLE orders", "the expression `value` holds a `;`"),
            ("0;", "the expression `value` holds a `;`"), // a `;` that ends the step early
            ("ALL 0", "the expression `value` of `fill-nulls`"), // `ALL` does not parse in the coalesce
            (
                "*",
                "the expression `value` of `fill-nulls` expands to several columns",
            ),
            (
                "unnest([1])",
                "the expression `value` of `fill-nulls` changes the number of rows",
            ),
        ] {
            let err = op
                .admit(&arguments(
                    serde_json::json!({ "column": "amount", "value": value }),
                ))
                .expect_err(value)
                .to_string();
            assert!(
                err.contains(named),
                "{value:?} was refused with another message: {err}"
            );
        }
    }

    #[test]
    fn the_join_reads_a_table_a_column_of_it_and_another_table_and_takes_four_keys() {
        let op = operation(JOIN_TABLES).expect("the join is held");
        let description = op.description();
        let reads: Vec<(&str, &str, bool)> = description["reads"]
            .as_array()
            .unwrap()
            .iter()
            .map(|role| {
                (
                    role["name"].as_str().unwrap(),
                    role["kind"].as_str().unwrap(),
                    role["required"].as_bool().unwrap(),
                )
            })
            .collect();
        assert_eq!(
            reads,
            [
                ("table", "table", true),
                ("column", "column", false),
                ("other", "table", true)
            ]
        );
        assert_eq!(description["reads"][1]["of"], "table");
        assert_eq!(description["writes"][0]["name"], STEP_TABLE.name);

        let schema = join_tables_parameters();
        assert_eq!(schema["additionalProperties"], serde_json::json!(false));
        let mut keys: Vec<&str> = schema["properties"]
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        keys.sort_unstable();
        assert_eq!(keys, ["condition", "kind", "prefix", "using"]);
        let kind = &schema["properties"]["kind"];
        assert_eq!(
            kind["enum"],
            serde_json::json!(["left", "inner", "right", "full", "semi", "anti", "cross"])
        );
        assert_eq!(kind["default"], "left");
        let using = &schema["properties"]["using"];
        assert_eq!(
            (
                &using["type"],
                &using["minItems"],
                &using["items"]["x-kind"]
            ),
            (
                &serde_json::json!("array"),
                &serde_json::json!(1),
                &serde_json::json!("column")
            )
        );
        assert_eq!(schema["properties"]["condition"]["x-kind"], "condition");
        let prefix = schema["properties"]["prefix"]["description"]
            .as_str()
            .unwrap_or_default();
        assert!(
            prefix.contains("keep their names") && prefix.contains("once"),
            "`prefix` does not state what a clashing column becomes: {prefix}"
        );
    }

    /// The SQL [`join_tables_sql`] writes for a join of `on` to `other`, as the
    /// step `joined`, with `given` as its arguments.
    fn join_sql(on: &str, other: &str, given: serde_json::Value) -> String {
        let arguments = arguments(given);
        let reads = Reads(vec![
            ("table", vec![on.to_string()]),
            ("other", vec![other.to_string()]),
        ]);
        join_tables_sql(&Recording {
            name: "joined",
            on,
            reads: &reads,
            arguments: &arguments,
        })
    }

    #[test]
    fn the_join_writes_each_kind_with_its_key_and_the_other_tables_columns_prefixed() {
        let head = "CREATE OR REPLACE TABLE \"joined\" AS\n";
        for (given, query) in [
            (
                serde_json::json!({ "using": ["customer_id"] }),
                "SELECT customer_id, COLUMNS(orders.* EXCLUDE (customer_id)), COLUMNS(customers.* EXCLUDE (customer_id)) AS 'customers_\\0'\nFROM orders\nLEFT JOIN customers USING (customer_id)",
            ),
            (
                serde_json::json!({ "kind": "full", "using": ["customer_id", "region"] }),
                "SELECT customer_id, region, COLUMNS(orders.* EXCLUDE (customer_id, region)), COLUMNS(customers.* EXCLUDE (customer_id, region)) AS 'customers_\\0'\nFROM orders\nFULL JOIN customers USING (customer_id, region)",
            ),
            (
                serde_json::json!({ "kind": "inner", "condition": "orders.customer_id = customers.id" }),
                "SELECT orders.*, COLUMNS(customers.*) AS 'customers_\\0'\nFROM orders\nINNER JOIN customers ON orders.customer_id = customers.id",
            ),
            (
                serde_json::json!({ "kind": "semi", "condition": "orders.customer_id = customers.id" }),
                "SELECT orders.*\nFROM orders\nSEMI JOIN customers ON orders.customer_id = customers.id",
            ),
            (
                serde_json::json!({ "kind": "anti", "using": ["customer_id"] }),
                "SELECT orders.*\nFROM orders\nANTI JOIN customers USING (customer_id)",
            ),
            (
                serde_json::json!({ "kind": "cross" }),
                "SELECT orders.*, COLUMNS(customers.*) AS 'customers_\\0'\nFROM orders\nCROSS JOIN customers",
            ),
            (
                serde_json::json!({ "using": ["customer_id"], "prefix": "c_" }),
                "SELECT customer_id, COLUMNS(orders.* EXCLUDE (customer_id)), COLUMNS(customers.* EXCLUDE (customer_id)) AS 'c_\\0'\nFROM orders\nLEFT JOIN customers USING (customer_id)",
            ),
            (
                serde_json::json!({ "kind": "cross", "prefix": "o's_" }),
                "SELECT orders.*, COLUMNS(customers.*) AS 'o''s_\\0'\nFROM orders\nCROSS JOIN customers",
            ),
        ] {
            assert_eq!(
                join_sql("orders", "customers", given.clone()),
                format!("{head}{query};\n"),
                "{given}"
            );
        }
    }

    #[test]
    fn the_join_quotes_a_table_and_a_key_that_need_it_and_escapes_a_default_prefix() {
        assert_eq!(
            join_sql(
                "my orders",
                "customers",
                serde_json::json!({ "using": ["customer id"] })
            ),
            "CREATE OR REPLACE TABLE \"joined\" AS\nSELECT \"customer id\", COLUMNS(\"my orders\".* EXCLUDE (\"customer id\")), COLUMNS(customers.* EXCLUDE (\"customer id\")) AS 'customers_\\0'\nFROM \"my orders\"\nLEFT JOIN customers USING (\"customer id\");\n"
        );
        for (other, prefix) in [("c\\x", "c\\\\x_"), ("o'k", "o''k_")] {
            assert_eq!(
                join_sql("orders", other, serde_json::json!({ "kind": "cross" })),
                format!(
                    "CREATE OR REPLACE TABLE \"joined\" AS\nSELECT orders.*, COLUMNS({}.*) AS '{prefix}\\0'\nFROM orders\nCROSS JOIN {};\n",
                    quote_ident(other),
                    quote_ident(other)
                ),
                "the default prefix of {other:?}"
            );
        }
    }

    #[test]
    fn a_join_given_the_wrong_key_kind_or_prefix_is_refused_naming_it() {
        let op = operation(JOIN_TABLES).unwrap();
        let on = "orders.customer_id = customers.id";
        for (given, named) in [
            (
                serde_json::json!({ "using": ["id"], "prefix": "" }),
                "the `prefix` of `join-tables` is empty",
            ),
            (
                serde_json::json!({ "using": ["id"], "prefix": "a\\1" }),
                "the `prefix` of `join-tables` holds a `\\`",
            ),
            (
                serde_json::json!({ "using": ["id"], "prefix": "a\nb" }),
                "the `prefix` of `join-tables` holds a control character",
            ),
            (
                serde_json::json!({ "using": ["id"], "condition": on }),
                "exactly one of `using` or `condition`",
            ),
            (
                serde_json::json!({ "kind": "left" }),
                "exactly one of `using` or `condition`",
            ),
            (
                serde_json::json!({ "kind": "cross", "using": ["id"] }),
                "`cross`, which takes neither",
            ),
            (
                serde_json::json!({ "kind": "cross", "condition": on }),
                "`cross`, which takes neither",
            ),
            (
                serde_json::json!({ "using": ["id", "region", "ID"] }),
                "the key `ID` is in `using` of `join-tables` twice",
            ),
            (
                serde_json::json!({ "kind": "semi", "condition": on, "prefix": "c_" }),
                "`prefix` of `join-tables` has no effect on a `semi` join",
            ),
            (
                serde_json::json!({ "kind": "outer", "using": ["id"] }),
                "the argument `kind` of `join-tables` is one of `left`",
            ),
            (
                serde_json::json!({ "using": [] }),
                "the list `using` of `join-tables` is shorter than its `minItems` of 1",
            ),
            (
                serde_json::json!({ "using": ["id", " "] }),
                "the column `using` of `join-tables` holds a name that is empty or blank",
            ),
            (
                serde_json::json!({ "using": ["id", 7] }),
                "each item of the argument `using` of `join-tables` is a string, not 7",
            ),
            (
                serde_json::json!({ "condition": "a = b; DROP TABLE x" }),
                "the condition `condition` holds a `;`",
            ),
            (
                serde_json::json!({ "condition": "a = b;" }),
                "the condition `condition` holds a `;`",
            ),
        ] {
            let err = op
                .admit(&arguments(given.clone()))
                .err()
                .unwrap_or_else(|| panic!("{given} was admitted"))
                .to_string();
            assert!(
                err.contains(named),
                "{given} was refused with another message: {err}"
            );
        }
        for given in [
            serde_json::json!({ "using": ["id"] }),
            serde_json::json!({ "kind": "anti", "condition": on }),
            serde_json::json!({ "kind": "cross", "prefix": "c_" }),
        ] {
            let admitted = op.admit(&arguments(given.clone()));
            assert!(admitted.is_ok(), "{given} was refused: {admitted:?}");
        }
    }

    #[test]
    fn a_join_of_a_table_to_itself_in_any_case_is_refused_naming_both_roles() {
        let op = operation(JOIN_TABLES).unwrap();
        let checks = op.reads_checks.expect("the join checks its reads");
        let reads = op
            .admit_reads(
                Some("orders"),
                &arguments(serde_json::json!({ "other": "Orders" })),
            )
            .unwrap();
        let err = checks(&reads).unwrap_err().to_string();
        assert!(
            err.contains("`table`") && err.contains("`other`") && err.contains("itself"),
            "{err}"
        );
        let reads = op
            .admit_reads(
                Some("orders"),
                &arguments(serde_json::json!({ "other": "customers" })),
            )
            .unwrap();
        assert!(checks(&reads).is_ok());
    }

    #[test]
    fn the_union_reads_a_table_a_column_of_it_and_a_list_of_others_and_takes_no_key() {
        let op = operation(APPEND_ROWS).expect("the union is held");
        let description = op.description();
        let reads = description["reads"].as_array().unwrap();
        let shape: Vec<(&str, &str, bool, bool)> = reads
            .iter()
            .map(|role| {
                (
                    role["name"].as_str().unwrap(),
                    role["kind"].as_str().unwrap(),
                    role["required"].as_bool().unwrap(),
                    role["list"].as_bool().unwrap(),
                )
            })
            .collect();
        assert_eq!(
            shape,
            [
                ("table", "table", true, false),
                ("column", "column", false, false),
                ("other", "table", true, true)
            ]
        );
        assert_eq!(reads[2]["min_items"], 1);
        let schema = append_rows_parameters();
        assert_eq!(schema["additionalProperties"], serde_json::json!(false));
        assert_eq!(schema["properties"], serde_json::json!({}));
        assert!(op.reads_checks.is_none() && op.notes.is_none());
    }

    /// The SQL [`append_rows_sql`] writes for `on` with the tables `others`,
    /// as the step `unioned`.
    fn union_sql(on: &str, others: &[&str]) -> String {
        let arguments = arguments(serde_json::json!({}));
        let reads = Reads(vec![
            ("table", vec![on.to_string()]),
            ("other", others.iter().map(ToString::to_string).collect()),
        ]);
        append_rows_sql(&Recording {
            name: "unioned",
            on,
            reads: &reads,
            arguments: &arguments,
        })
    }

    #[test]
    fn the_union_writes_each_other_table_after_the_first_in_the_order_given() {
        assert_eq!(
            union_sql("orders_2024", &["orders_2025"]),
            "CREATE OR REPLACE TABLE \"unioned\" AS\nSELECT * FROM orders_2024\nUNION ALL BY NAME\nSELECT * FROM orders_2025;\n"
        );
        assert_eq!(
            union_sql("a", &["c", "b", "c"]),
            "CREATE OR REPLACE TABLE \"unioned\" AS\nSELECT * FROM a\nUNION ALL BY NAME\nSELECT * FROM c\nUNION ALL BY NAME\nSELECT * FROM b\nUNION ALL BY NAME\nSELECT * FROM c;\n"
        );
        assert_eq!(
            union_sql("my orders", &["order"]),
            "CREATE OR REPLACE TABLE \"unioned\" AS\nSELECT * FROM \"my orders\"\nUNION ALL BY NAME\nSELECT * FROM \"order\";\n"
        );
    }

    #[test]
    fn a_union_with_no_other_table_or_one_for_a_list_is_refused_and_a_repeat_is_admitted() {
        let op = operation(APPEND_ROWS).unwrap();
        for (given, named) in [
            (
                serde_json::json!({ "other": [] }),
                ["`other`", "at least 1"],
            ),
            (serde_json::json!({ "other": "x" }), ["`other`", "a list"]),
        ] {
            let err = op
                .admit_reads(Some("orders"), &arguments(given.clone()))
                .expect_err(&given.to_string())
                .to_string();
            assert!(named.iter().all(|n| err.contains(n)), "{given}: {err}");
        }
        for other in [
            serde_json::json!(["b", "b"]),
            serde_json::json!(["orders"]),
            serde_json::json!(["b"]),
        ] {
            let reads = op
                .admit_reads(
                    Some("orders"),
                    &arguments(serde_json::json!({ "other": other })),
                )
                .unwrap_or_else(|e| panic!("{other} was refused: {e}"));
            assert!(!reads.list("other").is_empty());
        }
    }

    #[test]
    fn the_file_read_reads_no_table_and_takes_one_required_path() {
        let op = operation(READ_FILE).expect("the file read is held");
        let description = op.description();
        assert_eq!(description["reads"], serde_json::json!([]));
        assert_eq!(description["writes"][0]["name"], "out");
        let schema = read_file_parameters();
        assert_eq!(schema["additionalProperties"], serde_json::json!(false));
        assert_eq!(schema["required"], serde_json::json!(["path"]));
        let path = &schema["properties"]["path"];
        assert_eq!(path["type"], "string");
        assert_eq!(path["x-kind"], "path");
        assert!(path["description"].as_str().is_some_and(is_one_sentence));
        assert!(op.notes.is_some() && op.reads_checks.is_none());
    }

    /// The SQL [`read_file_sql`] writes for `path`, as the step `orders`.
    fn file_read_sql(path: &str) -> String {
        let arguments = arguments(serde_json::json!({ "path": path }));
        read_file_sql(&Recording {
            name: "orders",
            on: "",
            reads: &Reads::default(),
            arguments: &arguments,
        })
    }

    #[test]
    fn the_file_read_writes_the_path_as_a_literal_with_its_quotes_doubled() {
        for (path, literal) in [
            ("data/orders.csv", "'data/orders.csv'"),
            ("data/*.csv", "'data/*.csv'"),
            ("https://x.org/a.parquet", "'https://x.org/a.parquet'"),
            ("data/o'brien.csv", "'data/o''brien.csv'"),
        ] {
            assert_eq!(
                file_read_sql(path),
                format!("CREATE OR REPLACE TABLE \"orders\" AS\nSELECT *\nFROM {literal};\n"),
                "{path}"
            );
        }
        assert_eq!(provenance(READ_FILE, &Reads::default()), "read-file");
    }

    #[test]
    fn the_file_read_notes_a_path_outside_the_folder_or_read_live() {
        let notes = |path: &str| read_file_notes(&arguments(serde_json::json!({ "path": path })));
        for inside in ["data/a.csv", "./data/a.csv", "data/../a.csv", "data/*.csv"] {
            assert_eq!(notes(inside), Vec::<String>::new(), "{inside}");
        }
        for outside in [
            "/tmp/a.csv",
            "~/a.csv",
            "file:///tmp/a.csv",
            "FILE:///tmp/a.csv",
            "../a.csv",
            "data/../../a.csv",
        ] {
            let notes = notes(outside);
            assert_eq!(notes.len(), 1, "{outside}: {notes:?}");
            assert!(
                notes[0].contains(&format!("`{outside}`"))
                    && notes[0].contains("outside the Protocol's folder")
                    && !notes[0].contains("live"),
                "{outside}: {notes:?}"
            );
        }
        let opendal = cfg!(feature = "opendal");
        for (remote, http, by_opendal) in [
            ("s3://b/k.csv", false, true),
            ("S3://b/k.csv", false, false),
            ("HTTPS://x.org/a.csv", true, false),
            ("http://x.org/a.csv", true, true),
            ("hf://datasets/x", false, false),
            ("gs://b/k.csv", false, false),
        ] {
            let notes = notes(remote);
            assert_eq!(notes.len(), 1, "{remote}: {notes:?}");
            let note = &notes[0];
            assert!(
                note.contains(&format!("`{remote}`")) && note.contains("live"),
                "{remote}: {note}"
            );
            assert_eq!(
                note.contains("`http_fetch`"),
                http,
                "{remote}: `http_fetch` is named for an HTTP URL alone: {note}"
            );
            assert_eq!(
                note.contains("fetch it with `opendal_fetch`")
                    || note.contains("or `opendal_fetch`"),
                opendal && by_opendal,
                "{remote}: `opendal_fetch` is offered only in a build that holds it, for a \
                 scheme it takes: {note}"
            );
            assert_eq!(
                note.contains("needs a build of arc with the `opendal` feature"),
                !opendal && remote.starts_with("s3://"),
                "{remote}: {note}"
            );
            assert_eq!(
                note.contains("no fetch arc holds reaches its scheme"),
                !(http || by_opendal || remote.starts_with("s3://")),
                "{remote}: {note}"
            );
            assert!(
                note.ends_with('.') && !note.contains('\n'),
                "{remote}: {note}"
            );
        }
    }

    #[test]
    fn a_file_read_of_an_empty_blank_or_control_path_or_of_a_table_is_refused() {
        let op = operation(READ_FILE).unwrap();
        for path in ["", "  ", "data/a.csv\n", "data/\ta.csv"] {
            let err = op
                .admit(&arguments(serde_json::json!({ "path": path })))
                .expect_err(path)
                .to_string();
            assert!(err.contains("`path`"), "{path:?}: {err}");
        }
        let err = op.admit(&arguments(serde_json::json!({}))).unwrap_err();
        assert!(err.to_string().contains("`path`"), "{err}");
        for path in [
            "data/a.csv",
            "s3://b/k.csv",
            "/tmp/a.csv",
            "data/o'brien.csv",
        ] {
            let admitted = op.admit(&arguments(serde_json::json!({ "path": path })));
            assert!(admitted.is_ok(), "{path} was refused: {admitted:?}");
        }
        for (on, reads) in [
            (Some("orders"), serde_json::json!({})),
            (None, serde_json::json!({ "table": "x" })),
        ] {
            let err = op
                .admit_reads(on, &arguments(reads.clone()))
                .expect_err(&reads.to_string())
                .to_string();
            assert!(err.contains("reads no table"), "{on:?} {reads}: {err}");
        }
        assert!(
            op.admit_reads(None, &arguments(serde_json::json!({})))
                .unwrap()
                .tables()
                .next()
                .is_none()
        );
    }

    #[test]
    fn typed_arguments_split_a_list_of_strings_on_commas_and_trim_each() {
        let given = arguments(serde_json::json!({
            "using": "customer_id, region",
            "kind": "full",
            "condition": "a, b",
        }));
        assert_eq!(
            serde_json::Value::Object(typed_arguments(JOIN_TABLES, given).unwrap()),
            serde_json::json!({
                "using": ["customer_id", "region"],
                "kind": "full",
                "condition": "a, b",
            })
        );
        let empty = typed_arguments(
            JOIN_TABLES,
            arguments(serde_json::json!({ "using": "a,,b" })),
        )
        .unwrap();
        assert_eq!(empty["using"], serde_json::json!(["a", "", "b"]));
        assert!(
            operation(JOIN_TABLES).unwrap().admit(&empty).is_err(),
            "an empty item is admitted"
        );
    }

    #[test]
    fn typed_arguments_read_a_list_opening_with_a_bracket_as_json_so_an_item_can_hold_a_comma() {
        let typed = typed_arguments(
            JOIN_TABLES,
            arguments(serde_json::json!({
                "using": r#"["north, south", " region ", "[units]"]"#,
                "condition": "[a] = [b]",
            })),
        )
        .unwrap();
        assert_eq!(
            serde_json::Value::Object(typed.clone()),
            serde_json::json!({
                "using": ["north, south", " region ", "[units]"],
                "condition": "[a] = [b]",
            }),
            "a JSON list's items are kept as written, and a string argument is not read as JSON"
        );
        let mut one = typed;
        one.remove("condition");
        assert!(
            operation(JOIN_TABLES).unwrap().admit(&one).is_ok(),
            "a JSON list of names is refused by admit"
        );

        let spaced = typed_arguments(
            JOIN_TABLES,
            arguments(serde_json::json!({ "using": r#" ["north, south"]"# })),
        )
        .unwrap();
        assert_eq!(
            spaced["using"],
            serde_json::json!(["north, south"]),
            "a JSON list after a space is split on its commas"
        );

        for given in ["[units]", "[\"a\", ", "[a, b]", " [a, b]"] {
            let err = typed_arguments(
                JOIN_TABLES,
                arguments(serde_json::json!({ "using": given })),
            )
            .unwrap_err()
            .to_string();
            assert!(
                err.contains(
                    "the argument `using` of `join-tables` opens with `[` but is not a JSON list"
                ) && err.contains(r#"`using=["a, b", "c"]`"#),
                "{given:?} was refused with another message: {err}"
            );
        }

        let numbers = typed_arguments(
            JOIN_TABLES,
            arguments(serde_json::json!({ "using": "[1, 2]" })),
        )
        .unwrap();
        assert_eq!(numbers["using"], serde_json::json!([1, 2]));
        assert!(
            operation(JOIN_TABLES).unwrap().admit(&numbers).is_err(),
            "a JSON list of numbers is admitted as column names"
        );
    }

    #[test]
    fn a_fragment_holding_the_sentinel_in_any_case_is_refused() {
        for expression in ["__arc_probe", "amount AS __ARC_PROBE", "'__Arc_Probe'"] {
            let err = probed(DERIVE_COLUMN, "expression", EXPRESSION, expression)
                .unwrap_err()
                .to_string();
            assert!(
                err.contains("holds `__arc_probe`"),
                "{expression:?} was refused with another message: {err}"
            );
        }
    }

    #[test]
    fn a_probe_is_bare_only_when_it_lists_items_and_does_nothing_else() {
        assert_eq!(
            probe_items("SELECT 1 AS a, 2 AS b").map(|i| i.len()),
            Some(2)
        );
        let con = duckdb::Connection::open_in_memory().unwrap();
        assert!(bare_select(&tree(&con, "SELECT amount * 2, note").unwrap()));
        for probe in [
            "SELECT 1 FROM orders",
            "SELECT 1 WHERE true",
            "SELECT 1 GROUP BY 1",
            "SELECT 1 GROUP BY ALL",
            "SELECT 1 HAVING true",
            "SELECT 1 QUALIFY true",
            "SELECT 1 USING SAMPLE 1",
            "SELECT 1 ORDER BY 1",
            "SELECT 1 LIMIT 1",
            "SELECT DISTINCT 1",
            "WITH c AS (SELECT 1) SELECT 1",
            "SELECT 1 UNION SELECT 2",
            "SELECT 1; SELECT 2",
            "SELECT 1)",
            "DROP TABLE orders",
        ] {
            assert!(probe_items(probe).is_none(), "{probe:?} was read as bare");
        }
    }

    // ------------------------------------------------- recording an operation

    /// An operation with the given `parameters`, whose SQL is its `where`.
    fn operation_taking(parameters: fn() -> serde_json::Value) -> Operation {
        Operation {
            long_name: "test-op",
            stage: Stage::Shape,
            summary: "A test operation.",
            reads: &[],
            writes: &[],
            parameters,
            sql: |recording| recording.text("where").to_string(),
            recognised: None,
            checks: None,
            reads_checks: None,
            notes: None,
        }
    }

    #[test]
    fn an_argument_given_without_one_it_depends_on_is_refused_naming_both() {
        let op = operation_taking(|| {
            serde_json::json!({
                "type": "object",
                "properties": { "from": { "type": "string" }, "to": { "type": "string" } },
                "dependentRequired": { "from": ["to"] },
            })
        });
        assert!(
            op.admit(&arguments(serde_json::json!({ "to": "b" })))
                .is_ok()
        );
        assert!(
            op.admit(&arguments(serde_json::json!({ "from": "a", "to": "b" })))
                .is_ok()
        );
        let err = op
            .admit(&arguments(serde_json::json!({ "from": "a" })))
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("the argument `from` of `test-op` needs `to` as well"),
            "the refusal does not name both arguments: {err}"
        );
    }

    fn arguments(value: serde_json::Value) -> serde_json::Map<String, serde_json::Value> {
        value.as_object().expect("an object").clone()
    }

    /// The [`operation_taking`] test operation reading a table, then another
    /// table, then a list of at least one table, then a column of the first: a
    /// role of each shape [`Operation::admit_reads`] admits and refuses. Neither
    /// table after the first is required, so a request may name either alone.
    fn operation_reading() -> Operation {
        Operation {
            reads: &[
                Role {
                    name: "table",
                    kind: "table",
                    list: false,
                    required: true,
                    of: None,
                    min_items: None,
                    description: "The table first read.",
                },
                Role {
                    name: "other",
                    kind: "table",
                    list: false,
                    required: false,
                    of: None,
                    min_items: None,
                    description: "One more table.",
                },
                Role {
                    name: "others",
                    kind: "table",
                    list: true,
                    required: false,
                    of: None,
                    min_items: Some(1),
                    description: "A list of tables.",
                },
                Role {
                    name: "column",
                    kind: "column",
                    list: false,
                    required: false,
                    of: Some("table"),
                    min_items: None,
                    description: "A column of the first table.",
                },
            ],
            notes: Some(|_| vec!["The test operation read its tables.".to_string()]),
            ..operation_taking(|| serde_json::json!({ "type": "object" }))
        }
    }

    #[test]
    fn on_alone_or_reads_table_alone_fills_the_table_role() {
        let op = operation_reading();
        for (on, given) in [
            (Some("orders"), serde_json::json!({})),
            (None, serde_json::json!({ "table": "orders" })),
        ] {
            let reads = op
                .admit_reads(on, &arguments(given.clone()))
                .unwrap_or_else(|e| panic!("on {on:?} with {given} is refused: {e}"));
            assert_eq!(reads.one("table"), "orders");
            assert_eq!(reads.tables().collect::<Vec<_>>(), ["orders"]);
        }
    }

    #[test]
    fn on_beside_reads_table_is_refused_naming_both() {
        let err = operation_reading()
            .admit_reads(
                Some("orders"),
                &arguments(serde_json::json!({ "table": "orders" })),
            )
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("`on`") && err.contains("`table`"),
            "the refusal does not name `on` and `table`: {err}"
        );
    }

    #[test]
    fn on_beside_another_role_is_admitted_and_every_table_is_read_in_role_order() {
        let reads = operation_reading()
            .admit_reads(
                Some("orders"),
                &arguments(serde_json::json!({ "others": ["a", "b"], "other": "customers" })),
            )
            .unwrap();
        assert_eq!(reads.one("table"), "orders");
        assert_eq!(reads.one("other"), "customers");
        assert_eq!(reads.list("others"), ["a", "b"]);
        assert_eq!(
            reads.tables().collect::<Vec<_>>(),
            ["orders", "customers", "a", "b"]
        );
        assert_eq!(reads.one("nope"), "", "a role not read gives no table");
        assert!(
            reads.list("nope").is_empty(),
            "a role not read gives no list"
        );
    }

    #[test]
    fn each_read_the_operation_does_not_admit_is_refused_naming_its_role() {
        let op = operation_reading();
        for (on, given, named) in [
            (None, serde_json::json!({}), ["`table`", "none was given"]),
            (
                Some("orders"),
                serde_json::json!({ "nope": "x" }),
                ["`nope`", "reads no role"],
            ),
            (
                Some("orders"),
                serde_json::json!({ "other": ["a", "b"] }),
                ["`other`", "not a list"],
            ),
            (
                Some("orders"),
                serde_json::json!({ "others": "a" }),
                ["`others`", "a list"],
            ),
            (
                Some("orders"),
                serde_json::json!({ "others": [] }),
                ["`others`", "at least 1"],
            ),
            (
                Some("orders"),
                serde_json::json!({ "column": "x" }),
                ["`column`", "a request does not fill"],
            ),
            (
                Some("orders"),
                serde_json::json!({ "other": 7 }),
                ["`other`", "not 7"],
            ),
            (
                Some("orders"),
                serde_json::json!({ "others": ["a", 7] }),
                ["`others`", "not [\"a\",7]"],
            ),
        ] {
            let err = op
                .admit_reads(on, &arguments(given.clone()))
                .err()
                .unwrap_or_else(|| panic!("on {on:?} with {given} was admitted"))
                .to_string();
            for name in named {
                assert!(
                    err.contains(name),
                    "the refusal of {given} does not say {name}: {err}"
                );
            }
        }
    }

    #[test]
    fn an_operation_that_reads_no_table_refuses_on_and_every_role() {
        let op = operation_taking(|| serde_json::json!({ "type": "object" }));
        let reads = op.admit_reads(None, &serde_json::Map::new()).unwrap();
        assert_eq!(reads.tables().count(), 0);
        for (on, given) in [
            (Some("orders"), serde_json::json!({})),
            (None, serde_json::json!({ "table": "orders" })),
        ] {
            let err = op
                .admit_reads(on, &arguments(given.clone()))
                .unwrap_err()
                .to_string();
            assert!(
                err.contains("`test-op` reads no table"),
                "on {on:?} with {given}: {err}"
            );
        }
    }

    #[test]
    fn the_command_line_gives_a_list_role_a_list_and_a_single_role_given_twice_a_list_to_refuse() {
        let op = operation_reading();
        let pairs = |given: &[(&str, &str)]| -> Vec<(String, String)> {
            given
                .iter()
                .map(|(role, table)| (role.to_string(), table.to_string()))
                .collect()
        };
        assert_eq!(
            serde_json::Value::Object(op.typed_reads(&pairs(&[
                ("table", "orders"),
                ("others", "a"),
                ("other", "customers"),
                ("others", "b"),
            ]))),
            serde_json::json!({ "table": "orders", "others": ["a", "b"], "other": "customers" })
        );
        assert_eq!(
            serde_json::Value::Object(op.typed_reads(&pairs(&[("others", "a")]))),
            serde_json::json!({ "others": ["a"] }),
            "one value of a list role is a list of one"
        );
        let twice = op.typed_reads(&pairs(&[("other", "a"), ("other", "b")]));
        assert_eq!(
            serde_json::Value::Object(twice.clone()),
            serde_json::json!({ "other": ["a", "b"] })
        );
        let err = op
            .admit_reads(Some("orders"), &twice)
            .unwrap_err()
            .to_string();
        assert!(err.contains("`other`"), "{err}");
        assert_eq!(
            serde_json::Value::Object(typed_reads("filter-rows", &pairs(&[("table", "orders")]))),
            serde_json::json!({ "table": "orders" })
        );
    }

    #[test]
    fn the_header_names_every_table_read_in_role_order_and_none_when_none_is_read() {
        let reads = operation_reading()
            .admit_reads(
                Some("orders"),
                &arguments(serde_json::json!({ "other": "customers" })),
            )
            .unwrap();
        assert_eq!(
            provenance("test-op", &reads),
            "test-op on orders, customers"
        );
        assert_eq!(provenance("test-op", &Reads::default()), "test-op");
    }

    /// A protocol at `dir` whose two steps make the tables `orders` and
    /// `customers`.
    fn shop_of_two_tables(dir: &Path) {
        std::fs::create_dir_all(dir.join("models")).unwrap();
        std::fs::write(
            dir.join("arcform.yaml"),
            "name: shop\nsteps:\n  - name: orders\n    sql: models/01_orders.sql\n  \
             - name: customers\n    sql: models/02_customers.sql\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("models/01_orders.sql"),
            "CREATE TABLE orders AS SELECT 1 AS id;\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("models/02_customers.sql"),
            "CREATE TABLE customers AS SELECT 1 AS id;\n",
        )
        .unwrap();
    }

    #[test]
    fn a_recording_checks_each_table_it_reads_names_them_all_and_carries_its_notes() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("shop");
        shop_of_two_tables(&dir);
        let history = crate::history::LocalHistory::at_root(root.path().join("history"));
        let arguments = arguments(serde_json::json!({
            "where": "CREATE OR REPLACE TABLE \"both\" AS SELECT 1 AS id;",
        }));
        let request = |reads| OperationRequest {
            long_name: "test-op",
            on: Some("orders"),
            reads,
            name: "both",
            arguments: &arguments,
            description: None,
        };
        let op = operation_reading();

        let missing = serde_json::json!({ "others": ["customers", "missing"] });
        let before = std::fs::read(dir.join("arcform.yaml")).unwrap();
        let err = op
            .record(&dir, &request(missing.as_object().unwrap()), &history)
            .unwrap_err()
            .to_string();
        assert!(err.contains("`missing`"), "{err}");
        assert_eq!(std::fs::read(dir.join("arcform.yaml")).unwrap(), before);
        assert!(!dir.join("models/03_both.sql").exists());

        let given = serde_json::json!({ "other": "customers" });
        let recorded = op
            .record(&dir, &request(given.as_object().unwrap()), &history)
            .unwrap();
        assert_eq!(recorded.model, Path::new("models/03_both.sql"));
        assert_eq!(recorded.notes, ["The test operation read its tables."]);
        let model = std::fs::read_to_string(dir.join(&recorded.model)).unwrap();
        assert_eq!(
            model.lines().next(),
            Some("-- generated: test-op on orders, customers")
        );
    }

    /// The two clauses arc parse-checks, named as [`Clause::of`] names them, for
    /// the [`one_statement`] tests that call it directly.
    const WHERE: Clause = Clause {
        keyword: "WHERE",
        noun: "condition",
    };
    const ORDER_BY: Clause = Clause {
        keyword: "ORDER BY",
        noun: "order",
    };

    #[test]
    fn a_clause_is_chosen_by_x_kind_and_only_for_the_two_arc_checks() {
        let condition = Clause::of(&serde_json::json!("condition")).expect("condition is a clause");
        assert_eq!((condition.keyword, condition.noun), ("WHERE", "condition"));
        let order = Clause::of(&serde_json::json!("order")).expect("order is a clause");
        assert_eq!((order.keyword, order.noun), ("ORDER BY", "order"));
        // Any other annotation names no clause, so its value is not parse-checked;
        // this is also what pins the two arms above from being widened to a `_`
        // that would answer every x-kind.
        for other in [
            serde_json::json!("sort"),
            serde_json::json!(""),
            serde_json::json!(null),
            serde_json::json!(1),
        ] {
            assert!(Clause::of(&other).is_none(), "{other} was read as a clause");
        }
    }

    #[test]
    fn an_open_schema_admits_an_argument_it_does_not_name() {
        let op = operation_taking(
            || serde_json::json!({ "type": "object", "properties": { "a": { "type": "string" } } }),
        );
        assert!(op.admit(&arguments(serde_json::json!({ "b": 1 }))).is_ok());
    }

    #[test]
    fn a_value_of_the_wrong_type_is_refused_naming_the_argument_and_its_type() {
        let op = operation(FILTER_ROWS).unwrap();
        let err = op
            .admit(&arguments(serde_json::json!({ "where": 100 })))
            .unwrap_err()
            .to_string();
        assert!(err.contains("`where`") && err.contains("string"), "{err}");
    }

    #[test]
    fn only_a_value_annotated_as_a_condition_is_held_to_one_statement() {
        let op = operation_taking(|| {
            serde_json::json!({
                "type": "object",
                "properties": {
                    "label": { "type": "string" },
                    "where": { "type": "string", "x-kind": "condition" },
                },
            })
        });
        // The same text — a `;` before a second, parseable statement — passes as
        // a plain `label` and is refused as a `where`, because only the value
        // annotated `x-kind: condition` is held to one statement.
        assert!(
            op.admit(&arguments(
                serde_json::json!({ "label": "a > 1; DROP TABLE t" })
            ))
            .is_ok()
        );
        assert!(
            op.admit(&arguments(
                serde_json::json!({ "where": "a > 1; DROP TABLE t" })
            ))
            .is_err()
        );
    }

    #[test]
    fn a_terminator_is_found_where_duckdb_ends_a_statement() {
        // Refused: DuckDB parses a second statement, so the `;` is a real
        // terminator — a `;` outside every string and comment with more SQL
        // after it. This is what would make the recorded step more than the
        // operation.
        for condition in [
            "a > 1; DROP TABLE orders",
            "a > 1;\nDROP TABLE orders", // a newline does not hide the terminator
            "1 = 1; SELECT 42",
        ] {
            assert!(
                one_statement("where", WHERE, condition).is_err(),
                "{condition:?} was admitted"
            );
        }
        // Recorded: DuckDB parses exactly one statement. A `;` inside a string
        // or a comment stays there, whatever DuckDB's own rule for where that
        // string or comment ends; a bare trailing `;`, and an empty statement
        // after it, add no second statement. Whether such a condition binds is a
        // later parse's to judge.
        for condition in [
            "a = ';'",
            "a > 1 -- ;",
            "a > 1 /* ; */",
            "\"a;b\" > 1",
            "$$;$$ = a",
            "a > 1;",  // bare trailing terminator: one statement, nothing after
            "a > 1;;", // ... and an empty statement after it is still nothing
            "amount > 100 UNION ALL SELECT * FROM orders", // one statement; a bind is a later parse's
        ] {
            assert!(
                one_statement("where", WHERE, condition).is_ok(),
                "{condition:?} was refused"
            );
        }
    }

    /// A probe DuckDB cannot parse at all counts `0`, and is refused, not
    /// recorded. `arc run` runs the statements the `duckdb` CLI can read in a
    /// step's file before it reaches the one it cannot, so a runnable
    /// `;`-terminated prefix with an unparseable tail — a bare word, or a `.`
    /// dot-command — would drop a table on a run though the probe as a whole
    /// does not parse. Round two read a `0` as one statement's worth of text and
    /// admitted these; round three refuses them, since arc cannot confirm they
    /// are one statement.
    #[test]
    fn a_probe_duckdb_cannot_parse_at_all_is_refused() {
        for condition in [
            "amount > 100; DROP TABLE orders; zzz", // runnable DROP, unparseable word after
            "amount > 100; DROP TABLE orders;\n.print done", // ... a `.` dot-command after
            "a = 'b;",                              // an unterminated string
            "a > 1; /*", // a runnable prefix, then an unterminated block comment
        ] {
            let refusal = one_statement("where", WHERE, condition);
            assert!(refusal.is_err(), "{condition:?} was admitted");
            let message = refusal.unwrap_err().to_string();
            assert!(
                message.contains("`where`"),
                "{condition:?}: the refusal does not name the argument"
            );
            // The count-0 message, distinct from the more-than-one-statement one:
            // deleting the `0` arm would route these through the `;` message and
            // redden here, not just leave them refused.
            assert!(
                message.contains("is not one SQL statement DuckDB can parse"),
                "{condition:?}: the refusal is not the cannot-parse one: {message}"
            );
        }
    }

    #[test]
    fn quote_ident_doubles_an_embedded_quote() {
        // The step's name is always quoted, even a plain one, so the model's
        // CREATE line reads `CREATE OR REPLACE TABLE "big_orders" AS`.
        assert_eq!(quote_ident("big_orders"), "\"big_orders\"");
        // A `"` in the name — `valid_step_name` admits one — is doubled, so the
        // CREATE parses. Removing the doubling reddens this (the mutation that
        // survived round one); a bare `"a"b"` would not parse as one identifier.
        assert_eq!(quote_ident("a\"b"), "\"a\"\"b\"");
    }

    #[test]
    fn the_from_table_is_quoted_only_when_a_bare_name_would_not_carry_it() {
        // A plain identifier is written bare, so the model's line reads
        // `FROM orders` and DuckDB folds the reference as it did before.
        assert_eq!(from_ident("orders"), "orders");
        assert_eq!(from_ident("big_orders"), "big_orders");
        // A name a step could only have made quoted is quoted here, each `"`
        // doubled, so it cannot break out of the `FROM`. Writing it bare — the
        // round-one behaviour — reddens each of these.
        assert_eq!(from_ident("weird; drop"), "\"weird; drop\"");
        assert_eq!(from_ident("a\"b"), "\"a\"\"b\"");
        assert_eq!(from_ident("has space"), "\"has space\"");
        assert_eq!(from_ident("1st"), "\"1st\"");
        // A reserved word is a name of only plain characters that DuckDB does not
        // read bare as a table, so it is quoted, in either case. Writing it bare
        // reddens each of these.
        assert_eq!(from_ident("order"), "\"order\"");
        assert_eq!(from_ident("ORDER"), "\"ORDER\"");
        // A word DuckDB lists as a keyword and reads bare as a table is written
        // as an ordinary name is. Quoting each keyword reddens each of these.
        assert_eq!(from_ident("data"), "data");
        assert_eq!(from_ident("Data"), "Data");
    }

    /// Each word `duckdb_keywords()` lists, as listed and in upper case, names a
    /// column, and a hide of it is a step DuckDB runs that leaves out that column
    /// and no other. A column written bare where DuckDB does not read it bare as
    /// that column reddens this, with the word and the step it wrote.
    #[test]
    fn a_hide_of_a_column_named_with_each_keyword_duckdb_lists_leaves_out_that_column() {
        let con = duckdb::Connection::open_in_memory().unwrap();
        let listed: Vec<String> = con
            .prepare("SELECT keyword_name FROM duckdb_keywords()")
            .unwrap()
            .query_map([], |row| row.get::<_, String>(0))
            .unwrap()
            .map(|word| word.unwrap())
            .collect();
        for word in listed
            .iter()
            .flat_map(|word| [word.clone(), word.to_uppercase()])
        {
            let named = if word.eq_ignore_ascii_case("kept") {
                "other"
            } else {
                "kept"
            };
            con.execute_batch(&format!(
                "CREATE OR REPLACE TABLE t AS SELECT 7 AS \"{named}\", 8 AS \"{word}\""
            ))
            .unwrap_or_else(|e| panic!("DuckDB makes no column called {word:?}: {e}"));
            let arguments = serde_json::json!({ "column": word })
                .as_object()
                .unwrap()
                .clone();
            let step = hide_column_sql(&Recording {
                name: "hidden",
                on: "t",
                reads: &Reads::default(),
                arguments: &arguments,
            });
            con.execute_batch(&step).unwrap_or_else(|e| {
                panic!("hide-column of a column named {word:?} does not run:\n{step}\n{e}")
            });
            let columns: Vec<String> = con
                .prepare("SELECT name FROM pragma_table_info('hidden')")
                .unwrap()
                .query_map([], |row| row.get::<_, String>(0))
                .unwrap()
                .map(|name| name.unwrap())
                .collect();
            assert_eq!(
                columns,
                [named],
                "hide-column of a column named {word:?} left the wrong columns:\n{step}"
            );
        }
    }

    /// Each word `duckdb_keywords()` lists, as listed and in upper case, names a
    /// column, and a rename of it is a step DuckDB runs: with the word as the old
    /// name, from a table made with it, and as the new name, for a column called
    /// something else. Either way the columns that result are the two, the renamed
    /// one in its place. A name written bare where DuckDB does not read it bare as
    /// that column reddens this, with the word and the step it wrote.
    #[test]
    fn a_rename_of_a_column_named_with_each_keyword_duckdb_lists_renames_that_column() {
        let con = duckdb::Connection::open_in_memory().unwrap();
        let listed: Vec<String> = con
            .prepare("SELECT keyword_name FROM duckdb_keywords()")
            .unwrap()
            .query_map([], |row| row.get::<_, String>(0))
            .unwrap()
            .map(|word| word.unwrap())
            .collect();
        for word in listed
            .iter()
            .flat_map(|word| [word.clone(), word.to_uppercase()])
        {
            let other = if word.eq_ignore_ascii_case("kept") {
                "other"
            } else {
                "kept"
            };
            // (the table's columns, the column renamed, its new name, the result)
            let cases = [
                (
                    [word.as_str(), other],
                    word.as_str(),
                    "fresh",
                    ["fresh", other],
                ),
                ([other, "old"], "old", word.as_str(), [other, word.as_str()]),
            ];
            for (made, column, to, expected) in cases {
                con.execute_batch(&format!(
                    "CREATE OR REPLACE TABLE t AS SELECT 7 AS \"{}\", 8 AS \"{}\"",
                    made[0], made[1]
                ))
                .unwrap_or_else(|e| panic!("DuckDB makes no column called {word:?}: {e}"));
                let arguments = serde_json::json!({ "column": column, "to": to })
                    .as_object()
                    .unwrap()
                    .clone();
                let step = rename_column_sql(&Recording {
                    name: "renamed",
                    on: "t",
                    reads: &Reads::default(),
                    arguments: &arguments,
                });
                con.execute_batch(&step).unwrap_or_else(|e| {
                    panic!("rename-column of {column:?} to {to:?} does not run:\n{step}\n{e}")
                });
                let columns: Vec<String> = con
                    .prepare("SELECT name FROM pragma_table_info('renamed')")
                    .unwrap()
                    .query_map([], |row| row.get::<_, String>(0))
                    .unwrap()
                    .map(|name| name.unwrap())
                    .collect();
                assert_eq!(
                    columns, expected,
                    "rename-column of {column:?} to {to:?} left the wrong columns:\n{step}"
                );
            }
        }
    }

    /// Each word `duckdb_keywords()` lists, as listed and in upper case, names a
    /// table, and a filter and a sort recorded on it are steps DuckDB runs and
    /// that read that table. The list is asked of the DuckDB arc is linked with,
    /// so a word DuckDB adds is in it. A name written bare where DuckDB does not
    /// read it bare reddens this, with the word and the step it wrote.
    #[test]
    fn a_filter_and_a_sort_on_a_table_named_with_each_keyword_duckdb_lists_read_that_table() {
        let con = duckdb::Connection::open_in_memory().unwrap();
        let listed: Vec<String> = con
            .prepare("SELECT keyword_name FROM duckdb_keywords()")
            .unwrap()
            .query_map([], |row| row.get::<_, String>(0))
            .unwrap()
            .map(|word| word.unwrap())
            .collect();
        for named in ["order", "data"] {
            assert!(
                listed.iter().any(|word| word == named),
                "duckdb_keywords() lists no `{named}`, so this test reads no reserved word and no \
                 word DuckDB reads bare"
            );
        }
        let arguments = serde_json::json!({ "where": "amount > 1", "order_by": "amount" })
            .as_object()
            .unwrap()
            .clone();
        type Writes = fn(&Recording) -> String;
        let operations: [(&str, Writes); 2] = [
            ("filter-rows", filter_rows_sql),
            ("sort-rows", sort_rows_sql),
        ];
        for word in listed
            .iter()
            .flat_map(|word| [word.clone(), word.to_uppercase()])
        {
            con.execute_batch(&format!(
                "CREATE OR REPLACE TABLE \"{word}\" AS SELECT 7 AS amount, '{word}' AS marker"
            ))
            .unwrap_or_else(|e| panic!("DuckDB makes no table called {word:?}: {e}"));
            for (operation, sql) in operations {
                let step = sql(&Recording {
                    name: "kept",
                    on: &word,
                    reads: &Reads::default(),
                    arguments: &arguments,
                });
                con.execute_batch(&step).unwrap_or_else(|e| {
                    panic!("{operation} on a table named {word:?} does not run:\n{step}\n{e}")
                });
                let marker: String = con
                    .query_row("SELECT marker FROM kept", [], |row| row.get(0))
                    .unwrap();
                assert_eq!(
                    marker, word,
                    "{operation} on a table named {word:?} read another table:\n{step}"
                );
                con.execute_batch("DROP TABLE kept").unwrap();
            }
        }
    }

    /// The two inputs round one admitted, because its `statement_byte_ranges`
    /// splitter read a string escape and a comment end differently from DuckDB.
    /// DuckDB's own parser ends the `E'\''` string at the escaped-then-closed
    /// quote and the `--` comment at the carriage return, so each carries a
    /// top-level `;` and a second statement, and each is refused. The lower-case
    /// `e'...'` is the same string literal.
    #[test]
    fn the_forms_a_hand_written_splitter_missed_are_refused() {
        for condition in [
            r"note = E'\'' ; DROP TABLE orders ; --'",
            r"note = e'\'' ; DROP TABLE orders ; --'",
            "amount > 100 --\r; DROP TABLE orders",
        ] {
            assert!(
                one_statement("where", WHERE, condition).is_err(),
                "{condition:?} was admitted"
            );
        }
    }

    /// An order is held to one statement by the `ORDER BY` probe, not the `WHERE`
    /// one: `amount desc` parses after `ORDER BY` and would not after `WHERE`, so
    /// the clause is what admits it. A refusal calls it an order and names its
    /// argument, and the two refusals are told apart by their wording.
    #[test]
    fn an_order_is_held_to_one_statement_by_its_own_probe_and_named_an_order() {
        // Recorded: DuckDB parses `SELECT 1 ORDER BY <order>` as one statement,
        // including a multi-column order and one carrying a `;` inside a comment
        // or a trailing `LIMIT` a later parse would judge.
        for order in [
            "amount desc",
            "region, amount desc",
            "amount desc LIMIT 1",
            "amount desc /* ; */",
            "note = 'a;b', amount desc",
        ] {
            assert!(
                one_statement("order_by", ORDER_BY, order).is_ok(),
                "{order:?} was refused"
            );
        }

        // Refused as more than one statement — a real terminator.
        let two = one_statement("order_by", ORDER_BY, "amount desc; DROP TABLE orders")
            .unwrap_err()
            .to_string();
        assert!(
            two.contains("the order `order_by`") && two.contains("`;`"),
            "a terminator refusal names the order and the `;`: {two}"
        );

        // Refused as a probe DuckDB cannot parse whole (count 0), with the message
        // distinct from the terminator one so its arm is pinned.
        let zero = one_statement("order_by", ORDER_BY, "amount desc; DROP TABLE orders; zzz")
            .unwrap_err()
            .to_string();
        assert!(
            zero.contains("the order `order_by`")
                && zero.contains("is not one SQL statement DuckDB can parse"),
            "a cannot-parse refusal names the order and says it cannot parse: {zero}"
        );
    }

    #[test]
    fn each_json_schema_type_admits_its_own_values_only() {
        let values = [
            ("string", serde_json::json!("a")),
            ("boolean", serde_json::json!(true)),
            ("integer", serde_json::json!(3)),
            ("number", serde_json::json!(2.5)),
            ("array", serde_json::json!([])),
            ("object", serde_json::json!({})),
            ("null", serde_json::Value::Null),
        ];
        for (ty, _) in &values {
            for (other, value) in &values {
                let admitted = is_of_type(value, ty);
                let expected = ty == other || (*ty == "number" && *other == "integer");
                assert_eq!(admitted, expected, "{value} as a {ty}");
            }
        }
        assert!(is_of_type(&serde_json::json!(u64::MAX), "integer"));
        assert!(is_of_type(&serde_json::json!("a"), "no-such-type"));
    }

    #[test]
    fn the_table_is_one_a_step_makes_in_any_case_and_not_a_file_it_writes() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("models")).unwrap();
        std::fs::write(
            dir.path().join(MANIFEST_FILENAME),
            "name: shop\nsteps:\n  - name: orders\n    sql: models/orders.sql\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("models/orders.sql"),
            "CREATE TABLE orders AS SELECT 1 AS id;\nCOPY orders TO 'build/orders.csv';\n",
        )
        .unwrap();
        assert!(made_by_a_step(dir.path(), "orders").is_ok());
        assert!(made_by_a_step(dir.path(), "ORDERS").is_ok());
        let err = made_by_a_step(dir.path(), "build/orders.csv").unwrap_err();
        assert!(err.to_string().contains("`build/orders.csv`"), "{err}");
    }

    // ------------------------------------------ rewriting a SQL step in place

    /// The shop of two tables with a third step, `big`, recorded from a filter
    /// of `orders`, and the history store the tests rewrite through.
    fn shop_with_a_filter(root: &Path) -> (PathBuf, crate::history::LocalHistory) {
        let dir = root.join("shop");
        shop_of_two_tables(&dir);
        let history = crate::history::LocalHistory::at_root(root.join("history"));
        let request = SqlRequest {
            sql: "SELECT * FROM orders WHERE id > 0",
            name: "big",
            description: Some("Orders worth keeping."),
        };
        let recorded = record_sql(&dir, &request, &history).unwrap();
        assert_eq!(recorded.model, Path::new("models/03_big.sql"));
        (dir, history)
    }

    fn model_of(dir: &Path) -> String {
        std::fs::read_to_string(dir.join("models/03_big.sql")).unwrap()
    }

    #[test]
    fn a_filter_rewritten_as_another_filter_stays_the_operations_step() {
        let root = tempfile::tempdir().unwrap();
        let (dir, history) = shop_with_a_filter(root.path());
        let manifest = std::fs::read(dir.join(MANIFEST_FILENAME)).unwrap();

        let rewritten =
            rewrite_sql(&dir, "big", "SELECT * FROM orders WHERE id > 10", &history).unwrap();
        assert_eq!(rewritten.model, Path::new("models/03_big.sql"));
        assert_eq!(
            rewritten.operation,
            Some((FILTER_ROWS, Some("orders".to_string())))
        );
        assert!(rewritten.changed);

        let model = model_of(&dir);
        assert!(sql_is_generated(&model), "{model}");
        let read = read_step(&dir, "big").unwrap();
        assert_eq!(read["operation"], FILTER_ROWS);
        assert_eq!(read["arguments"]["where"], "id > 10");
        assert_eq!(read["as_recorded"], true);
        assert_eq!(
            std::fs::read(dir.join(MANIFEST_FILENAME)).unwrap(),
            manifest,
            "the manifest is not touched"
        );
    }

    #[test]
    fn an_edit_past_the_operation_drops_the_header_and_keeps_the_step_in_place() {
        let root = tempfile::tempdir().unwrap();
        let (dir, history) = shop_with_a_filter(root.path());
        let manifest = std::fs::read(dir.join(MANIFEST_FILENAME)).unwrap();
        // The whole file as an editor holds it, edited past a filter.
        let edited = model_of(&dir).replace("id > 0;", "id > 0\nORDER BY id DESC;");

        let rewritten = rewrite_sql(&dir, "big", &edited, &history).unwrap();
        assert_eq!(rewritten.operation, None);
        let model = model_of(&dir);
        assert!(!sql_is_generated(&model), "{model}");
        assert!(!model.contains(OPERATION_RECORD), "{model}");
        assert!(
            model.starts_with("CREATE OR REPLACE TABLE \"big\" AS\nSELECT *\nFROM orders\n"),
            "{model}"
        );
        assert!(model.contains("ORDER BY id DESC"), "{model}");
        assert_eq!(
            read_step(&dir, "big").unwrap()["operation"],
            serde_json::Value::Null
        );
        assert_eq!(
            std::fs::read(dir.join(MANIFEST_FILENAME)).unwrap(),
            manifest
        );
        let loaded = Manifest::load(&dir).unwrap();
        let names: Vec<&str> = loaded.steps.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["orders", "customers", "big"]);

        // The analyst's file sent back as it stands is the same bytes again.
        let again = rewrite_sql(&dir, "big", &model, &history).unwrap();
        assert!(!again.changed);
        assert_eq!(model_of(&dir), model);
    }

    #[test]
    fn the_generated_file_sent_back_unchanged_writes_and_records_nothing() {
        let root = tempfile::tempdir().unwrap();
        let (dir, history) = shop_with_a_filter(root.path());
        let model = model_of(&dir);
        let file = dir.join("models/03_big.sql");
        let entries = history.entries_for_file(&file).unwrap().len();

        let rewritten = rewrite_sql(&dir, "big", &model, &history).unwrap();
        assert!(!rewritten.changed);
        assert_eq!(
            rewritten.operation,
            Some((FILTER_ROWS, Some("orders".to_string())))
        );
        assert_eq!(model_of(&dir), model);
        assert_eq!(history.entries_for_file(&file).unwrap().len(), entries);
    }

    #[test]
    fn an_unchanged_model_of_an_operation_arc_reads_no_statement_as_keeps_its_header() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("shop");
        shop_of_two_tables(&dir);
        let history = crate::history::LocalHistory::at_root(root.path().join("history"));
        let arguments = arguments(serde_json::json!({ "order_by": "id DESC" }));
        let request = OperationRequest {
            long_name: SORT_ROWS,
            on: Some("orders"),
            reads: &serde_json::Map::new(),
            name: "sorted",
            arguments: &arguments,
            description: None,
        };
        let recorded = record_operation(&dir, &request, &history).unwrap();
        let file = dir.join(&recorded.model);
        let model = std::fs::read_to_string(&file).unwrap();
        let entries = history.entries_for_file(&file).unwrap().len();

        let rewritten = rewrite_sql(&dir, "sorted", &model, &history).unwrap();
        assert!(!rewritten.changed);
        assert_eq!(
            rewritten.operation,
            Some((SORT_ROWS, Some("orders".to_string())))
        );
        assert_eq!(std::fs::read_to_string(&file).unwrap(), model);
        assert_eq!(history.entries_for_file(&file).unwrap().len(), entries);
        assert_eq!(read_step(&dir, "sorted").unwrap()["as_recorded"], true);
    }

    #[test]
    fn a_script_of_several_statements_is_written_as_typed() {
        let root = tempfile::tempdir().unwrap();
        let (dir, history) = shop_with_a_filter(root.path());
        let script = "CREATE OR REPLACE MACRO doubled(x) AS x * 2;\n\
                      SET VARIABLE floor = 5;\n\
                      CREATE OR REPLACE TABLE \"big\" AS\n\
                      SELECT doubled(id) AS id FROM orders WHERE id > getvariable('floor');";

        let rewritten = rewrite_sql(&dir, "big", script, &history).unwrap();
        assert_eq!(rewritten.operation, None);
        assert_eq!(model_of(&dir), format!("{script}\n"));
    }

    #[test]
    fn a_rewrite_keeps_the_text_it_replaces_in_the_files_history() {
        let root = tempfile::tempdir().unwrap();
        let (dir, history) = shop_with_a_filter(root.path());
        let file = dir.join("models/03_big.sql");
        let analyst = "-- kept by hand\nSELECT id FROM orders ORDER BY id";
        rewrite_sql(&dir, "big", analyst, &history).unwrap();
        let written = model_of(&dir);

        rewrite_sql(&dir, "big", "SELECT * FROM orders WHERE id > 3", &history).unwrap();
        let entries = history.entries_for_file(&file).unwrap();
        let texts: Vec<String> = entries
            .iter()
            .map(|entry| history.read_for_file(&file, &entry.id).unwrap())
            .collect();
        assert!(texts.contains(&written), "{texts:#?}");
    }

    #[test]
    fn a_rewrite_is_refused_with_the_protocol_untouched() {
        let root = tempfile::tempdir().unwrap();
        let (dir, history) = shop_with_a_filter(root.path());
        let manifest = std::fs::read(dir.join(MANIFEST_FILENAME)).unwrap();
        let model = model_of(&dir);
        let refusal = |step: &str, sql: &str| {
            rewrite_sql(&dir, step, sql, &history)
                .expect_err("refused")
                .to_string()
        };

        let err = refusal("big", "SELEC * FROM orders");
        assert!(err.contains("cannot parse"), "{err}");
        let err = refusal("big", "-- only a comment");
        assert!(err.contains("cannot parse"), "{err}");
        let err = refusal("missing", "SELECT 1");
        assert!(err.contains("no step named `missing`"), "{err}");
        let err = refusal("big", "SELECT * FROM nowhere WHERE id > 1");
        assert!(err.contains("`nowhere`"), "{err}");
        let err = refusal("big", "SELECT * FROM big WHERE id > 1");
        assert!(
            err.contains("no step before it") && err.contains("`big`"),
            "{err}"
        );
        let err = refusal("orders", "SELECT * FROM customers WHERE id > 1");
        assert!(err.contains("`customers`"), "{err}");
        let err = refusal(
            "big",
            "-- generated: a\n-- generated: b\nSELECT 1;\nSELECT 2;",
        );
        assert!(err.contains(GENERATED_MARKER), "{err}");

        assert_eq!(
            std::fs::read(dir.join(MANIFEST_FILENAME)).unwrap(),
            manifest
        );
        assert_eq!(model_of(&dir), model);
    }

    #[test]
    fn a_step_with_no_model_or_one_outside_the_folder_is_refused() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("p");
        std::fs::create_dir_all(dir.join("models")).unwrap();
        let outside = root.path().join("outside.sql");
        std::fs::write(&outside, "SELECT 1;\n").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&outside, dir.join("models/linked.sql")).unwrap();
        std::fs::write(
            dir.join(MANIFEST_FILENAME),
            "name: p\nsteps:\n  - name: shell\n    command: echo hi\n  \
             - name: escapes\n    sql: ../outside.sql\n  \
             - name: linked\n    sql: models/linked.sql\n  \
             - name: gone\n    sql: models/gone.sql\n",
        )
        .unwrap();
        let history = crate::history::LocalHistory::at_root(root.path().join("history"));
        let refusal = |step: &str| {
            rewrite_sql(&dir, step, "SELECT 2", &history)
                .expect_err("refused")
                .to_string()
        };

        assert!(refusal("shell").contains("no `sql:` file"));
        assert!(refusal("escapes").contains("outside the Protocol folder"));
        #[cfg(unix)]
        assert!(refusal("linked").contains("outside the Protocol folder"));
        assert!(matches!(
            rewrite_sql(&dir, "gone", "SELECT 2", &history),
            Err(Error::SqlFileNotFound { .. })
        ));
        assert_eq!(std::fs::read_to_string(&outside).unwrap(), "SELECT 1;\n");
    }

    #[test]
    fn the_header_and_the_step_table_line_are_read_off_only_where_arc_writes_them() {
        assert_eq!(
            without_generated_header("-- generated: f\n-- operation: {}\nSELECT 1"),
            "SELECT 1"
        );
        assert_eq!(
            without_generated_header("-- generated: f\nSELECT 1"),
            "SELECT 1"
        );
        assert_eq!(
            without_generated_header("-- mine\nSELECT 1"),
            "-- mine\nSELECT 1"
        );
        assert_eq!(
            query_of_step_table("big", "CREATE OR REPLACE TABLE \"big\" AS\nSELECT 1;\n"),
            Some("SELECT 1;\n")
        );
        assert_eq!(
            query_of_step_table("big", "CREATE OR REPLACE TABLE other AS SELECT 1"),
            None
        );
        assert_eq!(
            query_of_step_table(
                "big",
                "CREATE OR REPLACE TABLE \"big\" AS SELECT 1; SELECT 2"
            ),
            None
        );
    }

    #[test]
    fn cli_coercion_handles_booleans_numbers_integer_lists_and_object_lists() {
        assert_eq!(boolean_value("true"), Some(serde_json::json!(true)));
        assert_eq!(boolean_value("false"), Some(serde_json::json!(false)));
        assert_eq!(boolean_value("yes"), None);
        assert_eq!(boolean_value("TRUE"), None);

        assert_eq!(decimal_number("0"), Some(serde_json::json!(0)));
        assert_eq!(decimal_number("-2.5"), Some(serde_json::json!(-2.5)));
        assert_eq!(decimal_number("1e2"), Some(serde_json::json!(100.0)));
        assert_eq!(decimal_number("NaN"), None);
        assert_eq!(decimal_number("inf"), None);
        assert_eq!(decimal_number(" 1.0"), None);
        assert_eq!(decimal_number("abc"), None);

        assert_eq!(
            list_of_integers("split-column", "widths", "4, 2, 2").unwrap(),
            serde_json::json!([4, 2, 2])
        );
        assert_eq!(
            list_of_integers("split-column", "widths", "[4, 2, 2]").unwrap(),
            serde_json::json!([4, 2, 2])
        );
        assert_eq!(
            list_of_integers("split-column", "widths", "4, nope").unwrap(),
            serde_json::json!([4, "nope"])
        );
        assert!(list_of_integers("split-column", "widths", "[4,").is_err());

        assert_eq!(
            list_of_objects("map-schema", "mapping", r#"[{"to":"a","from":"b"}]"#).unwrap(),
            serde_json::json!([{"to": "a", "from": "b"}])
        );
        assert!(list_of_objects("map-schema", "mapping", r#"{"to":"a"}"#).is_err());
        assert!(list_of_objects("map-schema", "mapping", "not json").is_err());
    }

    #[test]
    fn partition_window_probe_admits_columns_and_refuses_escapes_orders_and_constants() {
        assert!(probe_partition_in_window("scale-column", "partition_by", "region").is_ok());
        assert!(
            probe_partition_in_window("scale-column", "partition_by", "region, lower(product)")
                .is_ok()
        );
        for bad in [
            "region ORDER BY id",
            "region) + (1",
            "region AS r",
            "1",
            "'north'",
            "region; DROP TABLE orders",
        ] {
            assert!(
                probe_partition_in_window("scale-column", "partition_by", bad).is_err(),
                "{bad:?} should be refused"
            );
        }
    }

    #[test]
    fn reorder_columns_writes_exclude_by_default_and_plain_select_when_dropping_others() {
        let op = operation(REORDER_COLUMNS).unwrap();
        let keep = arguments(serde_json::json!({ "columns": ["amount", "order"] }));
        op.admit(&keep).unwrap();
        let reads = Reads(vec![("table", vec!["orders".to_string()])]);
        let sql = (op.sql)(&Recording {
            name: "reordered",
            on: "orders",
            reads: &reads,
            arguments: &keep,
        });
        assert_eq!(
            sql,
            "CREATE OR REPLACE TABLE \"reordered\" AS\n\
             SELECT amount, \"order\", * EXCLUDE (amount, \"order\")\n\
             FROM orders;\n"
        );

        let drop = arguments(serde_json::json!({
            "columns": ["amount", "id"],
            "keep_others": false
        }));
        op.admit(&drop).unwrap();
        let sql_drop = (op.sql)(&Recording {
            name: "subset",
            on: "orders",
            reads: &reads,
            arguments: &drop,
        });
        assert_eq!(
            sql_drop,
            "CREATE OR REPLACE TABLE \"subset\" AS\nSELECT amount, id\nFROM orders;\n"
        );

        let dup = arguments(serde_json::json!({ "columns": ["Amount", "amount"] }));
        assert!(op.admit(&dup).is_err());
    }

    #[test]
    fn split_column_admits_each_mode_and_refuses_mismatched_options() {
        let op = operation(SPLIT_COLUMN).unwrap();
        let reads = Reads(vec![("table", vec!["orders".to_string()])]);

        let delim = arguments(serde_json::json!({
            "column": "customer",
            "delimiter": " ",
            "into": ["first_name", "last_name"]
        }));
        op.admit(&delim).unwrap();
        let sql = (op.sql)(&Recording {
            name: "split_names",
            on: "orders",
            reads: &reads,
            arguments: &delim,
        });
        assert!(sql.contains("string_split(CAST(customer AS VARCHAR), ' ')[1] AS __arc_split_1"));
        assert!(
            sql.contains("ALTER TABLE \"split_names\" RENAME COLUMN __arc_split_2 TO last_name;")
        );

        let pos = arguments(serde_json::json!({
            "column": "order_date",
            "mode": "position",
            "starts": [1, 6, 9],
            "widths": [4, 2, 2],
            "into": ["year", "month", "day"],
            "keep_source": false
        }));
        op.admit(&pos).unwrap();
        let pos_sql = (op.sql)(&Recording {
            name: "split_dates",
            on: "orders",
            reads: &reads,
            arguments: &pos,
        });
        assert!(pos_sql.contains("SELECT * EXCLUDE (order_date), substr(CAST(order_date AS VARCHAR), 1, 4) AS __arc_split_1"));
        assert!(pos_sql.contains("substr(CAST(order_date AS VARCHAR), 9, 2) AS __arc_split_3"));

        let list = arguments(serde_json::json!({
            "column": "tags",
            "mode": "list",
            "delimiter": "|",
            "into": ["tag_list"]
        }));
        op.admit(&list).unwrap();
        let list_sql = (op.sql)(&Recording {
            name: "tag_lists",
            on: "orders",
            reads: &reads,
            arguments: &list,
        });
        assert!(list_sql.contains("string_split(CAST(tags AS VARCHAR), '|') AS __arc_split_1"));

        for bad in [
            serde_json::json!({ "column": "c", "into": ["a"], "delimiter": "" }),
            serde_json::json!({ "column": "c", "into": ["a", "A"], "delimiter": "," }),
            serde_json::json!({ "column": "c", "mode": "list", "delimiter": ",", "into": ["a", "b"] }),
            serde_json::json!({ "column": "c", "mode": "position", "into": ["a", "b"], "widths": [2] }),
            serde_json::json!({ "column": "c", "mode": "position", "into": ["a"], "widths": [2], "delimiter": "," }),
            serde_json::json!({ "column": "c", "mode": "delimiter", "into": ["a"], "delimiter": ",", "widths": [2] }),
        ] {
            assert!(op.admit(&arguments(bad.clone())).is_err(), "{bad}");
        }
    }

    #[test]
    fn promote_headers_admits_modes_and_refuses_cross_mode_options() {
        let op = operation(PROMOTE_HEADERS).unwrap();
        let reads = Reads(vec![("table", vec!["raw".to_string()])]);

        for ok_args in [
            serde_json::json!({}),
            serde_json::json!({ "mode": "promote", "row": 2 }),
            serde_json::json!({ "mode": "demote" }),
            serde_json::json!({ "mode": "clean", "style": "snake" }),
        ] {
            let args = arguments(ok_args);
            op.admit(&args).unwrap();
            let sql = (op.sql)(&Recording {
                name: "hdrs",
                on: "raw",
                reads: &reads,
                arguments: &args,
            });
            assert!(sql.contains("SET VARIABLE __arc_headers_sql ="));
            assert!(sql.contains("CREATE OR REPLACE TABLE \"hdrs\" AS"));
        }

        for bad in [
            serde_json::json!({ "mode": "demote", "row": 2 }),
            serde_json::json!({ "mode": "promote", "style": "snake" }),
            serde_json::json!({ "mode": "promote", "row": 0 }),
        ] {
            assert!(op.admit(&arguments(bad.clone())).is_err(), "{bad}");
        }
    }

    #[test]
    fn set_column_metadata_writes_sorted_json_comment_and_requires_a_field() {
        let op = operation(SET_COLUMN_METADATA).unwrap();
        let reads = Reads(vec![("table", vec!["orders".to_string()])]);
        let args = arguments(serde_json::json!({
            "column": "amount",
            "unit": "USD",
            "role": "measure",
            "format": "currency",
            "description": "Order's gross total"
        }));
        op.admit(&args).unwrap();
        let sql = (op.sql)(&Recording {
            name: "annotated",
            on: "orders",
            reads: &reads,
            arguments: &args,
        });
        assert_eq!(
            sql,
            "BEGIN TRANSACTION;\n\
             CREATE OR REPLACE TABLE \"annotated\" AS\n\
             SELECT *\n\
             FROM orders;\n\
             COMMENT ON COLUMN \"annotated\".amount IS '{\"description\":\"Order''s gross total\",\"format\":\"currency\",\"role\":\"measure\",\"unit\":\"USD\"}';\n\
             COMMIT;\n"
        );

        let multi = arguments(serde_json::json!({
            "columns": [
                { "column": "amount", "role": "measure", "unit": "USD" },
                { "column": "region", "role": "dimension", "description": "Sales region" }
            ]
        }));
        op.admit(&multi).unwrap();
        let multi_sql = (op.sql)(&Recording {
            name: "annotated",
            on: "orders",
            reads: &reads,
            arguments: &multi,
        });
        assert_eq!(
            multi_sql,
            "BEGIN TRANSACTION;\n\
             CREATE OR REPLACE TABLE \"annotated\" AS\n\
             SELECT *\n\
             FROM orders;\n\
             COMMENT ON COLUMN \"annotated\".amount IS '{\"role\":\"measure\",\"unit\":\"USD\"}';\n\
             COMMENT ON COLUMN \"annotated\".region IS '{\"description\":\"Sales region\",\"role\":\"dimension\"}';\n\
             COMMIT;\n"
        );

        for bad in [
            serde_json::json!({}),
            serde_json::json!({ "role": "measure" }),
            serde_json::json!({ "column": "amount" }),
            serde_json::json!({ "column": "amount", "role": "unknown_role" }),
            serde_json::json!({ "column": "amount", "unit": "  " }),
            serde_json::json!({ "column": "amount", "description": "line1\nline2" }),
            serde_json::json!({
                "column": "amount",
                "role": "measure",
                "columns": [{ "column": "region", "role": "dimension" }]
            }),
            serde_json::json!({
                "columns": [{ "column": "amount" }]
            }),
            serde_json::json!({
                "columns": [
                    { "column": "amount", "role": "measure" },
                    { "column": "AMOUNT", "unit": "USD" }
                ]
            }),
        ] {
            assert!(op.admit(&arguments(bad.clone())).is_err(), "{bad}");
        }
    }

    #[test]
    fn encode_column_admits_all_four_methods_and_refuses_bad_combinations() {
        let op = operation(ENCODE_COLUMN).unwrap();
        let reads = Reads(vec![("table", vec!["orders".to_string()])]);

        for ok_args in [
            serde_json::json!({ "column": "product" }),
            serde_json::json!({ "column": "product", "prefix": "", "include_null": true, "keep_source": false }),
            serde_json::json!({ "column": "product", "categories": ["widget", "gadget"], "include_null": true }),
            serde_json::json!({ "method": "label", "column": "product" }),
            serde_json::json!({ "method": "label", "column": "product", "categories": ["low", "high"], "into": "rank" }),
            serde_json::json!({ "method": "target", "column": "region", "target": "amount", "into": "region_mean" }),
            serde_json::json!({ "method": "collapse", "columns": ["widget", "gadget"], "into": "product", "keep_source": false }),
        ] {
            let args = arguments(ok_args.clone());
            op.admit(&args).unwrap_or_else(|e| panic!("{ok_args}: {e}"));
            let sql = (op.sql)(&Recording {
                name: "enc",
                on: "orders",
                reads: &reads,
                arguments: &args,
            });
            assert!(sql.contains("CREATE OR REPLACE TABLE \"enc\" AS"), "{sql}");
        }

        for bad in [
            serde_json::json!({}),
            serde_json::json!({ "column": "product", "prefix": "a\nb" }),
            serde_json::json!({ "column": "product", "prefix": "", "categories": [""] }),
            serde_json::json!({ "column": "product", "categories": ["A", "a"] }),
            serde_json::json!({ "column": "product", "categories": ["missing"], "include_null": true }),
            serde_json::json!({ "method": "label", "column": "product", "prefix": "p_" }),
            serde_json::json!({ "method": "target", "column": "region" }),
            serde_json::json!({ "method": "collapse", "columns": ["a", "A"], "into": "out" }),
            serde_json::json!({ "method": "collapse", "columns": ["a"] }),
        ] {
            assert!(op.admit(&arguments(bad.clone())).is_err(), "{bad}");
        }
    }

    #[test]
    fn scale_column_admits_each_method_and_probes_partition_and_bounds() {
        let op = operation(SCALE_COLUMN).unwrap();
        let reads = Reads(vec![("table", vec!["orders".to_string()])]);

        for ok_args in [
            serde_json::json!({ "column": "amount" }),
            serde_json::json!({ "column": "amount", "method": "zscore", "partition_by": "region", "into": "z" }),
            serde_json::json!({ "column": "amount", "method": "minmax", "min": -1, "max": 1 }),
            serde_json::json!({ "column": "amount", "method": "robust", "into": "rob" }),
            serde_json::json!({ "column": "amount", "method": "log" }),
            serde_json::json!({ "column": "amount", "method": "log1p" }),
            serde_json::json!({ "column": "amount", "method": "log10" }),
        ] {
            let args = arguments(ok_args.clone());
            op.admit(&args).unwrap_or_else(|e| panic!("{ok_args}: {e}"));
            let sql = (op.sql)(&Recording {
                name: "scaled",
                on: "orders",
                reads: &reads,
                arguments: &args,
            });
            assert!(
                sql.contains("CREATE OR REPLACE TABLE \"scaled\" AS"),
                "{sql}"
            );
        }

        for bad in [
            serde_json::json!({ "column": "amount", "method": "zscore", "min": 0 }),
            serde_json::json!({ "column": "amount", "method": "minmax", "min": 5, "max": 5 }),
            serde_json::json!({ "column": "amount", "method": "minmax", "min": 10, "max": 2 }),
            serde_json::json!({ "column": "amount", "method": "log", "partition_by": "region" }),
            serde_json::json!({ "column": "amount", "partition_by": "1" }),
            serde_json::json!({ "column": "amount", "partition_by": "region ORDER BY id" }),
        ] {
            assert!(op.admit(&arguments(bad.clone())).is_err(), "{bad}");
        }
    }

    #[test]
    fn map_schema_admits_nested_mapping_entries_and_refuses_bad_types_or_expressions() {
        let op = operation(MAP_SCHEMA).unwrap();
        let reads = Reads(vec![("table", vec!["orders".to_string()])]);

        let args = arguments(serde_json::json!({
            "mapping": [
                { "to": "customer_name", "from": "customer", "type": "VARCHAR" },
                { "to": "qty", "from": "raw_qty", "type": "INTEGER", "default": "0" },
                { "to": "source", "default": "'web'", "type": "VARCHAR" },
                { "to": "placeholder", "type": "DATE" }
            ],
            "try_cast": true,
            "keep_unmapped": true
        }));
        op.admit(&args).unwrap();
        let sql = (op.sql)(&Recording {
            name: "mapped",
            on: "orders",
            reads: &reads,
            arguments: &args,
        });
        assert!(sql.starts_with("BEGIN TRANSACTION;\n"), "{sql}");
        assert!(
            sql.contains("TRY_CAST(customer AS VARCHAR) AS __arc_map_0"),
            "{sql}"
        );
        assert!(
            sql.contains(
                "coalesce(TRY_CAST(raw_qty AS INTEGER), CAST(0 AS INTEGER)) AS __arc_map_1"
            ),
            "{sql}"
        );
        assert!(
            sql.contains("TRY_CAST('web' AS VARCHAR) AS __arc_map_2"),
            "{sql}"
        );
        assert!(sql.contains("CAST(NULL AS DATE) AS __arc_map_3"), "{sql}");
        assert!(sql.contains("* EXCLUDE (customer, raw_qty)"), "{sql}");
        assert!(
            sql.contains("ALTER TABLE \"mapped\" RENAME COLUMN __arc_map_0 TO customer_name;"),
            "{sql}"
        );
        assert!(
            sql.contains("ALTER TABLE \"mapped\" RENAME COLUMN __arc_map_3 TO placeholder;"),
            "{sql}"
        );

        let tight = arguments(serde_json::json!({
            "mapping": [
                { "to": "customer_name", "from": "customer", "type": "VARCHAR" }
            ]
        }));
        op.admit(&tight).unwrap();
        let tight_sql = (op.sql)(&Recording {
            name: "mapped",
            on: "orders",
            reads: &reads,
            arguments: &tight,
        });
        assert!(!tight_sql.contains("BEGIN TRANSACTION"), "{tight_sql}");
        assert!(
            tight_sql.contains("CAST(customer AS VARCHAR) AS customer_name"),
            "{tight_sql}"
        );

        for bad in [
            serde_json::json!({ "mapping": [] }),
            serde_json::json!({ "mapping": [{ "from": "a" }] }),
            serde_json::json!({ "mapping": [{ "to": "a" }, { "to": "A" }] }),
            serde_json::json!({ "mapping": [{ "to": "a", "extra": 1 }] }),
            serde_json::json!({ "mapping": [{ "to": "a", "type": "INTEGER) AS x, (1" }] }),
            serde_json::json!({ "mapping": [{ "to": "a", "default": "1; DROP TABLE orders" }] }),
            serde_json::json!({ "mapping": [{ "to": "  " }] }),
        ] {
            assert!(op.admit(&arguments(bad.clone())).is_err(), "{bad}");
        }
    }

    #[test]
    fn cluster_values_admits_all_methods_and_refuses_levenshtein_key_or_bad_distance() {
        let op = operation(CLUSTER_VALUES).unwrap();
        let reads = Reads(vec![("table", vec!["orders".to_string()])]);

        for ok_args in [
            serde_json::json!({ "column": "customer" }),
            serde_json::json!({ "column": "customer", "output": "key", "into": "fp" }),
            serde_json::json!({ "column": "customer", "method": "soundex" }),
            serde_json::json!({ "column": "customer", "method": "soundex", "output": "key", "into": "sdx" }),
            serde_json::json!({ "column": "customer", "method": "levenshtein", "max_distance": 2, "into": "canon" }),
        ] {
            let args = arguments(ok_args.clone());
            op.admit(&args).unwrap_or_else(|e| panic!("{ok_args}: {e}"));
            let sql = (op.sql)(&Recording {
                name: "clustered",
                on: "orders",
                reads: &reads,
                arguments: &args,
            });
            assert!(
                sql.contains("CREATE OR REPLACE TABLE \"clustered\" AS"),
                "{sql}"
            );
        }

        for bad in [
            serde_json::json!({ "column": "customer", "method": "levenshtein", "output": "key" }),
            serde_json::json!({ "column": "customer", "method": "fingerprint", "max_distance": 2 }),
            serde_json::json!({ "column": "customer", "method": "levenshtein", "max_distance": 0 }),
            serde_json::json!({ "column": "customer", "method": "levenshtein", "max_distance": 6 }),
        ] {
            assert!(op.admit(&arguments(bad.clone())).is_err(), "{bad}");
        }
    }
}
