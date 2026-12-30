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

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::edit::{
    PathPart, SpecEdit, ValidatedSpec, apply_edits, sequence_item_indent, write_atomic,
};
use crate::error::{Error, Result};
use crate::manifest::{MANIFEST_FILENAME, Manifest};
use crate::words::Stage;

mod acquire_ddl_ops;
mod arguments;
mod column_ops;
mod database_ops;
mod extension_ops;
mod format_ops;
mod join_ops;
mod ml_ops;
mod model_ops;
mod reader_ops;
mod row_ops;
mod simulate_ops;
mod sink_ops;
mod spatial_ops;
mod stats_ops;
mod table_ops;
mod text_ops;

// What the operation modules share of `arguments` and `join_ops`, which reaches them
// through their `use super::*`.
use arguments::{
    SELECT_LIST, SENTINEL, ends_no_statement, is_constant, one_value_per_row, probe_items,
    probe_order_alone, probe_partition_in_window,
};
use join_ops::{join_prefix, validate_prefix};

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

    /// DuckDB extensions declared for this SQL step (plain lowercase identifiers
    /// matching `[a-z][a-z0-9_]*`, no duplicates), or empty when none are needed.
    /// Spliced onto the step as a YAML sequence under `extensions:` when
    /// non-empty, and omitted otherwise so steps without extensions splice
    /// byte-identically to before.
    pub extensions: Vec<String>,

    /// The step's `stage:`, or `None` for a step with none. One line, refused
    /// otherwise; written as given, so `Acquire` stays `Acquire` in the manifest
    /// and reads as the stage `acquire`.
    pub stage: Option<String>,

    /// The step's `group:`, or `None` for a step with none. One line, refused
    /// otherwise.
    pub group: Option<String>,

    /// The step's `tags:`, each one line, or empty for a step with none. A tag
    /// given twice is written once, in the order first given. Spliced as a YAML
    /// sequence when non-empty, and omitted otherwise.
    pub tags: Vec<String>,

    /// The step's `connection:`, naming a database declared under
    /// `connections:` in `arcform.yaml`, or `None` for a step that runs on the
    /// Protocol's own DuckDB database. Spliced onto the step when set, and
    /// omitted otherwise so DuckDB steps splice byte-identically to before.
    pub connection: Option<String>,
}

/// Promote an exploration into the protocol at `dir`: write its SQL as a new
/// numbered model and splice a step naming it onto the end of `steps`.
///
/// The generated model lands at `models/NN_<name>.sql`, where `NN` continues
/// the highest number-prefixed model already present (a hand-authored,
/// unnumbered model neither collides nor moves). The spliced step carries
/// `name:` and `sql:`, then `description:` when the step has one, then
/// `extensions:` as a YAML sequence when non-empty, and nothing else — inputs
/// and outputs are discovered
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
    valid_labels(step.stage.as_deref(), step.group.as_deref(), &step.tags)?;
    if let Some(connection) = step.connection.as_deref() {
        database_ops::valid_connection_name(connection)?;
    }
    crate::manifest::validate_step_extensions(
        &format!("step '{}'", step.name),
        true,
        &step.extensions,
    )?;
    record_gated(dir, step)
}

/// [`record_step`] past its gates on the name, the provenance note and the
/// description: the splice, the read-back check and the writes. The gates
/// refuse every value they can name, so a test reaches the read-back check
/// only by calling this with a value they would have refused.
fn record_gated(dir: &Path, step: &RecordedStep) -> Result<(PathBuf, ValidatedSpec)> {
    write_recorded(dir, step, &model_contents(&step.provenance, &step.sql), &[])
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
    secrets: &[String],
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
    let manifest_before = Manifest::from_yaml_str(&original)?;
    if let Some(connection) = step.connection.as_deref()
        && !manifest_before.connections.contains_key(connection)
    {
        return Err(database_ops::undeclared_connection(
            connection,
            &manifest_before,
        ));
    }
    if !secrets.is_empty() {
        crate::secrets::validate_sql_step_secrets(
            &format!("step '{}'", step.name),
            secrets,
            &manifest_before.secrets,
        )?;
    }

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
    let validated = spliced(&original, step, &sql_cited, secrets)?;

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
/// `description:` when it has one, `step.extensions` as its `extensions:`
/// sequence when non-empty, and `secrets` as its `secrets:` sequence when
/// non-empty, gated and read back in memory: what [`write_recorded`] writes,
/// before it writes anything. The new item copies the indentation of the last
/// existing step, so the appended lines match the document's own convention.
/// Of `step` it reads the name, description, labels, and extensions.
fn spliced(
    original: &str,
    step: &RecordedStep,
    sql_cited: &str,
    secrets: &[String],
) -> Result<ValidatedSpec> {
    // top level: a recorded step is added as the last entry of `steps:`.
    let steps_before = Manifest::from_yaml_str(original)?.top_level_steps().len();
    let steps_path = vec![PathPart::Key("steps".to_string())];
    let item = |indent: &str| {
        let mut item = format!(
            "{indent}- name: {}\n{indent}  sql: {sql_cited}\n",
            step.name
        );
        if let Some(connection) = &step.connection {
            item.push_str(&format!(
                "{indent}  connection: {}\n",
                description_scalar(connection)
            ));
        }
        if let Some(description) = &step.description {
            item.push_str(&format!(
                "{indent}  description: {}\n",
                description_scalar(description)
            ));
        }
        push_labels(
            &mut item,
            indent,
            step.stage.as_deref(),
            step.group.as_deref(),
            &step.tags,
        );
        if !step.extensions.is_empty() {
            item.push_str(&format!("{indent}  extensions:\n"));
            for ext in &step.extensions {
                item.push_str(&format!("{indent}    - {ext}\n"));
            }
        }
        if !secrets.is_empty() {
            item.push_str(&format!("{indent}  secrets:\n"));
            for secret in secrets {
                item.push_str(&format!("{indent}    - {secret}\n"));
            }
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
    reads_back(validated.manifest(), steps_before, step, sql_cited, secrets)?;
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
/// ownership refusal, with the downstream-step remedy in its message. A file
/// outside `dir`, a spec, a version log or anything but a regular file is
/// refused before it is read.
pub fn amend_step_sql(dir: &Path, step_name: &str, sql: &str, provenance: &str) -> Result<PathBuf> {
    one_line(provenance)?;

    let manifest = Manifest::load(dir)?;
    let Some(step) = manifest.leaves().into_iter().find(|s| s.name == step_name) else {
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

    let (sql_abs, current) = read_step_sql_for_update(dir, step_name, sql_rel)?;
    if !sql_is_generated(&current) {
        return Err(Error::HandAuthoredSql {
            step: step_name.to_string(),
            path: sql_abs,
        });
    }

    checkpoint(dir);
    crate::protocol_files::replace_file(dir, &sql_abs, model_contents(provenance, sql).as_bytes())?;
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
/// of them named `step.name`, citing `sql_cited`, carrying `step.description`,
/// and carrying `step.extensions`.
/// The name, description, and extension gates refuse the constructions they can
/// name; this refuses the ones they cannot — any value that parses but records
/// something other than itself.
fn reads_back(
    manifest: &Manifest,
    steps_before: usize,
    step: &RecordedStep,
    sql_cited: &str,
    secrets: &[String],
) -> Result<()> {
    // top level: the recorded step is the last entry of `steps:`.
    let entries = manifest.top_level_steps();
    let last = entries.last();
    let faithful = entries.len() == steps_before + 1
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
    if last.and_then(|last| last.connection.as_deref()) != step.connection.as_deref() {
        return Err(Error::EditTarget {
            path: "(connection)".to_string(),
            detail: format!(
                "the connection {:?} does not record faithfully: spliced into the manifest \
                 it reads back as something other than itself",
                step.connection.as_deref().unwrap_or_default()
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
    if !last.is_some_and(|last| {
        labels_read_back(
            last,
            step.stage.as_deref(),
            step.group.as_deref(),
            &step.tags,
        )
    }) {
        return Err(Error::EditTarget {
            path: "(stage)".to_string(),
            detail: format!(
                "the stage {:?}, group {:?} or tags {:?} do not record faithfully — spliced \
                 into the manifest they read back as something other than themselves",
                step.stage.as_deref().unwrap_or_default(),
                step.group.as_deref().unwrap_or_default(),
                step.tags
            ),
        });
    }
    if last.map(|last| last.extensions.as_slice()) != Some(step.extensions.as_slice()) {
        return Err(Error::EditTarget {
            path: "(extensions)".to_string(),
            detail: format!(
                "the extensions {:?} do not record faithfully — spliced into the manifest \
                 they read back as something other than themselves",
                step.extensions
            ),
        });
    }
    if last.map(|last| last.secrets.as_slice()) != Some(secrets) {
        return Err(Error::EditTarget {
            path: "(secrets)".to_string(),
            detail: format!(
                "the secrets {:?} do not record faithfully — spliced into the manifest \
                 they read back as something other than themselves",
                secrets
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

/// Refuse a `stage:`, `group:` or tag the manifest would refuse: one that is not
/// one line of text (see [`step_label_fault`](crate::manifest::step_label_fault)).
/// Each refusal names the field and why.
fn valid_labels(stage: Option<&str>, group: Option<&str>, tags: &[String]) -> Result<()> {
    let labels = stage
        .map(|stage| ("(stage)", "stage", stage))
        .into_iter()
        .chain(group.map(|group| ("(group)", "group", group)))
        .chain(tags.iter().map(|tag| ("(tags)", "tag", tag.as_str())));
    for (path, field, value) in labels {
        if let Some(fault) = crate::manifest::step_label_fault(value) {
            return Err(Error::EditTarget {
                path: path.to_string(),
                detail: format!("the {field} {value:?} {fault} — a step's {field} is one line"),
            });
        }
    }
    Ok(())
}

/// `tags`, each once, in the order first given: as the manifest reads a step's
/// `tags:`.
fn distinct_tags(tags: &[String]) -> Vec<&str> {
    let mut seen = std::collections::HashSet::new();
    tags.iter()
        .map(String::as_str)
        .filter(|tag| seen.insert(*tag))
        .collect()
}

/// Push a recorded step's `stage:`, `group:` and `tags:` lines onto `item`, under
/// a step whose `- ` sits at `indent`: each scalar as [`description_scalar`]
/// writes it, the tags once each as a block sequence, and nothing for a field the
/// step does not carry, so a step with none splices as it did before the fields
/// existed.
fn push_labels(
    item: &mut String,
    indent: &str,
    stage: Option<&str>,
    group: Option<&str>,
    tags: &[String],
) {
    if let Some(stage) = stage {
        item.push_str(&format!("{indent}  stage: {}\n", description_scalar(stage)));
    }
    if let Some(group) = group {
        item.push_str(&format!("{indent}  group: {}\n", description_scalar(group)));
    }
    if !tags.is_empty() {
        item.push_str(&format!("{indent}  tags:\n"));
        for tag in distinct_tags(tags) {
            item.push_str(&format!("{indent}    - {}\n", description_scalar(tag)));
        }
    }
}

/// Whether `last`, the step a splice reloaded, carries the `stage:`, `group:` and
/// `tags:` that were asked for.
fn labels_read_back(
    last: &crate::manifest::Step,
    stage: Option<&str>,
    group: Option<&str>,
    tags: &[String],
) -> bool {
    last.stage.as_deref() == stage
        && last.group.as_deref() == group
        && last.tags.iter().map(String::as_str).eq(distinct_tags(tags))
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
    /// enough. It is for a gate no one value can be held to: [`DEDUPE_ROWS`](row_ops::DEDUPE_ROWS)'
    /// `key` and `order_by` are written into one window, and are probed there
    /// together, and [`LIMIT_ROWS`](row_ops::LIMIT_ROWS)' `order_by` is followed by the step's
    /// `LIMIT`, and is probed with it.
    checks: Option<Checks>,
    /// A check of the tables read taken together (with the admitted arguments),
    /// run by the record path once [`Operation::admit_reads`] has admitted them,
    /// or `None` when each role admitted alone is enough. [`JOIN_TABLES`](join_ops::JOIN_TABLES)
    /// refuses one table in both its roles.
    reads_checks: Option<ReadsChecks>,
    /// What a person is told once the step is recorded, a sentence each, from
    /// the arguments it was recorded with, or `None` for an operation that has
    /// nothing to say. A note is not a refusal: the step is recorded, and the
    /// note says what the recording cannot show, such as a choice the step's
    /// SQL makes that the caller may not have meant.
    notes: Option<Notes>,
    /// DuckDB extensions outside the static core (`core_functions`, `icu`,
    /// `json`, `parquet`) required for this recording, returning deduplicated,
    /// sorted lowercase extension names, or `None` when the operation needs no
    /// non-static extensions.
    pub(crate) extensions: Option<ExtensionsFn>,
    /// Static metadata hint for `arc operation describe` showing whether this
    /// operation uses non-static DuckDB extensions, without requiring concrete
    /// arguments. `None` when the operation uses no non-static extensions.
    pub(crate) extension_hint: Option<ExtensionHint>,
    /// Read-only `SELECT` query producing the rows a sink operation will write,
    /// or `None` for non-sink operations.
    preview_sql: Option<fn(&Recording) -> String>,
    /// Concrete non-table outputs declared by a sink operation, or `None` for
    /// table-producing and DDL operations.
    outputs: Option<fn(&Recording) -> Vec<DeclaredOutput>>,
}

/// DuckDB extensions outside the static core required by a recording.
pub(crate) type ExtensionsFn = fn(&Recording) -> Vec<&'static str>;

/// Static extension-requirement hint emitted under `extensions` by
/// `arc operation describe` (omitted when an operation uses no non-static
/// extensions).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ExtensionHint {
    /// The operation always requires these extensions regardless of arguments.
    Fixed(&'static [&'static str]),
    /// Required extensions depend on the admitted arguments, drawn from this
    /// candidate set (omitted when empty).
    ByArgument(&'static [&'static str]),
}

/// Render `LOAD`-only SQL statements for declared DuckDB extensions:
/// `LOAD <ext>;\n` for core and community extensions and
/// `LOAD <ext> FROM query_farm;\n` for vetted Query.Farm extensions.
///
/// Emits no `INSTALL`, no `SET`, and no `CREATE EXTENSION REPOSITORY`:
/// installation and repository registration happen outside step SQL.
pub(crate) fn load_extensions_sql(extensions: &[&str]) -> String {
    let mut out = String::new();
    for ext in extensions {
        let is_query_farm = crate::extension_meta::vetted_entry(ext)
            .is_some_and(|entry| entry.source == crate::extension_meta::ExtensionSource::QueryFarm);
        if is_query_farm {
            out.push_str(&format!(
                "LOAD {ext} FROM {};\n",
                crate::extension_meta::QUERY_FARM_ALIAS
            ));
        } else {
            out.push_str(&format!("LOAD {ext};\n"));
        }
    }
    out
}

/// A check of an operation's arguments taken together: `Ok`, or the refusal.
type Checks = fn(&serde_json::Map<String, serde_json::Value>) -> Result<()>;

/// A check of an operation's admitted reads (and arguments) taken together:
/// `Ok`, or the refusal.
type ReadsChecks = fn(&Reads, &serde_json::Map<String, serde_json::Value>) -> Result<()>;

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

/// What an operation's SQL is written from: the new step's name (which is also
/// the name of the table the step makes, except for `manage-ddl` which may act
/// on a `target` other than the step name or make no table at all); the table
/// the operation is applied to, as given; every table it reads, by role; and
/// the operation's arguments.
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

    /// The table in an optional single role `role`, or `None` when omitted.
    pub(crate) fn maybe_one(&self, role: &str) -> Option<&str> {
        self.list(role).first().map(String::as_str)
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
    /// What kind of thing fills it: `table`, `file`, `directory`, `pattern` or
    /// `remote`, the kinds of asset arc records; `column`; or `any`, for a role whose kind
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

/// What an operation's step writes for table-producing operations: the one
/// table it makes, which the step's name names. Operations whose output is
/// optional or targets another object (such as `manage-ddl`) declare their own
/// write role.
const STEP_TABLE: Role = Role {
    name: "out",
    kind: "table",
    list: false,
    required: true,
    of: None,
    min_items: None,
    description: "The table the step makes, which the step's name names.",
};

/// What a file-writing sink operation's step writes when it always writes a
/// single file named by the `path` argument.
pub(crate) const STEP_FILE: Role = Role {
    name: "out",
    kind: "file",
    list: false,
    required: true,
    of: None,
    min_items: None,
    description: "The file written by the step, named by the `path` argument.",
};

/// What a file-writing sink operation's step writes when the admitted arguments
/// decide whether it writes a single file, a directory, or a remote URL.
pub(crate) const STEP_OUTPUT: Role = Role {
    name: "out",
    kind: "any",
    list: false,
    required: true,
    of: None,
    min_items: None,
    description: "The file, directory, or remote URL written by the step, named by the `path` argument; partitioned or split outputs write a directory.",
};

/// Every operation arc holds, in the order `arc operation list` prints them.
///
/// The `connect`-stage readers and generators (`read-file`, `read-delimited`,
/// `list-files`, `generate-rows`) and `manage-ddl` declare no `reads` role
/// (keeping the invariant that non-empty `reads` starts with a required `table`
/// role, while `Operation::record` still checks `manage-ddl`'s `source` and
/// `target` references against earlier steps); every other operation reads a
/// required `table` first, then the column it is asked from, and any secondary
/// table roles after them. The column is not required: `arc operation record`
/// records a step from the tables and the arguments alone.
const CATALOGUE: &[Operation] = &[
    row_ops::FILTER_ROWS_OP,
    row_ops::SORT_ROWS_OP,
    column_ops::HIDE_COLUMN_OP,
    column_ops::RENAME_COLUMN_OP,
    column_ops::DERIVE_COLUMN_OP,
    column_ops::CAST_COLUMN_OP,
    row_ops::SUMMARISE_ROWS_OP,
    row_ops::DEDUPE_ROWS_OP,
    row_ops::LIMIT_ROWS_OP,
    row_ops::SAMPLE_ROWS_OP,
    row_ops::NUMBER_ROWS_OP,
    row_ops::FILL_ROWS_OP,
    row_ops::EXPAND_ROWS_OP,
    row_ops::PATCH_ROWS_OP,
    column_ops::FILL_NULLS_OP,
    join_ops::JOIN_TABLES_OP,
    join_ops::APPEND_ROWS_OP,
    join_ops::JOIN_POSITIONAL_OP,
    join_ops::SET_OPERATION_OP,
    join_ops::COMPARE_TABLES_OP,
    join_ops::JOIN_RANGE_OP,
    join_ops::JOIN_FUZZY_OP,
    join_ops::GROUP_MATCHES_OP,
    join_ops::MERGE_TABLES_OP,
    join_ops::PICK_SURVIVOR_OP,
    acquire_ddl_ops::READ_FILE_OP,
    table_ops::PIVOT_TABLE_OP,
    table_ops::UNPIVOT_TABLE_OP,
    table_ops::TRANSPOSE_TABLE_OP,
    table_ops::ROLLUP_ROWS_OP,
    table_ops::WINDOW_COLUMN_OP,
    table_ops::NORMALISE_TABLE_OP,
    table_ops::SPLIT_TABLE_OP,
    table_ops::CORRELATE_COLUMNS_OP,
    column_ops::REORDER_COLUMNS_OP,
    column_ops::SPLIT_COLUMN_OP,
    column_ops::PROMOTE_HEADERS_OP,
    column_ops::SET_COLUMN_METADATA_OP,
    column_ops::ENCODE_COLUMN_OP,
    column_ops::SCALE_COLUMN_OP,
    column_ops::MAP_SCHEMA_OP,
    column_ops::CLUSTER_VALUES_OP,
    model_ops::FIND_SIMILAR_OP,
    model_ops::FIND_OUTLIERS_OP,
    model_ops::FIND_ITEMSETS_OP,
    model_ops::EVALUATE_MODEL_OP,
    model_ops::BUILD_FEATURES_OP,
    model_ops::WALK_GRAPH_OP,
    model_ops::FIT_REGRESSION_OP,
    model_ops::CLASSIFY_NEIGHBOURS_OP,
    model_ops::RESAMPLE_SERIES_OP,
    acquire_ddl_ops::READ_DELIMITED_OP,
    acquire_ddl_ops::LIST_FILES_OP,
    acquire_ddl_ops::GENERATE_ROWS_OP,
    acquire_ddl_ops::MANAGE_DDL_OP,
    extension_ops::READ_COLUMNAR_OP,
    extension_ops::READ_ELEMENTS_OP,
    extension_ops::PARSE_XML_OP,
    extension_ops::TOKENISE_TEXT_OP,
    ml_ops::TRAIN_LINEAR_MODEL_OP,
    ml_ops::APPLY_MODEL_OP,
    ml_ops::CALIBRATE_CONFIDENCE_OP,
    ml_ops::CLUSTER_ROWS_OP,
    ml_ops::TEST_MEANS_OP,
    ml_ops::TEST_GROUPS_OP,
    ml_ops::TEST_COUNTS_OP,
    simulate_ops::SIMULATE_ROWS_OP,
    stats_ops::FIT_SURVIVAL_OP,
    stats_ops::EVALUATE_DISTRIBUTION_OP,
    stats_ops::ESTIMATE_DENSITY_OP,
    extension_ops::PARSE_ADDRESS_OP,
    text_ops::EMBED_TEXT_OP,
    text_ops::TRAIN_TEXT_CLASSIFIER_OP,
    text_ops::CLASSIFY_TEXT_OP,
    text_ops::SEARCH_TEXT_OP,
    sink_ops::WRITE_FILE_OP,
    sink_ops::WRITE_DELIMITED_OP,
    sink_ops::WRITE_JSON_OP,
    sink_ops::WRITE_COLUMNAR_OP,
    reader_ops::READ_YAML_OP,
    reader_ops::READ_LOG_OP,
    reader_ops::READ_ODS_OP,
    reader_ops::READ_GOOGLE_SHEET_OP,
    reader_ops::READ_XML_OP,
    reader_ops::READ_HTML_TABLE_OP,
    format_ops::WRITE_XLSX_OP,
    format_ops::WRITE_XML_OP,
    format_ops::WRITE_HTML_TABLE_OP,
    format_ops::WRITE_FEED_OP,
    format_ops::WRITE_MAP_OP,
    spatial_ops::MAKE_GEOMETRY_OP,
    spatial_ops::MEASURE_GEOMETRY_OP,
    spatial_ops::BUFFER_GEOMETRY_OP,
    spatial_ops::TRANSFORM_GEOMETRY_OP,
    spatial_ops::OVERLAY_GEOMETRY_OP,
    spatial_ops::TEST_GEOMETRY_RELATION_OP,
    spatial_ops::GEOCODE_ADDRESS_OP,
    spatial_ops::GRID_CELL_OP,
    spatial_ops::ROUTE_NETWORK_OP,
    spatial_ops::JOIN_SPATIAL_OP,
    database_ops::READ_TABLE_OP,
    database_ops::QUERY_IN_DATABASE_OP,
];

/// The [`DIRECTIONS`] an order offers, as an `x-directions` annotation lists them:
/// each a word and its sign. [`sort_rows_parameters`](row_ops::sort_rows_parameters) and
/// [`dedupe_rows_parameters`](row_ops::dedupe_rows_parameters) annotate their `order_by` with it.
fn directions() -> Vec<serde_json::Value> {
    DIRECTIONS
        .iter()
        .map(|d| serde_json::json!({ "word": d.word, "sign": d.sign }))
        .collect()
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

/// Helper to read a string-array argument as a `Vec<&str>`.
fn string_list<'a>(
    arguments: &'a serde_json::Map<String, serde_json::Value>,
    key: &str,
) -> Vec<&'a str> {
    arguments
        .get(key)
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(serde_json::Value::as_str)
        .collect()
}

/// Escape `text` for inclusion inside a single-quoted SQL string literal by
/// doubling every `'`.
fn sql_escape(text: &str) -> String {
    text.replace('\'', "''")
}

/// Where a file path argument sits relative to the Protocol's folder: a remote
/// URL of any scheme other than `file` (carrying the scheme slice), a local
/// path outside the Protocol's folder (absolute, `~`-prefixed, `file://` in any
/// case, or climbing out via `..`), or a portable path inside the folder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PathPlace<'a> {
    Remote(&'a str),
    Outside,
    Inside,
}

/// Classify `path` using one shared lexical rule across read notes, sink notes,
/// and sink output classification.
pub(crate) fn path_place(path: &str) -> PathPlace<'_> {
    let scheme = path
        .split_once("://")
        .filter(|_| crate::asset_kind::is_remote(path))
        .map(|(scheme, _)| scheme);
    if let Some(scheme) = scheme.filter(|scheme| !scheme.eq_ignore_ascii_case("file")) {
        return PathPlace::Remote(scheme);
    }
    if scheme.is_some() || path.starts_with('~') || leaves_the_folder(path) {
        return PathPlace::Outside;
    }
    PathPlace::Inside
}

/// What is said of a [`READ_FILE`](acquire_ddl_ops::READ_FILE) step once it is recorded: that its `path`
/// is read live, when it is a URL of any scheme but `file` (see
/// [`is_remote`](crate::asset_kind::is_remote)); or that it is outside the
/// Protocol's folder, when it is absolute, opens with `~` or `file://` in any
/// case, or leaves the folder through `..` once its components are
/// normalised. Nothing for a path inside the folder. Neither is a refusal.
///
/// The live note names the fetch operators this build holds that reach the
/// scheme: `http_fetch` for `http` and `https` in any case, and, in a build
/// with the `opendal` feature, `opendal_fetch` for `http`, `https` and every scheme in
/// [`STORE_SCHEMES`](crate::storage::STORE_SCHEMES), lower case, as it compares them.
/// One of those in a build without the feature is told that a copy needs one with it;
/// any other scheme, that no fetch arc holds reaches it.
fn read_file_notes(arguments: &serde_json::Map<String, serde_json::Value>) -> Vec<String> {
    const OPENDAL_ONLY_SCHEMES: &[&str] = &crate::storage::STORE_SCHEMES;
    let path = arguments
        .get("path")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default();
    match path_place(path) {
        PathPlace::Remote(scheme) => {
            let opendal = cfg!(feature = "opendal");
            let mut fetches = Vec::new();
            if ["http", "https"]
                .iter()
                .any(|http| scheme.eq_ignore_ascii_case(http))
            {
                fetches.push("`http_fetch`");
            }
            if opendal
                && (OPENDAL_ONLY_SCHEMES.contains(&scheme) || matches!(scheme, "http" | "https"))
            {
                fetches.push("`opendal_fetch`");
            }
            let snapshot = if !fetches.is_empty() {
                format!(
                    "for a snapshot, fetch it with {} and read the file the fetch writes",
                    fetches.join(" or ")
                )
            } else if OPENDAL_ONLY_SCHEMES.contains(&scheme) {
                "for a snapshot, a copy needs a build of arc with the `opendal` feature, whose \
                 `opendal_fetch` fetches it"
                    .to_string()
            } else {
                "no fetch arc holds reaches its scheme, so there is no snapshot to read instead"
                    .to_string()
            };
            vec![format!(
                "`{path}` is read live at each run and no copy is kept; {snapshot}."
            )]
        }
        PathPlace::Outside => vec![format!(
            "`{path}` is outside the Protocol's folder, so the step works on this machine only."
        )],
        PathPlace::Inside => Vec::new(),
    }
}

/// What is said of a file-writing sink step once it is recorded: that its
/// `path` is a remote address written when the Protocol runs (and not during
/// preview), when it is a URL of any scheme other than `file` (see
/// [`path_place`]); or that it sits outside the Protocol's folder and will not
/// travel if the Protocol is shared, when it is absolute, opens with `~` or
/// `file://` in any case, or leaves the folder through `..` once its components
/// are normalised. Nothing for a portable relative path inside the folder.
/// Neither is a refusal.
pub(crate) fn sink_path_notes(
    arguments: &serde_json::Map<String, serde_json::Value>,
) -> Vec<String> {
    let path = arguments
        .get("path")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default();
    match path_place(path) {
        PathPlace::Remote(_) => vec![format!(
            "`{path}` is a remote address, written when the Protocol runs and not during preview."
        )],
        PathPlace::Outside => vec![format!(
            "`{path}` is outside the Protocol's folder, so it will not travel if the Protocol is shared."
        )],
        PathPlace::Inside => Vec::new(),
    }
}

/// Whether the relative or absolute `path` reaches outside the folder it is
/// read from: it has a root, opens with `~` (which DuckDB's `FileSystem::ExpandPath`
/// expands against the home directory for any `~`-prefixed path, matching
/// [`path_place`]), or a `..` climbs above where its components started once each
/// `.` is dropped and each `..` takes back the name before it.
pub(crate) fn leaves_the_folder(path: &str) -> bool {
    if path.starts_with('~') {
        return true;
    }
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

/// The SQL of a step that adds a column under a name of arc's own (`__arc_…`) and
/// then renames it, with a statement before the renames that fails the run when
/// the table read already had a column of that name; any other SQL as it is.
///
/// DuckDB does not refuse two columns of one name in a `CREATE TABLE … AS`: it
/// keeps the first and gives the second a suffix (`__arc_numbered_1`), so the
/// rename would then take the table's own column for the new one. The statement
/// looks in the table just made for a suffixed name after the plain one, inside
/// the step's transaction, so a refused run leaves no table behind. A table that
/// holds only `__arc_numbered_1` is no clash: the new column comes after it, under
/// the plain name. A writer therefore names the column in its outermost `SELECT`,
/// after the table's own. Three put theirs first and so refuse the suffixed name too:
/// `map-schema`, and `transpose-table` and the matrix of `correlate-columns`, whose
/// other columns are named from values in the table. The statement reads only `duckdb_columns()`, which arc does not
/// take for a table the step reads.
///
/// Every operation's SQL passes through here ([`Operation::model`]), so a writer
/// needs no check of its own for the names it renames; one it only works with and
/// drops again is the writer's to check. `rename-column` is left out: the column
/// it renames is the table's, and it is how a clash is put right.
fn refuse_internal_name_clash(operation: &str, step: &str, sql: String) -> String {
    if operation == column_ops::RENAME_COLUMN {
        return sql;
    }
    let rename = format!("ALTER TABLE {} RENAME COLUMN ", quote_ident(step));
    let Some(body) = sql.strip_suffix("COMMIT;\n") else {
        return sql;
    };
    // The renames are the last statements before the `COMMIT`. Each is read whole from
    // the end, since a name in quotes may hold a line break, and reading stops at the
    // first text that is not one, so text an argument holds is never taken for one.
    let mut start = body.len();
    let mut names = Vec::new();
    while let Some(at) = body[..start].rfind(&rename) {
        let Some((name, _)) = body[at + rename.len()..start]
            .strip_suffix(";\n")
            .and_then(|rest| rest.split_once(" TO "))
            .filter(|(name, to)| name.starts_with("__arc_") && is_one_name(to))
        else {
            break;
        };
        names.push(format!("'{name}'"));
        start = at;
    }
    if names.is_empty() {
        return sql;
    }
    names.reverse();
    let guard = format!(
        "SELECT CASE WHEN count(*) > 0 THEN error('{operation}: the table made has a second column \
         called ' || min(own.column_name) || ', a name this step uses for itself; rename that \
         column of the table read, or the value it is named from, first') END\n\
         FROM duckdb_columns() AS own\n\
         JOIN duckdb_columns() AS added\n  \
           ON added.table_oid = own.table_oid\n  \
           AND added.database_oid = own.database_oid\n  \
           AND added.column_index > own.column_index\n  \
           AND regexp_replace(lower(added.column_name), '_[0-9]+$', '') = lower(own.column_name)\n\
         WHERE own.database_name = current_database()\n  \
           AND own.schema_name = current_schema()\n  \
           AND lower(own.table_name) = lower('{}')\n  \
           AND lower(own.column_name) IN ({});\n",
        sql_escape(step),
        names.join(", "),
    );
    format!("{}{guard}{}", &sql[..start], &sql[start..])
}

/// The statement that fails a run of `operation` when a table it reads already has a
/// column the step means to add beside `*` and drop again. `tables` pairs each table
/// read with the names the step gives its working columns there; no name, no statement.
///
/// DuckDB gives the second of two columns of one name a suffix, so the step would read
/// and drop the table's column and leave its own (`__arc_rn_1`), with no error. Nothing
/// of that shows in the table made, unlike the clash [`refuse_internal_name_clash`]
/// looks for afterwards, so a writer puts this before its `CREATE` and a refused run
/// writes nothing. It names only the catalogue, so it adds no table to the step's reads.
fn refuse_working_columns(operation: &str, tables: &[(&str, &[&str])]) -> String {
    let clashes: Vec<String> = tables
        .iter()
        .filter(|(_, names)| !names.is_empty())
        .map(|(table, names)| {
            let names: Vec<String> = names.iter().map(|name| format!("'{name}'")).collect();
            format!(
                "(lower(table_name) = lower('{}') AND lower(column_name) IN ({}))",
                sql_escape(table),
                names.join(", ")
            )
        })
        .collect();
    if clashes.is_empty() {
        return String::new();
    }
    format!(
        "SELECT CASE WHEN count(*) > 0 THEN error('{operation}: the table ' || \
         min(table_name || ' already has a column called ' || column_name) || \
         ', a name this step uses for itself; rename that column first') END\n\
         FROM duckdb_columns()\n\
         WHERE database_name = current_database()\n  \
           AND schema_name = current_schema()\n  \
           AND ({});\n",
        clashes.join("\n    OR "),
    )
}

/// Whether `text` is one column name as [`column_ident`] writes it, bare or in quotes.
fn is_one_name(text: &str) -> bool {
    match text
        .strip_prefix('"')
        .and_then(|rest| rest.strip_suffix('"'))
    {
        Some(quoted) => !quoted.replace("\"\"", "").contains('"'),
        None => is_plain(text),
    }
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
                Some(text) if property["type"] == "object" => {
                    Some(object_value(long_name, &key, text)?)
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

/// The command line's `text` for a list-of-objects argument `key` of
/// `long_name`, as [`typed_arguments`] reads it: a JSON array of objects,
/// refused when it does not parse as a JSON list.
fn list_of_objects(long_name: &str, key: &str, text: &str) -> Result<serde_json::Value> {
    match serde_json::from_str::<serde_json::Value>(text) {
        Ok(list @ serde_json::Value::Array(_)) => Ok(list),
        _ => Err(refused(format!(
            "the argument `{key}` of `{long_name}` must be a JSON array of objects"
        ))),
    }
}

/// The command line's `text` for an object argument `key` of `long_name`, as
/// [`typed_arguments`] reads it: a JSON object, refused when it does not parse
/// as one.
fn object_value(long_name: &str, key: &str, text: &str) -> Result<serde_json::Value> {
    match serde_json::from_str::<serde_json::Value>(text) {
        Ok(obj @ serde_json::Value::Object(_)) => Ok(obj),
        _ => Err(refused(format!(
            "the argument `{key}` of `{long_name}` must be a JSON object"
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

    /// The listing entry: the long name, its kind (`operation`), the one line
    /// saying what it does, its stage, and what the operation catalogue calls
    /// it — its title, its sentence and the words other tools use for it.
    pub(crate) fn listing(&self) -> serde_json::Value {
        let mut entry = serde_json::json!({
            "long_name": self.long_name,
            "kind": crate::words::OperationKind::Operation.name(),
            "summary": self.summary,
        });
        self.add_words(&mut entry);
        entry
    }

    /// The full description: the listing entry, what the operation reads and
    /// writes, a `parameters` JSON Schema of what it takes, and an optional
    /// `extensions` hint when the operation uses non-static DuckDB extensions.
    pub(crate) fn description(&self) -> serde_json::Value {
        let mut entry = description(
            self.long_name,
            self.summary,
            self.reads,
            self.writes,
            (self.parameters)(),
        );
        entry["kind"] = crate::words::OperationKind::Operation.name().into();
        self.add_words(&mut entry);
        if let Some(hint) = self.extension_hint_json() {
            entry["extensions"] = hint;
        }
        entry
    }

    fn extension_hint_json(&self) -> Option<serde_json::Value> {
        match self.extension_hint {
            Some(ExtensionHint::Fixed(exts)) if !exts.is_empty() => {
                Some(serde_json::json!({ "fixed": exts }))
            }
            Some(ExtensionHint::ByArgument(candidates)) if !candidates.is_empty() => {
                Some(serde_json::json!({ "by_argument": true, "candidates": candidates }))
            }
            Some(ExtensionHint::ByArgument(_)) => Some(serde_json::json!({ "by_argument": true })),
            Some(ExtensionHint::Fixed(_)) => None,
            None if self.extensions.is_some() => Some(serde_json::json!({ "by_argument": true })),
            None => None,
        }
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

/// Every SQL operation followed by every explorer-facing operator as unified
/// listing JSON objects carrying `kind` (`"operation"` or `"operator"`), `stage`,
/// `summary`, `title`, `sentence`, and `aliases`. Internal operators are excluded.
/// Shared by `arc operation list --json` and `arc mcp`'s `operation_describe`.
#[cfg(any(feature = "cli", feature = "mcp", test))]
pub(crate) fn catalogue_listing_json() -> Vec<serde_json::Value> {
    let mut entries: Vec<serde_json::Value> = operations().iter().map(Operation::listing).collect();
    entries.extend(crate::operator::explorer_facing_listings_json());
    entries
}

/// Every SQL operation followed by every explorer-facing operator as
/// `(long_name, summary)` pairs for `arc operation list` text output.
#[cfg(any(feature = "cli", test))]
pub(crate) fn catalogue_listing_text() -> Vec<(&'static str, &'static str)> {
    let mut entries: Vec<(&'static str, &'static str)> = operations()
        .iter()
        .map(|op| (op.long_name, op.summary))
        .collect();
    entries.extend(crate::operator::explorer_facing_listings());
    entries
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
    recognise_statement(sql, &|| false).map(recognised_json)
}

/// A reading as the JSON object [`recognise`] describes.
fn recognised_json(read: Option<RecognisedOperation>) -> serde_json::Value {
    let Some(read) = read else {
        return serde_json::json!({ "operation": null });
    };
    let mut answer = serde_json::json!({
        "operation": read.long_name,
        "on": read.on,
        "arguments": read.arguments,
    });
    if !read.reads.is_empty() {
        answer["reads"] = read.reads.into();
    }
    answer
}

/// The operation a SQL statement is read as, as [`recognise_statement`] gives
/// it: the values an [`OperationRequest`] for the same step takes.
#[derive(Debug, Clone, PartialEq)]
pub struct RecognisedOperation {
    /// The operation's long name, as `arc operation list` lists it.
    pub long_name: &'static str,
    /// The table the operation is applied to.
    pub on: String,
    /// The tables it reads in its other roles, by role; empty when it reads
    /// none beside `on`.
    pub reads: serde_json::Map<String, serde_json::Value>,
    /// Its arguments, each as typed in the statement.
    pub arguments: serde_json::Map<String, serde_json::Value>,
}

/// **The operation arc reads `sql` as**, or `None` when arc reads it as none:
/// the answer `arc sql recognise` prints, for a caller that asks often and
/// would otherwise start `arc` for each statement.
///
/// The statement is parsed on in-memory DuckDB databases opened for the call
/// and closed before it returns. Nothing in it is bound or run, and no file is
/// read or written.
///
/// `stopped` is asked between parses, of which a long statement can take many,
/// so a caller whose text has moved on can end the call early. Once it answers
/// `true` it must go on doing so.
///
/// # Errors
///
/// Text DuckDB cannot parse as a statement, an empty text and a comment alone
/// among it; text holding more than one statement; a linked DuckDB that gives
/// no parse tree; and a call `stopped` ended.
pub fn recognise_statement(
    sql: &str,
    stopped: &dyn Fn() -> bool,
) -> Result<Option<RecognisedOperation>> {
    let read = read_as_operation_until(sql, CATALOGUE, stopped)?;
    Ok(
        read.map(|(long_name, (on, reads, arguments))| RecognisedOperation {
            long_name,
            on,
            reads,
            arguments,
        }),
    )
}

/// The operation `sql` is read as, by its long name, with the [`Reading`] —
/// the table, the other reads and the arguments — or `None` when it is read as
/// none. The one reading [`recognise`] answers from and [`record_sql`] records
/// on, refused as [`recognise`] describes.
fn read_as_operation(sql: &str) -> Result<Option<(&'static str, Reading)>> {
    read_as_operation_with_catalogue(sql, CATALOGUE)
}

fn read_as_operation_with_catalogue(
    sql: &str,
    catalogue: &[Operation],
) -> Result<Option<(&'static str, Reading)>> {
    read_as_operation_until(sql, catalogue, &|| false)
}

/// [`read_as_operation_with_catalogue`], ended with an error once `stopped`
/// answers `true`.
fn read_as_operation_until(
    sql: &str,
    catalogue: &[Operation],
    stopped: &dyn Fn() -> bool,
) -> Result<Option<(&'static str, Reading)>> {
    crate::sql_tree::on_deep_stack(|| read_on_deep_stack(sql, catalogue, stopped))
}

fn read_on_deep_stack(
    sql: &str,
    catalogue: &[Operation],
    stopped: &dyn Fn() -> bool,
) -> Result<Option<(&'static str, Reading)>> {
    let ended = || refused("the reading of the statement was stopped".to_string());
    if stopped() {
        return Err(ended());
    }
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
    let statement = Statement::parse(sql, stopped)?;
    for op in catalogue {
        let Some(recognised) = op.recognised else {
            continue;
        };
        if let Some(reading) = recognised(&statement) {
            return Ok(Some((op.long_name, reading)));
        }
    }
    // A reader that stopped part way found nothing, which is not the answer
    // that the statement is no operation.
    if stopped() {
        return Err(ended());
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
struct Statement<'a> {
    /// The statement as typed.
    text: String,
    /// DuckDB's tree of `text`.
    tree: serde_json::Value,
    /// `tree` with no locations ([`unlocated`]): what [`Statement::reads_as`] compares.
    shape: serde_json::Value,
    /// The in-memory database `tree` was asked on.
    con: duckdb::Connection,
    /// Whether the caller has stopped waiting for the reading. A reader that
    /// tries several texts asks before each, and tries no more once it is true.
    stopped: &'a dyn Fn() -> bool,
}

impl<'a> Statement<'a> {
    /// `text` and DuckDB's tree of it. Refused when the library gives no tree,
    /// as one with no `json_serialize_sql` does: reading no tree as no operation
    /// would read each filter as a statement arc holds none of.
    fn parse(text: &str, stopped: &'a dyn Fn() -> bool) -> Result<Statement<'a>> {
        let refused_by = |reason: String| {
            Error::Io(std::io::Error::other(format!(
                "the DuckDB library arc is linked with {reason}, so arc cannot read the statement"
            )))
        };
        let con = crate::scratch_duckdb::open_in_memory()
            .map_err(|e| refused_by(format!("opened no in-memory database ({e})")))?;
        let json = tree_json(&con, text)
            .map_err(|e| refused_by(format!("gave no tree from `json_serialize_sql` ({e})")))?;
        let tree = crate::sql_tree::parse(&json)
            .map_err(|reason| refused(format!("arc cannot read the statement: {reason}")))?;
        Ok(Statement {
            text: text.to_string(),
            shape: unlocated(&tree),
            tree,
            con,
            stopped,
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

/// DuckDB's tree of `text` from `json_serialize_sql` on the thread's in-memory
/// reader connection, without binding or running anything.
pub(crate) fn duckdb_sql_tree(text: &str) -> Option<serde_json::Value> {
    on_reader(|con| tree(con, text)).flatten()
}

/// DuckDB's tree of `text`, from `json_serialize_sql` on `con`, or `None` when
/// the query fails or answers something [`crate::sql_tree::parse`] refuses.
fn tree(con: &duckdb::Connection, text: &str) -> Option<serde_json::Value> {
    crate::sql_tree::parse(&tree_json(con, text).ok()?).ok()
}

/// The JSON of [`tree`], as DuckDB wrote it. The function takes a `VARCHAR` and
/// refuses a parameter of no type, and answers DuckDB's `JSON` type, so each side
/// is cast.
fn tree_json(con: &duckdb::Connection, text: &str) -> duckdb::Result<String> {
    let query = "SELECT json_serialize_sql(?::VARCHAR)::VARCHAR";
    con.query_row(query, [text], |row| row.get(0))
}

/// `tree` with each `query_location` and `query_location_length` key left out, at
/// every depth: DuckDB 2.0 gives a node the length of its text as well as where it
/// starts, and `"order"` is longer than `order`, or `*` than nothing.
pub(crate) fn unlocated(tree: &serde_json::Value) -> serde_json::Value {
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
    /// The step's `stage:`, or `None` for a step with none (see
    /// [`RecordedStep::stage`]).
    pub stage: Option<&'a str>,
    /// The step's `group:`, or `None` for a step with none.
    pub group: Option<&'a str>,
    /// The step's `tags:`, or empty for a step with none.
    pub tags: &'a [String],
    /// Top-level `secrets:` names declared on the step, or empty when none are needed.
    pub secrets: &'a [String],
    /// The step's `connection:` (naming a database under `connections:`), or
    /// `None` to leave it unset (or let an operation such as `query-in-database`
    /// set it from its own `connection` argument).
    pub connection: Option<&'a str>,
}

/// What [`record_operation`] recorded.
#[derive(Debug)]
pub(crate) struct Recorded {
    /// The model's path, relative to the protocol's directory.
    pub(crate) model: PathBuf,
    /// What the operation says of the recording, a sentence each, for the
    /// caller to pass on: empty for an operation that says nothing.
    pub(crate) notes: Vec<String>,
    /// DuckDB extensions declared on the recorded step, or empty when none are needed.
    pub(crate) extensions: Vec<String>,
    /// Top-level secrets declared on the recorded step, or empty when none are needed.
    pub(crate) secrets: Vec<String>,
    /// Declared connection written as `connection:` on the recorded step, or
    /// `None` for a DuckDB SQL step.
    pub(crate) connection: Option<String>,
}

impl Recorded {
    /// Structured JSON representation shared by `arc operation record --json`
    /// and `arc mcp`'s `operation_record`. Omits `extensions`, `secrets` and
    /// `connection` when absent or empty.
    pub(crate) fn to_json(&self, step: &str) -> serde_json::Value {
        let mut out = serde_json::json!({
            "step": step,
            "model": self.model.display().to_string(),
            "notes": self.notes,
        });
        if !self.extensions.is_empty() {
            out["extensions"] = serde_json::json!(self.extensions);
        }
        if !self.secrets.is_empty() {
            out["secrets"] = serde_json::json!(self.secrets);
        }
        if let Some(connection) = &self.connection {
            out["connection"] = serde_json::json!(connection);
        }
        out
    }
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
/// all (see [`one_statement`](arguments::one_statement)); a SQL fragment its probe refuses (see
/// [`probed`](arguments::probed)); what the operation's own `checks` refuse, such as a dedupe's key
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

/// Concrete output produced by an operation recording when its output is not
/// the default step table (`STEP_TABLE`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeclaredOutput {
    /// Destination path or URI as written into the step's SQL.
    pub path: String,
    /// Asset kind inferred from the operation's admitted arguments.
    pub kind: OutputKind,
}

/// Kind of non-table output declared by a sink operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OutputKind {
    /// A single local file.
    File,
    /// A local directory (for example partitioned or split outputs).
    Directory,
    /// A remote object-store or network URI.
    Url,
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
    /// DuckDB extensions outside the static core required by this step (plain
    /// lowercase identifiers, sorted and deduplicated), or empty when none are needed.
    pub extensions: Vec<String>,
    /// Read-only `SELECT` query producing the rows a sink operation will write,
    /// or `None` for non-sink operations.
    pub preview_sql: Option<String>,
    /// Concrete non-table outputs declared by a sink operation, or empty for
    /// table-producing operations.
    pub outputs: Vec<DeclaredOutput>,
    /// Declared connection written as `connection:` on the step in
    /// `arcform.yaml` (set for `query-in-database`), or `None` for a step that
    /// runs on the Protocol's own DuckDB database.
    pub connection: Option<String>,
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
    operation_model_for(op, request)
}

/// Resolve the effective step `connection:` from an operation's own step
/// connection (`query-in-database`) and an explicit `OperationRequest::connection`.
fn resolve_step_connection(
    long_name: &str,
    request_connection: Option<&str>,
    op_connection: Option<String>,
) -> Result<Option<String>> {
    if long_name == database_ops::READ_TABLE && request_connection.is_some() {
        return Err(refused(
            "`read-table` runs as DuckDB SQL against the attached connection; pass the \
             connection name in the `connection` argument rather than as a step `connection:`"
                .to_string(),
        ));
    }
    match (op_connection, request_connection) {
        (Some(op_conn), Some(req_conn)) if op_conn != req_conn => Err(refused(format!(
            "`connection` on the request (`{req_conn}`) disagrees with the `connection` \
             argument (`{op_conn}`) of `{long_name}`"
        ))),
        (Some(op_conn), _) => Ok(Some(op_conn)),
        (None, Some(req_conn)) => {
            database_ops::valid_connection_name(req_conn)?;
            Ok(Some(req_conn.to_string()))
        }
        (None, None) => Ok(None),
    }
}

fn operation_model_for(op: &Operation, request: &OperationRequest) -> Result<OperationModel> {
    let OperationRequest {
        long_name: _,
        on,
        reads,
        name,
        arguments,
        description,
        stage,
        group,
        tags,
        secrets,
        connection,
    } = *request;
    let built = op.model(on, reads, name, arguments)?;
    let step_connection = resolve_step_connection(op.long_name, connection, built.connection)?;
    valid_step_name(name)?;
    if let Some(description) = description {
        valid_description(description)?;
    }
    valid_labels(stage, group, tags)?;
    crate::manifest::validate_step_extensions(&format!("step '{name}'"), true, &built.extensions)?;
    crate::secrets::validate_sql_step_secret_names(&format!("step '{name}'"), secrets)?;
    // The splice the record path makes, onto a Protocol of no steps, so a name,
    // description, or extension list that would not read back as itself is
    // refused here too. Top-level `secrets:` and `connections:` declarations
    // belong to a Protocol manifest, so their syntax is validated above and
    // omitted from this synthetic empty-manifest splice.
    let recorded = RecordedStep {
        name: name.to_string(),
        sql: String::new(),
        provenance: String::new(),
        description: description.map(str::to_string),
        extensions: built.extensions.clone(),
        stage: stage.map(str::to_string),
        group: group.map(str::to_string),
        tags: tags.to_vec(),
        connection: None,
    };
    spliced(
        "name: model\nsteps: []\n",
        &recorded,
        &format!("models/01_{}.sql", filename_slug(name)),
        &[],
    )?;
    let notes = op.notes.map(|notes| notes(arguments)).unwrap_or_default();
    Ok(OperationModel {
        model: built.contents,
        notes,
        extensions: built.extensions,
        preview_sql: built.preview_sql,
        outputs: built.outputs,
        connection: step_connection,
    })
}

/// The refusal of a request for an operation arc does not hold, naming those it
/// does.
fn not_held(long_name: &str) -> Error {
    if crate::operator::with_schema(long_name).is_some() {
        return refused(format!(
            "`{long_name}` is an operator (`kind: \"operator\"`), not a SQL operation; record it with `arc operator record` (or MCP `operator_record`)"
        ));
    }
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

/// The built outputs of [`Operation::model`]: admitted reads, generated model
/// bytes, required extensions, validated read-only preview SQL (for sinks),
/// and declared non-table outputs (for sinks).
#[derive(Debug)]
struct BuiltModel {
    reads: Reads,
    contents: String,
    extensions: Vec<String>,
    preview_sql: Option<String>,
    outputs: Vec<DeclaredOutput>,
    connection: Option<String>,
}

/// The query nodes a read-only `SELECT` statement is made of, as DuckDB's
/// `json_serialize_sql` names them.
const PREVIEW_SELECT_NODES: [&str; 4] = [
    "SELECT_NODE",
    "SET_OPERATION_NODE",
    "CTE_NODE",
    "RECURSIVE_CTE_NODE",
];

/// Validate that a sink operation's `preview_sql` is non-empty and parses as
/// exactly one read-only DuckDB `SELECT` query (never `COPY`, DDL, DML, or
/// multiple statements).
fn validate_preview_sql(long_name: &str, sql: &str) -> Result<()> {
    if sql.trim().is_empty() {
        return Err(refused(format!(
            "the preview SQL of `{long_name}` is empty; a sink preview must be one read-only query"
        )));
    }
    match duckdb_statement_count(sql) {
        1 => {}
        0 => {
            return Err(refused(format!(
                "the preview SQL of `{long_name}` is not a valid DuckDB query"
            )));
        }
        _ => {
            return Err(refused(format!(
                "the preview SQL of `{long_name}` holds more than one SQL statement; a sink \
                 preview must be one read-only query"
            )));
        }
    }
    let Some(tree) = duckdb_sql_tree(sql) else {
        return Err(refused(format!(
            "the preview SQL of `{long_name}` could not be parsed as a read-only query"
        )));
    };
    if tree["error"] != serde_json::Value::Bool(false) {
        return Err(refused(format!(
            "the preview SQL of `{long_name}` is not a read-only query"
        )));
    }
    let Some([statement]) = tree["statements"].as_array().map(Vec::as_slice) else {
        return Err(refused(format!(
            "the preview SQL of `{long_name}` must parse as exactly one read-only query"
        )));
    };
    let node_type = statement["node"]["type"].as_str().unwrap_or("");
    if !PREVIEW_SELECT_NODES.contains(&node_type) {
        return Err(refused(format!(
            "the preview SQL of `{long_name}` is not a read-only SELECT query (parsed as \
             {node_type})"
        )));
    }
    Ok(())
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
            stage,
            group,
            tags,
            secrets,
            connection,
        } = *request;
        let manifest_for_conn = if database_ops::referenced_connection(self.long_name, arguments)
            .is_some()
            || connection.is_some()
        {
            Some(Manifest::load(dir)?)
        } else {
            None
        };
        let mode = match manifest_for_conn.as_ref() {
            Some(manifest) => database_ops::ManifestMode::Target(manifest),
            None => database_ops::ManifestMode::Offline,
        };
        let built = self.model_with_mode(on, reads, name, arguments, mode)?;
        let step_connection =
            resolve_step_connection(self.long_name, connection, built.connection)?;
        for table in built.reads.tables() {
            made_by_a_step(dir, table)?;
        }
        if let (Some(manifest), Some(conn)) =
            (manifest_for_conn.as_ref(), step_connection.as_deref())
            && !manifest.connections.contains_key(conn)
        {
            return Err(database_ops::undeclared_connection(conn, manifest));
        }
        if self.long_name == acquire_ddl_ops::MANAGE_DDL {
            for table in acquire_ddl_ops::manage_ddl_referenced_tables(arguments) {
                made_by_a_step(dir, table)?;
            }
            if let Some(dest) = acquire_ddl_ops::manage_ddl_rename_destination(arguments) {
                not_made_by_any_step(dir, dest)?;
            }
        }

        let step = SqlStep {
            name,
            description,
            stage,
            group,
            tags,
            contents: &built.contents,
            extensions: &built.extensions,
            secrets,
            connection: step_connection.as_deref(),
        };
        let (model, _) = crate::history::record_sql_step_with_history(dir, &step, history)?;
        let notes = self.notes.map(|notes| notes(arguments)).unwrap_or_default();
        Ok(Recorded {
            model,
            notes,
            extensions: built.extensions,
            secrets: secrets.to_vec(),
            connection: step_connection,
        })
    }

    /// The tables a recording of this operation reads, admitted, the bytes of
    /// its model (the [`GENERATED_MARKER`] line with the [`provenance`], the
    /// [`OPERATION_RECORD`] line, then the operation's SQL), the required
    /// DuckDB extensions (sorted and deduplicated), and any validated read-only
    /// `preview_sql` and declared non-table `outputs`. Refused as
    /// [`record_operation`] describes for the arguments and the reads, for a
    /// provenance that spans lines, and for a sink whose `preview_sql` is not
    /// one read-only query; it reads no protocol, so whether a step makes each
    /// table is the caller's to ask.
    fn model(
        &self,
        on: Option<&str>,
        reads: &serde_json::Map<String, serde_json::Value>,
        name: &str,
        arguments: &serde_json::Map<String, serde_json::Value>,
    ) -> Result<BuiltModel> {
        self.model_with_mode(
            on,
            reads,
            name,
            arguments,
            database_ops::ManifestMode::Offline,
        )
    }

    fn model_with_mode(
        &self,
        on: Option<&str>,
        reads: &serde_json::Map<String, serde_json::Value>,
        name: &str,
        arguments: &serde_json::Map<String, serde_json::Value>,
        mode: database_ops::ManifestMode<'_>,
    ) -> Result<BuiltModel> {
        crate::sql_tree::on_deep_stack(|| {
            self.model_on_deep_stack(on, reads, name, arguments, mode)
        })
    }

    fn model_on_deep_stack(
        &self,
        on: Option<&str>,
        reads: &serde_json::Map<String, serde_json::Value>,
        name: &str,
        arguments: &serde_json::Map<String, serde_json::Value>,
        mode: database_ops::ManifestMode<'_>,
    ) -> Result<BuiltModel> {
        self.admit_with_mode(arguments, name, mode)?;
        let reads = self.admit_reads(on, reads)?;
        if let Some(reads_checks) = self.reads_checks {
            reads_checks(&reads, arguments)?;
        }
        let provenance = provenance(self.long_name, &reads);
        one_line(&provenance)?;
        let recording = Recording {
            name,
            on: reads.one("table"),
            reads: &reads,
            arguments,
        };
        let sql = refuse_internal_name_clash(self.long_name, name, (self.sql)(&recording));
        let extensions = self.required_extensions(&recording);
        let preview_sql = match self.preview_sql {
            Some(build_preview) => {
                let query = build_preview(&recording);
                validate_preview_sql(self.long_name, &query)?;
                Some(query)
            }
            None => None,
        };
        let outputs = self
            .outputs
            .map(|build_outputs| build_outputs(&recording))
            .unwrap_or_default();
        let record = self.record_of(&reads, arguments);
        let mut contents =
            format!("{GENERATED_MARKER} {provenance}\n{OPERATION_RECORD} {record}\n{sql}");
        if !contents.ends_with('\n') {
            contents.push('\n');
        }
        let connection = database_ops::step_connection(self.long_name, arguments);
        Ok(BuiltModel {
            reads,
            contents,
            extensions,
            preview_sql,
            outputs,
            connection,
        })
    }

    fn required_extensions(&self, recording: &Recording) -> Vec<String> {
        let Some(f) = self.extensions else {
            return Vec::new();
        };
        let mut exts: Vec<String> = f(recording).into_iter().map(str::to_string).collect();
        exts.sort();
        exts.dedup();
        exts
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

/// Parsed `-- operation:` metadata from a generated SQL model, shared by
/// [`read_step`] and [`update_operation`].
struct ParsedOperationRecord {
    long_name: String,
    on: Option<String>,
    reads: serde_json::Map<String, serde_json::Value>,
    arguments: serde_json::Map<String, serde_json::Value>,
    as_recorded: bool,
    raw_record: serde_json::Map<String, serde_json::Value>,
}

/// Parse the `-- generated:` / `-- operation:` header of `model` and verify
/// `as_recorded` against `catalogue`. Returns `Ok(None)` when `model` does not
/// carry both marker lines (for example a hand-authored file, a non-operation
/// SQL step, or an amended model).
fn parse_operation_record(
    sql_abs: &Path,
    step_name: &str,
    model: &str,
    catalogue: &[Operation],
) -> Result<Option<ParsedOperationRecord>> {
    if !sql_is_generated(model) {
        return Ok(None);
    }
    let Some(line) = model
        .lines()
        .nth(1)
        .and_then(|line| line.strip_prefix(OPERATION_RECORD))
    else {
        return Ok(None);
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
    let reads = match record.get("reads") {
        Some(serde_json::Value::Object(object)) => object.clone(),
        None => serde_json::Map::new(),
        Some(_) => return Err(unreadable()),
    };
    let arguments = match record.get("arguments") {
        Some(serde_json::Value::Object(object)) => object.clone(),
        None => serde_json::Map::new(),
        Some(_) => return Err(unreadable()),
    };
    let on = match record.get("on") {
        None => None,
        Some(serde_json::Value::String(on)) => Some(on.clone()),
        Some(_) => return Err(unreadable()),
    };
    let as_recorded = catalogue
        .iter()
        .find(|op| op.long_name == long_name)
        .is_some_and(|op| {
            op.model_with_mode(
                on.as_deref(),
                &reads,
                step_name,
                &arguments,
                database_ops::ManifestMode::ReadBack,
            )
            .is_ok_and(|built| built.contents == model)
        });
    Ok(Some(ParsedOperationRecord {
        long_name: long_name.to_string(),
        on,
        reads,
        arguments,
        as_recorded,
        raw_record: record,
    }))
}

/// The local folder the step `step_name` writes, as its `path` argument names it,
/// when `model` is, byte for byte, what arc writes for a file-writing operation whose
/// output is a folder: a partitioned export, or a Delta Lake or Iceberg table. `None`
/// for any other step, including a hand-edited model, whose folder is the author's to
/// manage.
pub(crate) fn recorded_output_folder(step_name: &str, model: &str) -> Option<String> {
    let parsed =
        parse_operation_record(Path::new(step_name), step_name, model, CATALOGUE).ok()??;
    if !parsed.as_recorded {
        return None;
    }
    let op = operation(&parsed.long_name)?;
    let build_outputs = op.outputs?;
    let reads = op.admit_reads(parsed.on.as_deref(), &parsed.reads).ok()?;
    build_outputs(&Recording {
        name: step_name,
        on: reads.one("table"),
        reads: &reads,
        arguments: &parsed.arguments,
    })
    .into_iter()
    .find(|output| output.kind == OutputKind::Directory)
    .map(|output| output.path)
}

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
    let Some(step) = manifest.leaves().into_iter().find(|s| s.name == step_name) else {
        let names: Vec<&str> = manifest
            .leaves()
            .into_iter()
            .map(|s| s.name.as_str())
            .collect();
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
    let Some(parsed) = parse_operation_record(&sql_abs, step_name, &model, CATALOGUE)? else {
        return Ok(none);
    };

    let mut answer = serde_json::Map::new();
    answer.insert("step".to_string(), step_name.into());
    answer.insert("model".to_string(), sql_rel.into());
    for key in ["operation", "on", "reads", "arguments"] {
        if let Some(value) = parsed.raw_record.get(key) {
            answer.insert(key.to_string(), value.clone());
        }
    }
    answer.insert("as_recorded".to_string(), parsed.as_recorded.into());
    Ok(answer.into())
}

/// How [`update_operation`] updates an existing SQL step's `secrets:` key.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SecretsUpdate<'a> {
    /// Leave any existing `secrets:` untouched.
    Keep,
    /// Replace `secrets:` with this slice of declared top-level secret names.
    Set(&'a [String]),
    /// Clear `secrets:` (deleting the key in a block mapping, or setting `[]` in
    /// flow or dash-line layouts).
    Clear,
}

/// What a caller asks [`update_operation`] to change on an existing generated
/// SQL operation step.
#[derive(Clone, Copy)]
pub(crate) struct OperationUpdateRequest<'a> {
    /// The existing step's name.
    pub(crate) step: &'a str,
    /// Replacement operation long name, or `None` to keep the recorded operation.
    pub(crate) long_name: Option<&'a str>,
    /// Replacement `--on` table (shorthand for `reads.table`), if any.
    pub(crate) on: Option<&'a str>,
    /// Replacement role->table reads map.
    pub(crate) reads: &'a serde_json::Map<String, serde_json::Value>,
    /// Replacement operation arguments map.
    pub(crate) arguments: &'a serde_json::Map<String, serde_json::Value>,
    /// Whether to keep, replace, or clear the step's `secrets:`.
    pub(crate) secrets: SecretsUpdate<'a>,
    /// Whether to keep, replace/add, or clear the step's `description:`.
    pub(crate) description: DescriptionUpdate<'a>,
}

/// What [`update_operation`] wrote (or found already matching).
#[derive(Debug)]
pub(crate) struct OperationUpdated {
    /// The operation's long name now recorded on the step.
    pub(crate) operation: String,
    /// The model's path, relative to the protocol's directory.
    pub(crate) model: PathBuf,
    /// Notes emitted by the operation for the updated arguments.
    pub(crate) notes: Vec<String>,
    /// Resulting DuckDB extensions declared on the step.
    pub(crate) extensions: Vec<String>,
    /// Resulting top-level secrets declared on the step.
    pub(crate) secrets: Vec<String>,
    /// Resulting `connection:` declared on the step, or `None` for a DuckDB SQL step.
    pub(crate) connection: Option<String>,
    /// True if the SQL file or `arcform.yaml` changed on disk.
    pub(crate) changed: bool,
}

impl OperationUpdated {
    /// Structured JSON representation shared by `arc operation update --json`
    /// and `arc mcp`'s `operation_update`. Omits `extensions`, `secrets` and
    /// `connection` when absent or empty.
    pub(crate) fn to_json(&self, step: &str) -> serde_json::Value {
        let mut out = serde_json::json!({
            "step": step,
            "operation": self.operation,
            "model": self.model.display().to_string(),
            "notes": self.notes,
            "changed": self.changed,
        });
        if !self.extensions.is_empty() {
            out["extensions"] = serde_json::json!(self.extensions);
        }
        if !self.secrets.is_empty() {
            out["secrets"] = serde_json::json!(self.secrets);
        }
        if let Some(connection) = &self.connection {
            out["connection"] = serde_json::json!(connection);
        }
        out
    }
}

/// Validate that `sql_rel` stays inside `dir` (lexically and after
/// canonicalisation), targets no protected Protocol file, and is a regular
/// file, then read its contents. Shared by [`recorded_operation_for_update`]
/// and [`update_operation_with_catalogue`].
fn read_step_sql_for_update(
    dir: &Path,
    step_name: &str,
    sql_rel: &str,
) -> Result<(PathBuf, String)> {
    use crate::protocol_files::{ReplaceFault, replace_fault, stays_inside_by_name};

    let outside = || {
        refused(format!(
            "step `{step_name}` cites {sql_rel}, which is outside the Protocol folder {}; arc \
             updates only a model inside it",
            dir.display()
        ))
    };
    if !stays_inside_by_name(Path::new(sql_rel)) {
        return Err(outside());
    }
    let sql_abs = dir.join(sql_rel);
    match replace_fault(dir, &sql_abs) {
        None => {}
        Some(ReplaceFault::Outside) => return Err(outside()),
        Some(ReplaceFault::Protected(own)) => {
            return Err(refused(format!(
                "step `{step_name}` cites {sql_rel}, which is a Protocol's {own}; arc does not \
                 write SQL over a spec or a version log"
            )));
        }
    }
    if std::fs::metadata(&sql_abs).is_ok_and(|m| !m.is_file()) {
        return Err(refused(format!(
            "step `{step_name}` cites {sql_rel}, which is not a regular file; arc updates only a \
             file"
        )));
    }
    let current = std::fs::read_to_string(&sql_abs).map_err(|_| Error::SqlFileNotFound {
        step: step_name.to_string(),
        path: sql_abs.clone(),
    })?;
    Ok((sql_abs, current))
}

/// Resolve the recorded operation's long name for `step_name` when a CLI caller
/// invokes `arc operation update` without `--operation`, so `--arg` and `--read`
/// can be typed against that operation before [`update_operation`] runs.
pub(crate) fn recorded_operation_for_update(dir: &Path, step_name: &str) -> Result<String> {
    let manifest = Manifest::load(dir)?;
    let Some(step) = manifest.leaves().into_iter().find(|s| s.name == step_name) else {
        let names: Vec<&str> = manifest
            .leaves()
            .into_iter()
            .map(|s| s.name.as_str())
            .collect();
        let suffix = if names.is_empty() {
            "the protocol has no steps".to_string()
        } else {
            format!("the protocol's steps are {}", names.join(", "))
        };
        return Err(refused(format!("no step named `{step_name}`; {suffix}")));
    };
    let Some(sql_rel) = step.sql.as_deref() else {
        return Err(refused(format!(
            "step `{step_name}` is not a `sql:` step; only a recorded SQL operation step can be \
             updated here"
        )));
    };
    let (sql_abs, current) = read_step_sql_for_update(dir, step_name, sql_rel)?;
    let Some(parsed) = parse_operation_record(&sql_abs, step_name, &current, CATALOGUE)? else {
        return Err(refused(format!(
            "step `{step_name}` was not recorded as an operation; only a generated operation \
             step can be updated in place"
        )));
    };
    if !parsed.as_recorded {
        return Err(refused(format!(
            "step `{step_name}` does not match the SQL this arc writes for its recorded \
             operation (`as_recorded` is false: edited by hand, or written by a different arc \
             version); `arc operation update` refuses to overwrite it — edit the SQL directly \
             with `arc sql rewrite` or re-record the step"
        )));
    }
    Ok(parsed.long_name)
}

/// Update an existing generated SQL operation step in place: rewrites its
/// existing `models/` file and updates `step.extensions`, `step.secrets`, and
/// `step.description` in `arcform.yaml` without moving the step or disturbing
/// surrounding YAML comments, recording snapshots in local history.
///
/// Refuses (leaving both files untouched): a missing manifest or step; a
/// non-`sql:` step; a model path leaving the Protocol folder or targeting a
/// protected file; a step not recorded as an operation or whose model was
/// hand-edited away from its `-- operation:` record (`as_recorded == false`);
/// an invalid operation, argument, read table (checked only against steps
/// preceding `step`), secret, or description.
pub(crate) fn update_operation(
    dir: &Path,
    request: &OperationUpdateRequest,
    history: &crate::history::LocalHistory,
) -> Result<OperationUpdated> {
    update_operation_with_catalogue(dir, request, history, CATALOGUE)
}

/// Refuse to change the step named `step_name` where it sits inside a block: the commands
/// that change a recorded step address it by its place in `steps:`, which a step inside a
/// block does not have.
fn refuse_inside_a_block(manifest: &Manifest, step_name: &str) -> Result<()> {
    match manifest.block_of(step_name) {
        Some(block) => Err(refused(format!(
            "step `{step_name}` is inside the block `{}`, and this changes only a step outside a block",
            block.name
        ))),
        None => Ok(()),
    }
}

fn update_operation_with_catalogue(
    dir: &Path,
    request: &OperationUpdateRequest,
    history: &crate::history::LocalHistory,
    catalogue: &[Operation],
) -> Result<OperationUpdated> {
    use crate::protocol_files::replace_file_with_history;

    let step_name = request.step;
    let desc_scalars = match request.description {
        DescriptionUpdate::Keep => None,
        DescriptionUpdate::Set(desc) => {
            valid_description(desc)?;
            let flow = serde_json::to_string(desc)
                .map_err(|e| refused(format!("description cannot be quoted as YAML: {e}")))?;
            Some((description_scalar(desc), flow))
        }
        DescriptionUpdate::Clear => None,
    };

    let manifest_path = dir.join(MANIFEST_FILENAME);
    if !manifest_path.exists() {
        return Err(Error::ManifestNotFound);
    }
    let original = std::fs::read_to_string(&manifest_path).map_err(|e| Error::FileRead {
        path: manifest_path.clone(),
        source: e,
    })?;
    let manifest_before = Manifest::from_yaml_str(&original)?;
    refuse_inside_a_block(&manifest_before, step_name)?;
    // top level: this changes the entry where it is written, by its place in `steps:`.
    let entries = manifest_before.top_level_steps();
    let steps_before = entries.len();
    let Some((step_index, existing)) = entries
        .iter()
        .enumerate()
        .find(|(_, s)| s.name == step_name)
    else {
        let names: Vec<&str> = entries.iter().map(|s| s.name.as_str()).collect();
        let suffix = if names.is_empty() {
            "the protocol has no steps".to_string()
        } else {
            format!("the protocol's steps are {}", names.join(", "))
        };
        return Err(refused(format!("no step named `{step_name}`; {suffix}")));
    };
    let Some(sql_rel) = existing.sql.as_deref() else {
        return Err(refused(format!(
            "step `{step_name}` is not a `sql:` step; only a recorded SQL operation step can be \
             updated here"
        )));
    };
    let (sql_abs, current) = read_step_sql_for_update(dir, step_name, sql_rel)?;
    let Some(parsed) = parse_operation_record(&sql_abs, step_name, &current, catalogue)? else {
        return Err(refused(format!(
            "step `{step_name}` was not recorded as an operation; only a generated operation \
             step can be updated in place"
        )));
    };
    if !parsed.as_recorded {
        return Err(refused(format!(
            "step `{step_name}` does not match the SQL this arc writes for its recorded \
             operation (`as_recorded` is false: edited by hand, or written by a different arc \
             version); `arc operation update` refuses to overwrite it — edit the SQL directly \
             with `arc sql rewrite` or re-record the step"
        )));
    }

    // When `request.long_name` is supplied, treat the request as a full
    // replacement of the operation specification (`operation`, `on`, `reads`,
    // `arguments`) so callers can switch operations or clear optional
    // arguments deterministically. When `request.long_name` is omitted, keep
    // the recorded operation and merge only the supplied fields (`on`/`reads`
    // replaced if either is supplied, otherwise kept; `arguments` keys
    // overlaid onto the recorded arguments).
    let merged_arguments: serde_json::Map<String, serde_json::Value>;
    let (target_long_name, target_on, target_reads, target_arguments) =
        if let Some(long_name) = request.long_name {
            (long_name, request.on, request.reads, request.arguments)
        } else {
            let (on, reads) = if request.on.is_none() && request.reads.is_empty() {
                (parsed.on.as_deref(), &parsed.reads)
            } else {
                (request.on, request.reads)
            };
            merged_arguments = if request.arguments.is_empty() {
                parsed.arguments.clone()
            } else {
                let mut merged = parsed.arguments.clone();
                for (k, v) in request.arguments {
                    merged.insert(k.clone(), v.clone());
                }
                merged
            };
            (parsed.long_name.as_str(), on, reads, &merged_arguments)
        };
    let Some(op) = catalogue.iter().find(|op| op.long_name == target_long_name) else {
        return Err(not_held(target_long_name));
    };
    let built = op.model_with_mode(
        target_on,
        target_reads,
        step_name,
        target_arguments,
        database_ops::ManifestMode::Target(&manifest_before),
    )?;
    for table in built.reads.tables() {
        made_by_a_step_before(dir, table, Some(step_name))?;
    }
    if op.long_name == acquire_ddl_ops::MANAGE_DDL {
        for table in acquire_ddl_ops::manage_ddl_referenced_tables(target_arguments) {
            made_by_a_step_before(dir, table, Some(step_name))?;
        }
        if let Some(dest) = acquire_ddl_ops::manage_ddl_rename_destination(target_arguments) {
            not_made_by_any_step_other_than(dir, dest, step_name)?;
        }
    }

    // Sync `step.extensions` while preserving existing order: keep every
    // existing entry that is either user-declared or still required by the
    // updated model, then append any newly required extensions not yet listed.
    let prev_op_exts = recorded_operation_extensions(&current, step_name, catalogue);
    let mut synced_extensions: Vec<String> = existing
        .extensions
        .iter()
        .filter(|ext| !prev_op_exts.contains(ext) || built.extensions.contains(ext))
        .cloned()
        .collect();
    for ext in &built.extensions {
        if !synced_extensions.contains(ext) {
            synced_extensions.push(ext.clone());
        }
    }
    crate::manifest::validate_step_extensions(
        &format!("step '{step_name}'"),
        true,
        &synced_extensions,
    )?;

    let synced_secrets = match request.secrets {
        SecretsUpdate::Keep => existing.secrets.clone(),
        SecretsUpdate::Set(new_secrets) => {
            crate::secrets::validate_sql_step_secrets(
                &format!("step '{step_name}'"),
                new_secrets,
                &manifest_before.secrets,
            )?;
            new_secrets.to_vec()
        }
        SecretsUpdate::Clear => Vec::new(),
    };

    let expected_description = match request.description {
        DescriptionUpdate::Keep => existing.description.as_deref(),
        DescriptionUpdate::Set(d) => Some(d),
        DescriptionUpdate::Clear => None,
    };
    let ext_edit =
        (synced_extensions != existing.extensions).then_some(synced_extensions.as_slice());
    let secrets_edit = (synced_secrets != existing.secrets).then_some(synced_secrets.as_slice());
    let desc_edit = match request.description {
        DescriptionUpdate::Keep => crate::edit::StepDescriptionEdit::Keep,
        DescriptionUpdate::Set(d) if existing.description.as_deref() == Some(d) => {
            crate::edit::StepDescriptionEdit::Keep
        }
        DescriptionUpdate::Set(_) => {
            let (block, flow) = desc_scalars
                .as_ref()
                .expect("validated description scalars present");
            crate::edit::StepDescriptionEdit::Set {
                block: block.as_str(),
                flow: flow.as_str(),
            }
        }
        DescriptionUpdate::Clear if existing.description.is_none() => {
            crate::edit::StepDescriptionEdit::Keep
        }
        DescriptionUpdate::Clear => crate::edit::StepDescriptionEdit::Clear,
    };

    let prev_op_conn = database_ops::step_connection(&parsed.long_name, &parsed.arguments);
    let conn_scalars = built
        .connection
        .as_deref()
        .map(|conn| {
            let flow = serde_json::to_string(conn)
                .map_err(|e| refused(format!("connection cannot be quoted as YAML: {e}")))?;
            Ok::<_, Error>((description_scalar(conn), flow))
        })
        .transpose()?;
    let (expected_connection, conn_edit) = match built.connection.as_deref() {
        Some(conn) if existing.connection.as_deref() == Some(conn) => {
            (Some(conn), crate::edit::StepDescriptionEdit::Keep)
        }
        Some(conn) => {
            let (block, flow) = conn_scalars
                .as_ref()
                .expect("validated connection scalars present");
            (
                Some(conn),
                crate::edit::StepDescriptionEdit::Set {
                    block: block.as_str(),
                    flow: flow.as_str(),
                },
            )
        }
        None if (prev_op_conn.is_some() || op.long_name == database_ops::READ_TABLE)
            && existing.connection.is_some() =>
        {
            (None, crate::edit::StepDescriptionEdit::Clear)
        }
        None => (
            existing.connection.as_deref(),
            crate::edit::StepDescriptionEdit::Keep,
        ),
    };

    let manifest_edits = crate::edit::step_operation_update_edits(
        &original,
        step_name,
        ext_edit,
        secrets_edit,
        desc_edit,
        conn_edit,
    )?;
    if !manifest_edits.is_empty() {
        let preview = apply_edits(&original, &manifest_edits)?;
        let reloaded = preview.manifest();
        // top level: this changes the entry where it is written, by its place in `steps:`.
        let faithful = reloaded.top_level_steps().len() == steps_before
            && reloaded
                .top_level_steps()
                .get(step_index)
                .is_some_and(|updated| {
                    updated.name == step_name
                        && updated.sql.as_deref() == Some(sql_rel)
                        && updated.extensions == synced_extensions
                        && updated.secrets == synced_secrets
                        && updated.description.as_deref() == expected_description
                        && updated.connection.as_deref() == expected_connection
                });
        if !faithful {
            return Err(Error::EditTarget {
                path: format!("steps[name={step_name}]"),
                detail: format!(
                    "the step {step_name:?} does not update faithfully — spliced into the \
                     manifest it reads back as something other than itself"
                ),
            });
        }
    }

    let sql_changed = built.contents != current;
    let manifest_changed = !manifest_edits.is_empty();
    if sql_changed {
        replace_file_with_history(dir, &sql_abs, &built.contents, history)?;
    }
    if manifest_changed
        && let Err(e) = crate::history::edit_spec_with_history(dir, &manifest_edits, history)
    {
        if sql_changed
            && let Err(restore_err) = replace_file_with_history(dir, &sql_abs, &current, history)
        {
            return Err(Error::Io(std::io::Error::other(format!(
                "{e}; rollback of {} also failed: {restore_err}",
                sql_abs.display()
            ))));
        }
        return Err(e);
    }

    let notes = op
        .notes
        .map(|notes| notes(target_arguments))
        .unwrap_or_default();
    Ok(OperationUpdated {
        operation: op.long_name.to_string(),
        model: PathBuf::from(sql_rel),
        notes,
        extensions: synced_extensions,
        secrets: synced_secrets,
        connection: expected_connection.map(str::to_string),
        changed: sql_changed || manifest_changed,
    })
}

/// Parse the recorded `manage-ddl` arguments from a generated SQL file when
/// line 1 carries [`GENERATED_MARKER`] and line 2 carries [`OPERATION_RECORD`].
fn recorded_manage_ddl_args(sql: &str) -> Option<serde_json::Map<String, serde_json::Value>> {
    if !sql_is_generated(sql) {
        return None;
    }
    let line = sql.lines().nth(1)?.strip_prefix(OPERATION_RECORD)?;
    let serde_json::Value::Object(mut record) = serde_json::from_str(line.trim()).ok()? else {
        return None;
    };
    if record.get("operation").and_then(serde_json::Value::as_str)
        != Some(acquire_ddl_ops::MANAGE_DDL)
    {
        return None;
    }
    match record.remove("arguments") {
        Some(serde_json::Value::Object(args)) => Some(args),
        _ => None,
    }
}

/// Target table linked to a recorded `manage-ddl` `drop_index` step, so
/// `AssetGraph` and `upstream_inputs` track rebuilds of that table's
/// earlier creators without triggering on in-place table mutators.
pub(crate) fn manage_ddl_drop_index_target(sql: &str) -> Option<String> {
    let args = recorded_manage_ddl_args(sql)?;
    if args.get("action").and_then(serde_json::Value::as_str) != Some("drop_index") {
        return None;
    }
    args.get("target")
        .and_then(serde_json::Value::as_str)
        .map(str::to_string)
}

/// Source table consumed by a recorded `manage-ddl` `rename_table` step when
/// `new_name` differs case-insensitively from `target`. Used by
/// `compute_staleness` so that whenever the rename step itself is stale (e.g.
/// after a failed attempt or a `new_name` edit), the earlier step that creates
/// `target` is also marked stale and rebuilds `target` before the rename runs.
pub(crate) fn manage_ddl_rename_source_from_sql(sql: &str) -> Option<String> {
    let args = recorded_manage_ddl_args(sql)?;
    acquire_ddl_ops::manage_ddl_rename_destination(&args)?;
    args.get("target")
        .and_then(serde_json::Value::as_str)
        .map(str::to_string)
}

/// Quoted destination table of an unmodified recorded `manage-ddl`
/// `rename_table` step when `new_name` differs case-insensitively from
/// `target`. Used by the runner when re-running a previously succeeded rename
/// step to drop its own prior output inside a transaction without touching
/// table comments or untracked tables.
pub(crate) fn manage_ddl_rename_destination_from_sql(step_name: &str, sql: &str) -> Option<String> {
    let args = recorded_manage_ddl_args(sql)?;
    let dest = acquire_ddl_ops::manage_ddl_rename_destination(&args)?;
    let op = operation(acquire_ddl_ops::MANAGE_DDL)?;
    let empty = serde_json::Map::new();
    let built = op.model(None, &empty, step_name, &args).ok()?;
    if built.contents != sql {
        return None;
    }
    Some(quote_ident(dest))
}

// ----------------------------------------------- recording an operator step

/// What a caller asks [`record_operator`] to record. The command line and `arc
/// mcp` each build one from what they were given and hand it over unchanged.
#[derive(Clone, Copy)]
pub(crate) struct OperatorRequest<'a> {
    /// The operator's name or versioned reference, as a step's `op:` names it
    /// (for example `http_fetch` or `parquet_export@1`).
    pub(crate) operator: &'a str,
    /// The new step's name.
    pub(crate) name: &'a str,
    /// The step's `with:` block, an object.
    pub(crate) with: &'a serde_json::Value,
    /// The step's `description:`, or `None` for a step with none.
    pub(crate) description: Option<&'a str>,
    /// The step's `stage:`, or `None` for a step with none (see
    /// [`RecordedStep::stage`]).
    pub(crate) stage: Option<&'a str>,
    /// The step's `group:`, or `None` for a step with none.
    pub(crate) group: Option<&'a str>,
    /// The step's `tags:`, or empty for a step with none.
    pub(crate) tags: &'a [String],
}

/// How [`update_operator`] treats an existing step's `description:` key.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DescriptionUpdate<'a> {
    /// Leave any existing `description:` untouched.
    Keep,
    /// Set or replace `description:` with this one-line string.
    Set(&'a str),
    /// Clear `description:` if present (deleting the key on its own line in a
    /// block mapping, or setting it to `null` in flow or dash-line layouts).
    Clear,
}

/// What a caller asks [`update_operator`] to change on an existing `op:` step.
#[derive(Clone, Copy)]
pub(crate) struct OperatorUpdateRequest<'a> {
    /// The existing step's name.
    pub(crate) step: &'a str,
    /// The replacement `with:` block, an object.
    pub(crate) with: &'a serde_json::Value,
    /// Whether to keep, replace/add, or clear the step's `description:`.
    pub(crate) description: DescriptionUpdate<'a>,
}

/// What [`update_operator`] wrote back to disk.
#[derive(Debug)]
pub(crate) struct OperatorUpdated {
    /// The step's `op:` reference as kept in the manifest (for example `umap_project@1`).
    pub(crate) operator: String,
    /// The validated spec now on disk.
    #[allow(dead_code)]
    pub(crate) spec: ValidatedSpec,
}

/// Validate `with` against `op_ref` (`name` or `name@<semver>`) using the
/// two-stage [`check_with_full`](crate::operator::check_with_full) gate,
/// turning unknown operators, unsatisfied semver constraints, and structural or
/// semantic `with:` faults into clear refusal errors.
fn validate_operator_with_ref(op_ref: &str, with: &serde_json::Value) -> Result<()> {
    if op_ref != op_ref.trim() || op_ref.chars().any(char::is_control) {
        return Err(refused(format!(
            "operator reference {op_ref:?} contains leading/trailing whitespace or control characters"
        )));
    }
    let checked = crate::operator::check_with_full(op_ref, with).map_err(|e| {
        let msg = e.to_string();
        if msg.contains("unknown operator") {
            refused(format!(
                "unknown operator `{op_ref}` — call operator_describe with no arguments to list the catalog"
            ))
        } else {
            refused(msg)
        }
    })?;
    if !checked.valid {
        let messages: Vec<&str> = checked.faults.iter().map(|f| f.message.as_str()).collect();
        return Err(refused(format!(
            "`with` does not fit `{op_ref}`: {}",
            messages.join("; ")
        )));
    }
    Ok(())
}

/// Record an `op:` step of the operator `request.operator` (bare `name` or
/// versioned `name@<semver>`), named `request.name` and configured by
/// `request.with`, at the end of `steps` of the protocol at `dir`, and return
/// the validated spec now on disk.
///
/// The step is `name:`, `op:`, `with:` as a block mapping, then `description:`
/// when one is given, and nothing else. `with` is checked against both the
/// operator's JSON Schema and its typed config parser (see
/// [`check_with_full`](crate::operator::check_with_full)) before anything is
/// written, so a block that misses a required field, carries a value of the
/// wrong type, or violates an operator semantic rule is refused here, with the
/// fault named, rather than at the next load. The splice is applied and gated
/// in memory first, then written through
/// [`record_validated_step_with_history`](crate::history::record_validated_step_with_history),
/// so the recording is a version of the protocol. Nothing runs.
///
/// Refused, with the protocol's directory untouched: an operator arc does not
/// hold or an unsatisfied version constraint; a `with` that is not an object or
/// that fails schema or typed validation; a step name or a description the
/// record path refuses (see [`record_step`]); and a result the loader refuses,
/// a name a step already has among them. Each refusal's message names what was
/// wrong.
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
        stage,
        group,
        tags,
    } = *request;
    validate_operator_with_ref(operator, with)?;
    valid_step_name(name)?;
    if let Some(description) = description {
        valid_description(description)?;
    }
    valid_labels(stage, group, tags)?;

    let manifest_path = dir.join(MANIFEST_FILENAME);
    if !manifest_path.exists() {
        return Err(Error::ManifestNotFound);
    }
    let original = std::fs::read_to_string(&manifest_path).map_err(|e| Error::FileRead {
        path: manifest_path.clone(),
        source: e,
    })?;
    // top level: a recorded step is added as the last entry of `steps:`.
    let steps_before = Manifest::from_yaml_str(&original)?.top_level_steps().len();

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
                if line.is_empty() {
                    item.push('\n');
                } else {
                    item.push_str(&format!("{indent}    {line}\n"));
                }
            }
        }
        if let Some(description) = description {
            item.push_str(&format!(
                "{indent}  description: {}\n",
                description_scalar(description)
            ));
        }
        push_labels(&mut item, indent, stage, group, tags);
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
    // top level: the recorded step is the last entry of `steps:`.
    let entries = manifest.top_level_steps();
    let faithful = entries.len() == steps_before + 1
        && entries.last().is_some_and(|last| {
            last.name == name
                && last.op.as_deref() == Some(operator)
                && last.with == wanted
                && last.description.as_deref() == description
                && labels_read_back(last, stage, group, tags)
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

/// Update the `with:` block (and optionally the `description:`) of an existing
/// `op:` step in the protocol at `dir`, preserving surrounding manifest
/// comments, blank lines, and sibling steps verbatim, and recording the change
/// in local history.
///
/// The replacement `with:` is validated through
/// [`check_with_full`](crate::operator::check_with_full) against the step's
/// existing `op:` reference before anything is written. The edits are applied
/// and checked for faithful reload in memory first, then committed through
/// [`edit_spec_with_history`](crate::history::edit_spec_with_history). Nothing
/// runs.
///
/// Refused, with the protocol's directory untouched: a missing manifest or step;
/// a non-`op:` step (`sql:`, `command:`, `check:`); an unknown or unsatisfied
/// `op:` reference; a `with` that fails schema or typed config validation; an
/// invalid description; or a splice that does not reload faithfully.
pub(crate) fn update_operator(
    dir: &Path,
    request: &OperatorUpdateRequest,
    history: &crate::history::LocalHistory,
) -> Result<OperatorUpdated> {
    let OperatorUpdateRequest {
        step: step_name,
        with,
        description,
    } = *request;
    let desc_scalars = match description {
        DescriptionUpdate::Keep => None,
        DescriptionUpdate::Set(desc) => {
            valid_description(desc)?;
            let flow = serde_json::to_string(desc)
                .map_err(|e| refused(format!("description cannot be quoted as YAML: {e}")))?;
            Some((description_scalar(desc), flow))
        }
        DescriptionUpdate::Clear => None,
    };

    let manifest_path = dir.join(MANIFEST_FILENAME);
    if !manifest_path.exists() {
        return Err(Error::ManifestNotFound);
    }
    let original = std::fs::read_to_string(&manifest_path).map_err(|e| Error::FileRead {
        path: manifest_path.clone(),
        source: e,
    })?;
    let manifest_before = Manifest::from_yaml_str(&original)?;
    refuse_inside_a_block(&manifest_before, step_name)?;
    // top level: this changes the entry where it is written, by its place in `steps:`.
    let entries = manifest_before.top_level_steps();
    let steps_before = entries.len();
    let Some(existing) = entries.iter().find(|s| s.name == step_name) else {
        let names: Vec<&str> = entries.iter().map(|s| s.name.as_str()).collect();
        let suffix = if names.is_empty() {
            "the protocol has no steps".to_string()
        } else {
            format!("the protocol's steps are {}", names.join(", "))
        };
        return Err(refused(format!("no step named `{step_name}`; {suffix}")));
    };
    let Some(op_ref) = existing.op.as_deref() else {
        return Err(refused(format!(
            "step `{step_name}` is not an operator (`op:`) step; only an operator step's `with:` \
             can be updated here"
        )));
    };
    let op_ref = op_ref.to_string();
    let existing_description = existing.description.clone();

    validate_operator_with_ref(&op_ref, with)?;

    let desc_edit = match description {
        DescriptionUpdate::Keep => crate::edit::StepDescriptionEdit::Keep,
        DescriptionUpdate::Set(_) => {
            let (block, flow) = desc_scalars
                .as_ref()
                .expect("validated description scalars present");
            crate::edit::StepDescriptionEdit::Set {
                block: block.as_str(),
                flow: flow.as_str(),
            }
        }
        DescriptionUpdate::Clear => crate::edit::StepDescriptionEdit::Clear,
    };
    let edits = crate::edit::step_operator_update_edits(&original, step_name, with, desc_edit)?;
    let preview = apply_edits(&original, &edits)?;

    let wanted_with = serde_yaml::to_value(with).ok();
    let expected_description = match description {
        DescriptionUpdate::Keep => existing_description.as_deref(),
        DescriptionUpdate::Set(d) => Some(d),
        DescriptionUpdate::Clear => None,
    };
    let reloaded = preview.manifest();
    // top level: this changes the entry where it is written, by its place in `steps:`.
    let entries = reloaded.top_level_steps();
    let faithful = entries.len() == steps_before
        && entries
            .iter()
            .find(|s| s.name == step_name)
            .is_some_and(|updated| {
                updated.op.as_deref() == Some(op_ref.as_str())
                    && updated.with == wanted_with
                    && updated.description.as_deref() == expected_description
            });
    if !faithful {
        return Err(Error::EditTarget {
            path: format!("steps[name={step_name}]"),
            detail: format!(
                "the step {step_name:?} does not update faithfully — spliced into the manifest it \
                 reads back as something other than itself"
            ),
        });
    }

    let spec = crate::history::edit_spec_with_history(dir, &edits, history)?;
    Ok(OperatorUpdated {
        operator: op_ref,
        spec,
    })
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
    /// The step's `stage:`, or `None` for a step with none (see
    /// [`RecordedStep::stage`]).
    pub(crate) stage: Option<&'a str>,
    /// The step's `group:`, or `None` for a step with none.
    pub(crate) group: Option<&'a str>,
    /// The step's `tags:`, or empty for a step with none.
    pub(crate) tags: &'a [String],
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
    /// The step's `stage:`, or `None` for a step with none (see
    /// [`RecordedStep::stage`]).
    pub(crate) stage: Option<&'a str>,
    /// The step's `group:`, or `None` for a step with none.
    pub(crate) group: Option<&'a str>,
    /// The step's `tags:`, or empty for a step with none.
    pub(crate) tags: &'a [String],
    /// The bytes of the model, written as given.
    pub(crate) contents: &'a str,
    /// DuckDB extensions declared on the step, or empty when none are needed.
    pub(crate) extensions: &'a [String],
    /// Top-level `secrets:` names declared on the step, or empty when none are needed.
    pub(crate) secrets: &'a [String],
    /// Declared connection written as `connection:` on the step, or `None` for
    /// a DuckDB SQL step.
    pub(crate) connection: Option<&'a str>,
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
        stage,
        group,
        tags,
    } = *request;
    if let Some((long_name, (on, reads, arguments))) = read_as_operation(sql)? {
        let operation = OperationRequest {
            long_name,
            on: Some(&on),
            reads: &reads,
            name,
            arguments: &arguments,
            description,
            stage,
            group,
            tags,
            secrets: &[],
            connection: None,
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
        stage,
        group,
        tags,
        contents: &contents,
        extensions: &[],
        secrets: &[],
        connection: None,
    };
    let (model, _) = crate::history::record_sql_step_with_history(dir, &step, history)?;
    Ok(SqlRecorded {
        model,
        operation: None,
    })
}

/// [`record_step`] for a model whose bytes are given: the same gates on the name,
/// description, extensions, and secrets, the same order of writes, and no marker line.
pub(crate) fn record_sql_step(dir: &Path, step: &SqlStep) -> Result<(PathBuf, ValidatedSpec)> {
    valid_step_name(step.name)?;
    if let Some(description) = step.description {
        valid_description(description)?;
    }
    valid_labels(step.stage, step.group, step.tags)?;
    if let Some(connection) = step.connection {
        database_ops::valid_connection_name(connection)?;
    }
    crate::manifest::validate_step_extensions(
        &format!("step '{}'", step.name),
        true,
        step.extensions,
    )?;
    crate::secrets::validate_sql_step_secret_names(&format!("step '{}'", step.name), step.secrets)?;
    let recorded = RecordedStep {
        name: step.name.to_string(),
        sql: String::new(),
        provenance: String::new(),
        description: step.description.map(str::to_string),
        extensions: step.extensions.to_vec(),
        stage: step.stage.map(str::to_string),
        group: step.group.map(str::to_string),
        tags: step.tags.to_vec(),
        connection: step.connection.map(str::to_string),
    };
    write_recorded(dir, &recorded, step.contents, step.secrets)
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
    /// Whether the model's bytes or the step's `extensions:` in `arcform.yaml`
    /// changed. `false` when neither changed, in which case nothing was written
    /// or recorded.
    pub(crate) changed: bool,
    /// `"check"` or `"measure"` when the step is a check or measure step, whose
    /// file holds one query written as typed; `None` for a `sql:` step.
    pub(crate) query_kind: Option<&'static str>,
}

/// Rewrite the model of the SQL step `step_name` of the Protocol at `dir` from
/// `sql`, in place: the step keeps its name, its place among the steps and the
/// file the manifest cites. When the rewritten SQL is recognised as a catalogue
/// operation, `step.extensions` in `arcform.yaml` is synced through
/// [`edit_spec_with_history`](crate::history::edit_spec_with_history) by
/// removing only extensions contributed by the previous generated operation and
/// adding the new operation's required extensions (preserving any user-declared
/// extensions the operation does not cover); for non-operation SQL
/// (`operation.is_none()`), `arcform.yaml` and any existing `step.extensions`
/// are left untouched.
///
/// `sql` is one statement or a whole script. What the file then holds is what
/// recording the same SQL would write:
///
/// - **One statement [`recognise`] reads as an operation** (optionally preceded
///   by leading `LOAD` lines matching what the previous recorded operation or
///   the newly recognised operation emits) is written as that operation's
///   generated model, its [`GENERATED_MARKER`] line and its
///   [`OPERATION_RECORD`] line first, so the step stays (or becomes) that
///   operation's step, [`read_step`] reads its new arguments back, and
///   `step.extensions` in `arcform.yaml` is synced for the operation's own
///   extensions.
/// - **Any other statement**, including an edit that takes a generated step past
///   what its operation covers, is written as the analyst's own SQL, with no
///   marker and no record, as [`sql_step_contents`] writes it: a `SELECT` behind
///   `CREATE OR REPLACE TABLE "<step>" AS`, anything else as typed, leaving
///   `step.extensions` untouched.
/// - **Any other script of several statements** (macros, variables, a
///   transaction, or a `LOAD`-led script whose `LOAD` lines do not match the
///   operation's own extensions) is written as typed, also as the analyst's own
///   SQL, leaving `step.extensions` untouched.
///
/// `sql` may be the model's text as it stands, edited: a leading
/// [`GENERATED_MARKER`] line, the [`OPERATION_RECORD`] line under it, and
/// leading `LOAD` lines matching the operation's extensions are read off, and
/// one statement that opens with the `CREATE OR REPLACE TABLE "<step>" AS` line
/// arc writes is read without it, so an editor can send back the whole file and
/// an unchanged file is written as the same bytes.
///
/// The SQL is parsed by the DuckDB library arc is linked with before anything is
/// written; nothing runs. The file is replaced atomically, and the text it held
/// is first kept in that file's own local history (no checkpoint, no write),
/// since the model being replaced may be an analyst's own text. A rewrite that
/// leaves the bytes as they are writes and records nothing.
///
/// A `check:` or `measure:` step's file is rewritten the same way, in place,
/// but as typed: it holds one query, which DuckDB (or a non-DuckDB dialect the
/// manifest declares) must parse as one, and no operation is read from it, no
/// table line added and `step.extensions` left as it is.
///
/// Refused, with the Protocol untouched: a Protocol arc cannot load; no step of
/// that name; a `command:` or `op:` step, which has no SQL file; a check or
/// measure that is not one query; a model path, or its folder, that leaves the
/// Protocol's folder by name or through a link; a model that resolves to a
/// spec or a version log, the Protocol's or a nested one's; a model that is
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
    rewrite_sql_with_catalogue(dir, step_name, sql, history, CATALOGUE)
}

fn rewrite_sql_with_catalogue(
    dir: &Path,
    step_name: &str,
    sql: &str,
    history: &crate::history::LocalHistory,
    catalogue: &[Operation],
) -> Result<SqlRewritten> {
    use crate::protocol_files::{
        ReplaceFault, replace_fault, replace_file, replace_file_with_history, stays_inside_by_name,
    };

    let manifest = Manifest::load(dir)?;
    refuse_inside_a_block(&manifest, step_name)?;
    // top level: this changes the entry where it is written, by its place in `steps:`.
    let entries = manifest.top_level_steps();
    let Some(step) = entries.iter().find(|s| s.name == step_name) else {
        let names: Vec<&str> = entries.iter().map(|s| s.name.as_str()).collect();
        return Err(refused(format!(
            "no step named `{step_name}`; the protocol's steps are {}",
            names.join(", ")
        )));
    };
    let Some(sql_rel) = step.sql_file() else {
        return Err(refused(format!(
            "step `{step_name}` has no SQL file to rewrite; only a `sql:`, `check:` or \
             `measure:` step's file is rewritten in place"
        )));
    };
    let query_kind = if step.sql.is_some() {
        None
    } else if step.is_check() {
        Some("check")
    } else if step.is_measure() {
        Some("measure")
    } else {
        None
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
    match replace_fault(dir, &sql_abs) {
        None => {}
        Some(ReplaceFault::Outside) => return Err(outside()),
        Some(ReplaceFault::Protected(own)) => {
            return Err(refused(format!(
                "step `{step_name}` cites {sql_rel}, which is a Protocol's {own}; arc does not \
                 write SQL over a spec or a version log"
            )));
        }
    }
    // Only a regular file is read: a FIFO or a device could block the read forever.
    if std::fs::metadata(&sql_abs).is_ok_and(|m| !m.is_file()) {
        return Err(refused(format!(
            "step `{step_name}` cites {sql_rel}, which is not a regular file; arc rewrites \
             only a file"
        )));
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
            operation: if query_kind.is_some() {
                None
            } else {
                recorded_operation_with_catalogue(&current, catalogue)
            },
            changed: false,
            query_kind,
        });
    }
    // A check or measure file holds one query, as typed: no operation is read
    // from it, no table header is added, and `step.extensions` is left alone.
    if let Some(what) = query_kind {
        if let Some(why) = crate::protocol_files::not_a_check_in_dir(dir, sql) {
            let why = why
                .replacen("the check", &format!("the {what}"), 1)
                .replacen("a check file", &format!("a {what} file"), 1);
            return Err(refused(format!(
                "step `{step_name}` is a {what}: {why}, so arc does not write it"
            )));
        }
        replace_file_with_history(dir, &sql_abs, sql, history)?;
        return Ok(SqlRewritten {
            model: PathBuf::from(sql_rel),
            operation: None,
            changed: true,
            query_kind,
        });
    }
    let (contents, operation, new_extensions) =
        rewritten_contents_with_catalogue(dir, step_name, sql, catalogue)?;
    let sql_changed = contents != current;

    // Sync `step.extensions` in arcform.yaml only when rewritten SQL matches a
    // catalogue operation: remove only extensions contributed by the previous
    // generated operation and add the new operation's required extensions,
    // preserving any user-declared extensions the operation does not cover.
    // Non-operation SQL (`operation.is_none()`) leaves `step.extensions` intact.
    let manifest_edits = if operation.is_some() {
        let prev_op_exts = recorded_operation_extensions(&current, step_name, catalogue);
        let mut synced_extensions: Vec<String> = step
            .extensions
            .iter()
            .filter(|ext| !prev_op_exts.contains(ext))
            .cloned()
            .collect();
        for ext in new_extensions {
            if !synced_extensions.contains(&ext) {
                synced_extensions.push(ext);
            }
        }
        if step.extensions != synced_extensions {
            let manifest_path = dir.join(MANIFEST_FILENAME);
            let manifest_text =
                std::fs::read_to_string(&manifest_path).map_err(|e| Error::FileRead {
                    path: manifest_path,
                    source: e,
                })?;
            let edits =
                crate::edit::step_extensions_edits(&manifest_text, step_name, &synced_extensions)?;
            if !edits.is_empty() {
                // Gate the manifest edit in memory before writing the SQL file.
                apply_edits(&manifest_text, &edits)?;
            }
            edits
        } else {
            Vec::new()
        }
    } else {
        Vec::new()
    };

    if sql_changed {
        replace_file_with_history(dir, &sql_abs, &contents, history)?;
    }
    let extensions_changed = !manifest_edits.is_empty();
    if extensions_changed
        && let Err(e) = crate::history::edit_spec_with_history(dir, &manifest_edits, history)
    {
        // Restore the SQL file if the manifest write failed so the step's
        // model and `step.extensions` stay consistent.
        if sql_changed {
            let _ = replace_file(dir, &sql_abs, current.as_bytes());
        }
        return Err(e);
    }
    Ok(SqlRewritten {
        model: PathBuf::from(sql_rel),
        operation,
        changed: sql_changed || extensions_changed,
        query_kind,
    })
}

/// The bytes [`rewrite_sql`] writes for the step `name` from `sql`, the
/// operation they were written as, and the operation's required extensions
/// (empty when `operation` is `None`), refused as that describes.
fn rewritten_contents_with_catalogue(
    dir: &Path,
    name: &str,
    sql: &str,
    catalogue: &[Operation],
) -> Result<(String, AsOperation, Vec<String>)> {
    let header_exts = recorded_operation_extensions(sql, name, catalogue);
    let raw_body = without_generated_header(sql);
    let body = query_of_step_table(name, raw_body).unwrap_or(raw_body);
    let statement_count = duckdb_statement_count(body);
    if statement_count == 0 {
        return Err(refused(
            "DuckDB cannot parse the SQL, or it holds no statement, so arc does not write it"
                .to_string(),
        ));
    }

    // Check for a recognised catalogue operation: either `body` is one statement,
    // or `raw_body` opens with leading `LOAD <ext> [FROM <repo>];` statements
    // that match what the previous recorded operation or the newly recognised
    // operation emits, followed by one statement. Any other leading `LOAD`
    // belongs to the analyst's own script and is preserved verbatim.
    let (stripped_loads, candidate) = if statement_count == 1 {
        (Vec::new(), Some(body))
    } else {
        let (loads, rest) = split_leading_loads(raw_body);
        let stripped = query_of_step_table(name, rest).unwrap_or(rest);
        let candidate =
            (!loads.is_empty() && duckdb_statement_count(stripped) == 1).then_some(stripped);
        (loads, candidate)
    };
    if let Some(candidate) = candidate
        && let Some((long_name, (on, reads, arguments))) =
            read_as_operation_with_catalogue(candidate, catalogue)?
    {
        let op = catalogue
            .iter()
            .find(|op| op.long_name == long_name)
            .ok_or_else(|| not_held(long_name))?;
        let built = op.model(Some(&on), &reads, name, &arguments)?;
        let loads_match = stripped_loads.is_empty()
            || loads_match_extensions(&stripped_loads, &built.extensions)
            || (!header_exts.is_empty() && loads_match_extensions(&stripped_loads, &header_exts));
        if loads_match {
            for table in built.reads.tables() {
                made_by_a_step_before(dir, table, Some(name))?;
            }
            return Ok((
                built.contents,
                Some((long_name, Some(on))),
                built.extensions,
            ));
        }
    }

    Ok((sql_step_contents(name, body)?, None, Vec::new()))
}

/// Split leading single-line `LOAD <ident>;` or `LOAD <ident> FROM <ident>;`
/// statements from `sql` (as [`load_extensions_sql`] emits at the top of an
/// extension-backed generated model), returning the normalised statements and
/// the remaining slice. Used only to probe whether an edited model still
/// matches a catalogue operation; when the peeled `LOAD`s do not match what
/// the previous or new operation emits, the caller keeps the unstripped SQL
/// verbatim.
fn split_leading_loads(mut sql: &str) -> (Vec<String>, &str) {
    let mut loads = Vec::new();
    loop {
        let trimmed = sql.trim_start_matches([' ', '\t', '\r', '\n']);
        let Some((line, rest)) = trimmed.split_once('\n') else {
            break;
        };
        if let Some(normalised) = normalise_simple_load_line(line) {
            loads.push(normalised);
            sql = rest;
        } else {
            break;
        }
    }
    (loads, sql)
}

fn normalise_simple_load_line(line: &str) -> Option<String> {
    let stmt = line.trim().strip_suffix(';')?;
    let tokens: Vec<&str> = stmt.split_whitespace().collect();
    let is_ident = |s: &str| {
        let mut bytes = s.bytes();
        bytes
            .next()
            .is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
            && bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_')
    };
    match tokens.as_slice() {
        [load, ext] if load.eq_ignore_ascii_case("LOAD") && is_ident(ext) => {
            Some(format!("LOAD {};", ext.to_ascii_lowercase()))
        }
        [load, ext, from, repo]
            if load.eq_ignore_ascii_case("LOAD")
                && is_ident(ext)
                && from.eq_ignore_ascii_case("FROM")
                && is_ident(repo) =>
        {
            Some(format!(
                "LOAD {} FROM {};",
                ext.to_ascii_lowercase(),
                repo.to_ascii_lowercase()
            ))
        }
        _ => None,
    }
}

fn loads_match_extensions(stripped_loads: &[String], extensions: &[String]) -> bool {
    let refs: Vec<&str> = extensions.iter().map(String::as_str).collect();
    let mut actual = stripped_loads.to_vec();
    actual.sort();
    let mut expected: Vec<String> = load_extensions_sql(&refs)
        .lines()
        .filter_map(normalise_simple_load_line)
        .collect();
    expected.sort();
    actual == expected
}

/// The operation a model's [`OPERATION_RECORD`] line names, when it is one
/// `catalogue` holds, with the table under its `on`; `None` for a model with no
/// such line.
fn recorded_operation_with_catalogue(model: &str, catalogue: &[Operation]) -> AsOperation {
    if !sql_is_generated(model) {
        return None;
    }
    let line = model.lines().nth(1)?.strip_prefix(OPERATION_RECORD)?;
    let record: serde_json::Value = serde_json::from_str(line.trim()).ok()?;
    let long_name = record.get("operation")?.as_str()?;
    let op = catalogue.iter().find(|op| op.long_name == long_name)?;
    let on = record
        .get("on")
        .and_then(|on| on.as_str())
        .map(str::to_string);
    Some((op.long_name, on))
}

/// The required extensions of the operation recorded in `model`'s header
/// (`-- generated:` + `-- operation:`), or empty when `model` carries no such
/// valid record or its operation declares no extensions.
fn recorded_operation_extensions(
    model: &str,
    step_name: &str,
    catalogue: &[Operation],
) -> Vec<String> {
    if !sql_is_generated(model) {
        return Vec::new();
    }
    let Some(line) = model
        .lines()
        .nth(1)
        .and_then(|line| line.strip_prefix(OPERATION_RECORD))
    else {
        return Vec::new();
    };
    let Ok(serde_json::Value::Object(record)) = serde_json::from_str(line.trim()) else {
        return Vec::new();
    };
    let Some(long_name) = record.get("operation").and_then(|v| v.as_str()) else {
        return Vec::new();
    };
    let Some(op) = catalogue.iter().find(|op| op.long_name == long_name) else {
        return Vec::new();
    };
    let empty = serde_json::Map::new();
    let reads = match record.get("reads") {
        Some(serde_json::Value::Object(obj)) => obj,
        None => &empty,
        Some(_) => return Vec::new(),
    };
    let arguments = match record.get("arguments") {
        Some(serde_json::Value::Object(obj)) => obj,
        None => &empty,
        Some(_) => return Vec::new(),
    };
    let on = match record.get("on") {
        None => None,
        Some(serde_json::Value::String(s)) => Some(s.as_str()),
        Some(_) => return Vec::new(),
    };
    op.model(on, reads, step_name, arguments)
        .map(|built| built.extensions)
        .unwrap_or_default()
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

/// The number of SQL statements DuckDB parses in `sql`, or `0` when DuckDB
/// cannot parse it (a parse error, or a string DuckDB's C API cannot take
/// because it holds a NUL). It asks DuckDB's own parser through the `duckdb`
/// crate arc already links, on a fresh in-memory database that binds and runs
/// nothing: `duckdb_extract_statements` splits a query into statements, and this
/// reads only the count it returns. No extracted statement is prepared, bound or
/// executed, so a condition carrying `DROP TABLE orders` after a `;` is counted,
/// never run, by this check. A parse error and a statement count share one
/// return, `usize`: [`one_statement`](arguments::one_statement) admits only a `1` and refuses both a `0`
/// and a count above one, with a distinct message for each, so the two need not
/// be told apart by the type.
pub(crate) fn duckdb_statement_count(sql: &str) -> usize {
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

/// Refuses when an existing step of the Protocol already produces a table named
/// `table`, so a re-runnable `rename_table` cannot overwrite another step's
/// table via `DROP TABLE IF EXISTS`.
fn not_made_by_any_step(dir: &Path, table: &str) -> Result<()> {
    not_made_by_any_step_except(dir, table, None)
}

fn not_made_by_any_step_other_than(dir: &Path, table: &str, except: &str) -> Result<()> {
    not_made_by_any_step_except(dir, table, Some(except))
}

fn not_made_by_any_step_except(dir: &Path, table: &str, except: Option<&str>) -> Result<()> {
    let manifest = Manifest::load(dir)?;
    let graph = crate::asset::AssetGraph::build(&manifest, dir);
    let wanted = table.to_lowercase();
    if let Some((step, _)) = graph.steps.iter().find(|(name, assets)| {
        Some(name.as_str()) != except
            && assets.produces.contains(&wanted)
            && assets.declared_kind.get(&wanted) == Some(&crate::asset_kind::AssetKind::Table)
    }) {
        return Err(refused(format!(
            "the step `{step}` already makes a table called `{table}`; rename to a name no \
             existing step produces"
        )));
    }
    Ok(())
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
        .in_run_order()
        .into_iter()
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
mod tests;
