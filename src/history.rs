//! Local history for `arcform.yaml` and the files beside it: the middle tier
//! between editor undo and version control, and the checkpoint a machine edit
//! takes before it lands.
//!
//! # The three tiers
//!
//! A hand-authored document accumulates three kinds of history, and mature
//! editors keep them strictly apart. **Undo** lives in memory, scoped to a
//! session, gone when it ends. **Local history** — this module — keeps its
//! snapshots on disk *outside* the project, written automatically at save
//! boundaries, debounced and bounded, and names each version in one line of a
//! log inside the project's folder. **Version control** is explicit, human-triggered,
//! in-project and shared. The only automatic promotion between tiers is the
//! first: a state crosses from undo into local history when it is saved.
//! **Nothing is ever promoted to version control automatically** — this
//! module never runs git, never stages, never commits, never even looks for
//! a repository. A protocol that has never seen git gets the same safety net
//! as one that lives in it, and rolling a spec back requires no repository
//! and no account of any kind.
//!
//! # Machine edits want a checkpoint, not a save entry
//!
//! When a person saves, the state worth keeping is the one they just made.
//! When a *machine* rewrites the spec — a tool acting on an interaction, an
//! agent acting on an instruction — the state worth keeping is the one about
//! to be **replaced**. The two records therefore differ in kind and in
//! timing: a [`HistoryKind::Save`] entry is the after-image recorded at a
//! save boundary, and a [`HistoryKind::Checkpoint`] entry is the before-image
//! recorded as part of a machine write, before the first byte changes on
//! disk. The checkpointed roads — [`edit_spec_with_history`] and
//! [`record_step_with_history`] — treat the snapshot as load-bearing:
//! **no checkpoint, no write.** That ordering is what makes accepting a
//! machine's edit safe: whatever it replaces is already recoverable.
//!
//! The bare roads ([`edit_spec`](crate::edit::edit_spec),
//! [`record_step`](crate::record::record_step)) remain history-free for
//! callers that bring their own net; a tool surface should prefer the
//! checkpointed roads.
//!
//! # A text never written to its file
//!
//! A save and a checkpoint each record a text that was on disk: the one just
//! written, or the one about to be replaced. A caller can also hold a text
//! that never reached its file — an editor's buffer that was never saved —
//! and that text has nowhere on disk to be recovered from. A
//! [`HistoryKind::Unsaved`] entry records it, through
//! [`LocalHistory::record_unsaved_for_file`], keyed to the file it was meant
//! for. Recording it writes nothing to that file and does not create it
//! when it does not exist: the store keeps the text, the folder's log names
//! the entry, and the file stays as it was.
//! Restoring the entry writes the text to the file, with every restore's
//! discipline. Why the caller holds such a text is the caller's affair.
//!
//! # Where the store lives
//!
//! The snapshots live at `$ARCFORM_HISTORY_DIR` when set, else
//! `~/.arcform/history` — never inside the protocol directory. Both mature
//! precedents for this tier put them in user data, and the reasons hold here:
//! the snapshots stay out of `git status`, out of diffs, out of archives, out
//! of anything shared. Recording an entry writes nothing of a snapshot in the
//! protocol directory; it appends one line to the folder's log, which the
//! next section describes.
//!
//! Inside the root, each file gets a directory keyed by a hash of its
//! canonical path, holding a `spec-path` file (the path in the clear, for a
//! human inspecting the store, and for a folder that moves to find its
//! snapshots by) and one snapshot file per entry, named
//! `<millis>-<seq>-<kind>.<way>.yaml` — or `<millis>-<seq>-<kind>.yaml` for an
//! entry that names no way, which is every entry an arc before ways wrote.
//! The entry's id is the name up to its first `.` either way. Entries are
//! whole snapshots, not deltas: a spec is small, and a restore that needs no
//! reconstruction is a restore that cannot compound errors.
//!
//! **The snapshot is the spec file, and only the spec file.** A protocol's
//! generated SQL under `models/` is not snapshotted here, and that is a
//! recorded non-goal rather than a missing feature: a generated model is a
//! derivative of the manifest step that names it, machine-authored under the
//! marker that licenses its regeneration (see
//! [`amend_step_sql`](crate::record::amend_step_sql)), so the manifest — the
//! authored artifact — is what the net keeps. Versioning the whole working
//! tree is the third tier's job, not this one's. The one road that writes a
//! model a person may have authored, `arc sql rewrite` and its `arc mcp` tool
//! (see `rewrite_sql` in [`record`](crate::record)), keeps the text it
//! replaces in that model's own history, through the calls on a file below.
//!
//! # The version history in the protocol's folder
//!
//! Every entry the store records — a save, a checkpoint or an unsaved text,
//! of the spec or of a file beside it — appends one line to [`VERSIONS_FILENAME`],
//! the Protocol's version history (called its log in the rest of this module; a
//! run's log is another thing, the record under `build/.arcform/runs/`),
//! in the protocol's folder: the directory that holds the spec, or for a file
//! not named `arcform.yaml` the nearest directory at or above it that holds
//! one. One folder has one log, and each line names the file it is about. The
//! log is the provenance that travels with the folder, through git, a drive
//! or an archive; the snapshots are the safety net that stays on the machine,
//! and a folder that moves finds them again through its log.
//!
//! A line is one JSON object, so a person reads it and any JSON reader parses
//! it, the log as a whole being newline-delimited JSON:
//!
//! ```text
//! {"at":"2026-10-03T07:15:02.123Z","protocol":"orders","file":"arcform.yaml","kind":"save","author":"Ana Rivera","interface":"terminal","version":"1791011702123-000-save","step":"big_orders","change":"added"}
//! ```
//!
//! — `at`, the time the version was recorded (RFC 3339, UTC, to the
//! millisecond); `protocol`, the `name:` of the folder's `arcform.yaml` when
//! the line was written, left out when it has none, so a line read on its own
//! still says which Protocol it is about; `file`, the file's path inside the folder, with `/` between
//! its parts; `kind`, `save`, `checkpoint` or `unsaved`; `author`, who made the
//! version, the name the handle carries ([`LocalHistory::authored_by`], found by
//! [`HistoryAuthor::resolve`]), left out for a handle that names none; `interface`, the way
//! arc was reached, left out for a handle that names none; `version`, the id
//! `arc history list` prints; and the steps the version touched, as `step`
//! with `change` (`added`, `removed` or `changed`) when it touched one, or as
//! `steps`, a list of objects each holding a `step` and its `change`, when it
//! touched several. A line holds no contents of any file, so its length does
//! not grow with the file's. `docs/ARCHITECTURE.md` names the same keys.
//!
//! The steps come from two places. A verb that adds a step names it: the line
//! of [`record_step_with_history`]'s save says `added`. A plain save —
//! [`LocalHistory::record_save`], [`LocalHistory::record_save_unmerged`] and
//! their `_for_file` twins, which take the whole text and are told nothing — is
//! compared with the state
//! the store held before it, the newest entry whatever its kind, and the line
//! names each step the text added, removed or changed. The comparison reads
//! both texts as YAML and matches steps by `name`: a step is changed when what
//! it parses to differs, so a comment or the order of its keys is no change; a
//! renamed step is one removed and one added; and the steps are named in the
//! order they stand in the saved text, those removed after them. It is made
//! for the spec alone. A line names the file and no step when the file is not
//! `arcform.yaml`, when the store held no state to compare with, when either
//! text does not read as a sequence of steps with
//! one name each, and when no step differs — a key at the manifest's top, a
//! comment, the order of the steps. A checkpoint, an unsaved text and the save
//! after an edit name no step this way, and the comparison names no more than
//! the step: what changed inside it is in the snapshots.
//!
//! A line is appended in one write, so a reader never sees half of one, and
//! a log whose last line lacks its newline gains one first. The line is a
//! courtesy, as the save after a checkpointed write is: a folder arc cannot
//! write to, or a file in no protocol's folder, gets no line, and the version
//! is recorded all the same. A version the store does not record — a state
//! identical to the newest entry — gets no line either. A checkpoint a write
//! takes gets its line when that write lands, ahead of the save's: a write
//! refused after its checkpoint leaves the folder as it was, and the
//! checkpoint in the store alone. A line outlives its
//! snapshot: pruning and the save debounce remove snapshots, never lines.
//!
//! # A folder renamed, moved or copied
//!
//! The snapshots are keyed to the file's path, so a folder renamed, moved or
//! copied resolves to a key that holds nothing, while the log it carries names
//! versions another key holds. Every call that reads or records a file's
//! history finds them again through the log first. Each version the folder's
//! log names for the file that is newer than the newest entry the file's own
//! key holds is copied under that key from another key of the store that
//! holds a version with that id for a file of the same name inside its folder:
//! `arcform.yaml` for the spec, `charts/a.yaml` for a chart file there. Then
//! the key is held to the bound. `arc history list` in a renamed folder prints
//! what it printed before, and the first save there is compared with the state
//! the folder had.
//!
//! A version is found by its id and never by its contents, so a Protocol
//! whose log names no id this store holds takes nothing, however alike its
//! files are: a fresh one, or a clone from another machine, whose snapshots
//! stayed there. Where several keys hold an id, it is read from the one that
//! holds the most of the versions the log names, which is the key the folder
//! came from rather than another file recorded in the same millisecond.
//!
//! The copy leaves the old key as it was. A copied folder and its original
//! list the same versions when the copy is made, and diverge from the first
//! version either records after it, because the log of each names only its
//! own. A folder moved back to a path it held before takes the versions it
//! recorded while away, which are newer than any the old key holds. A version
//! older than the newest its key holds is not taken again, so a snapshot the
//! bound pruned or the save debounce folded away stays gone though the log
//! still names it. The copy is a courtesy, as the log's line is: a snapshot
//! that cannot be read stops it, the key keeps the older versions it copied,
//! and the next call takes up from there.
//!
//! # The way arc was reached
//!
//! Every entry records, beside its kind and its time, the way arc was reached
//! when it was written — a [`HistoryWay`]: [`HistoryWay::TERMINAL`] for a
//! version the `arc` command line writes, [`HistoryWay::MCP`] for one a tool
//! of `arc mcp` writes, or a word a library caller names for itself with
//! [`HistoryWay::new`]. The way is the store handle's, set once where a
//! process opens the store ([`LocalHistory::reached_by`]), so a checkpoint
//! and the save after it, and the checkpoint a restore takes, carry the way
//! of the call that wrote them. An entry written by a handle that names no
//! way — and every entry an arc before ways wrote — has none, and says so.
//!
//! The way is kept in the store and in the folder's log, and never in the
//! spec or a step's file: those hold the same bytes whichever way wrote them,
//! because a way written into a step's file would be a changed step that runs
//! again. In the store it is kept in the entry's file name, so the snapshot
//! and its way land in one atomic write and no reader sees one without the
//! other.
//!
//! # A file's own history
//!
//! The calls above take a protocol directory and keep the history of the
//! `arcform.yaml` inside it. A file a tool writes beside the spec — a chart
//! file under `charts/`, say — keeps a history of its own through the twin
//! calls that take a file: [`LocalHistory::record_save_for_file`],
//! [`LocalHistory::record_save_unmerged_for_file`],
//! [`LocalHistory::record_checkpoint_for_file`],
//! [`LocalHistory::entries_for_file`], [`LocalHistory::read_for_file`] and
//! [`LocalHistory::restore_for_file`]. Each file is keyed by its own
//! canonical path, so two files in one directory never list, restore or prune
//! each other's entries. The
//! spec's key is the same either way: the calls that take a file, given a
//! directory's `arcform.yaml`, read and write the history the calls that take
//! the directory recorded. [`LocalHistory::record_unsaved_for_file`] is a call
//! on a file with no twin that takes a directory; given a directory's
//! `arcform.yaml`, it records into that spec's history.
//!
//! # Retention policy
//!
//! - At most [`HISTORY_MAX_ENTRIES`] entries per file; the oldest are pruned
//!   first, and one file's entries never count against another's.
//! - A save recorded through [`LocalHistory::record_save`] within
//!   [`HISTORY_MERGE_WINDOW`] of the newest entry — when that entry is
//!   itself a save — **merges into it**: the newer state replaces the older
//!   entry, so rapid saves debounce to one entry rather than flooding the
//!   bound. The merge is for bursts from the *same source*: checkpoints
//!   never merge, and the checkpointed roads record their after-images with
//!   the merge disabled — a machine edit must never fold away the state it
//!   just promised was recoverable. An unsaved entry never merges either way:
//!   it is not replaced by a save after it, and it does not replace a save
//!   before it. [`LocalHistory::record_save_unmerged`] and
//!   [`LocalHistory::record_save_unmerged_for_file`] record a save of kind
//!   `Save` with the merge off, for a caller that wants each save kept as an
//!   entry of its own inside the window.
//! - A state identical to the newest entry is not recorded again, whatever
//!   its kind.
//!
//! The same policy is printed by `arc history list`, so it lives where a
//! user managing entries will actually meet it.

use std::borrow::Cow;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use sha2::{Digest, Sha256};

use crate::author::HistoryAuthor;
use crate::edit::{SpecEdit, ValidatedSpec, apply_edits, write_atomic};
use crate::error::{Error, Result};
use crate::manifest::MANIFEST_FILENAME;
use crate::record::RecordedStep;

/// The most entries kept per file; recording past the bound prunes that
/// file's oldest. Fifty matches the established local-history precedent and holds a
/// few weeks of real editing.
pub const HISTORY_MAX_ENTRIES: usize = 50;

/// Saves arriving within this window of the newest save merge into it —
/// the debounce that keeps a burst of rapid saves from flooding the bound.
pub const HISTORY_MERGE_WINDOW: Duration = Duration::from_secs(10);

/// The version history a protocol's folder holds beside `arcform.yaml`: one
/// JSON line per version the store records of a file in that folder, as the
/// module docs describe. It is named for what it holds and not for the tool,
/// with the Protocol's own name on each line rather than in the file's name, so
/// renaming the Protocol leaves the file where it is. Its name does not end in
/// `.log`, which the ignore lists of many projects name, so `git add` does not
/// pass over it.
pub const VERSIONS_FILENAME: &str = "protocol-versions.jsonl";

/// The name the version history had before it was [`VERSIONS_FILENAME`]. A
/// folder holding only this file still has its versions read from it, and the
/// next version recorded in the folder renames it.
pub(crate) const OLD_VERSIONS_FILENAME: &str = "arcform-log.txt";

/// The version history of the protocol folder `folder` as the place a reader
/// names: the file under its name, or under its old name when only that is there to
/// read. A symbolic link under either name is no log, as [`read_versions_text`] has it.
pub(crate) fn versions_file(folder: &Path) -> PathBuf {
    let current = folder.join(VERSIONS_FILENAME);
    let old = folder.join(OLD_VERSIONS_FILENAME);
    let passed_over =
        std::fs::symlink_metadata(&current).map_or(true, |m| m.file_type().is_symlink());
    if passed_over && is_plain_file(&old) {
        old
    } else {
        current
    }
}

/// Whether a regular file stands at `path` itself, not at the end of a link there.
fn is_plain_file(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|m| m.is_file())
}

/// Whether both paths lead to one place, whether or not a file is there yet: a link
/// to a file not yet written is that file once something writes it. Names that differ
/// only in case count as one, as [`crate::subflow::same_place`] has it.
pub(crate) fn same_file(a: &Path, b: &Path) -> bool {
    use crate::subflow::{follow, same_place};

    let ends = follow(a).end.zip(follow(b).end);
    ends.is_some_and(|(a, b)| same_place(&a, &b))
}

/// The lines of the version history of `folder`: those of the file under its name,
/// then those of a file under its old name that the first does not hold, since an
/// older arc in another clone may have written the old name again after a merge
/// brought the new one. `Ok(None)` when the folder holds neither; an error names
/// the file that could not be read.
pub(crate) fn read_versions_text(
    folder: &Path,
) -> std::result::Result<Option<String>, (PathBuf, std::io::Error)> {
    let read = |name: &str| {
        let path = folder.join(name);
        // Only a regular file in the folder is read. A symbolic link could reach
        // outside it and is passed over, as the writer passes it over; anything
        // else (a folder, a FIFO or a device, which could block or never end) is
        // named as unreadable. The file is opened without following a link and
        // without blocking, and the opened handle is what is checked and read.
        let mut options = std::fs::OpenOptions::new();
        options.read(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
        }
        let mut file = match options.open(&path) {
            Ok(file) => file,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            #[cfg(unix)]
            Err(e) if e.raw_os_error() == Some(libc::ELOOP) => return Ok(None),
            Err(e) => return Err((path, e)),
        };
        match file.metadata() {
            Ok(meta) if meta.is_file() => {}
            Ok(_) => return Err((path, std::io::Error::other("not a regular file"))),
            Err(e) => return Err((path, e)),
        }
        let mut text = String::new();
        match std::io::Read::read_to_string(&mut file, &mut text) {
            Ok(_) => Ok(Some(text)),
            Err(e) => Err((path, e)),
        }
    };
    Ok(
        match (read(VERSIONS_FILENAME)?, read(OLD_VERSIONS_FILENAME)?) {
            (None, None) => None,
            (Some(text), None) | (None, Some(text)) => Some(text),
            (Some(current), Some(old)) => {
                let mut seen: std::collections::HashSet<&str> = current.lines().collect();
                let mut added = String::new();
                for line in old.lines().filter(|line| !line.is_empty()) {
                    if seen.insert(line) {
                        added.push_str(line);
                        added.push('\n');
                    }
                }
                let mut text = current.clone();
                if !added.is_empty() && !text.is_empty() && !text.ends_with('\n') {
                    text.push('\n');
                }
                text.push_str(&added);
                Some(text)
            }
        },
    )
}

/// Give the version history of `folder` its name, when the folder holds it only
/// under its old one: git sees the rename in the next commit, and a folder with a
/// `.gitattributes` file gains the merge rule for the new name after the rule for
/// the old one, which is left as it was; a folder with none is given none here, as
/// it had none before. A folder holding both names keeps both, gaining the rule
/// the same way: an older arc
/// in another clone may still append to the old file, and removing it here would
/// meet that append as a modify/delete conflict no merge rule resolves, while
/// [`read_versions_text`] reads both. Anything at the new name, a dangling link
/// included, keeps its place. An old file `arcform.yaml` links to is the spec, not a
/// log, and one with a second hard link may be another file's text: each keeps its name.
fn rename_old_versions_file(folder: &Path) -> std::io::Result<()> {
    let current = folder.join(VERSIONS_FILENAME);
    let old = folder.join(OLD_VERSIONS_FILENAME);
    let spec = folder.join(MANIFEST_FILENAME);
    if !is_plain_file(&old) || same_file(&spec, &old) || same_file(&spec, &current) {
        return Ok(());
    }
    #[cfg(unix)]
    if std::os::unix::fs::MetadataExt::nlink(&std::fs::symlink_metadata(&old)?) > 1 {
        return Ok(());
    }
    let absent = std::fs::symlink_metadata(&current)
        .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound);
    if absent {
        // A rename that fails costs the rename alone: a reader reads both names.
        let _ = std::fs::rename(old, current);
    }
    let attributes = folder.join(crate::edit::ATTRIBUTES_FILENAME);
    if std::fs::symlink_metadata(attributes).is_ok_and(|m| m.is_file()) {
        // The line is the version's; a rule that cannot be added leaves the merge
        // as git would make it without one.
        let _ = crate::edit::write_merge_rule(folder);
    }
    Ok(())
}

/// Names the way a caller that runs `arc` as a child process reached it, so the
/// versions the command line writes carry that word instead of `terminal`. Unset
/// or empty, the command line names itself; set to one of arc's own words, or to a
/// word [`HistoryWay::new`] refuses, the command is refused.
pub const HISTORY_WAY_ENV: &str = "ARCFORM_HISTORY_WAY";

/// Overrides the store root; without it the root is `~/.arcform/history`.
const HISTORY_DIR_ENV: &str = "ARCFORM_HISTORY_DIR";

/// The file inside each per-spec directory naming the spec it snapshots.
const SPEC_PATH_FILE: &str = "spec-path";

/// The longest word a way may be. A way is a word, not a path or a sentence,
/// and it is part of every entry's file name.
const WAY_MAX_LEN: usize = 32;

// ------------------------------------------------------------------ the values

/// What an entry records: the after-image of a save, the before-image a
/// machine edit checkpoints, or a text that was never written to its file.
/// The kinds are related by presentation — one timeline, distinguishable
/// entries — never by different stores.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HistoryKind {
    /// The state as it was saved — recorded *after* the save boundary.
    Save,
    /// The state a machine edit was about to replace — recorded *before*
    /// the write landed.
    Checkpoint,
    /// A text that was never written to its file — recorded in the store
    /// alone, with the file left as it was.
    Unsaved,
}

impl HistoryKind {
    /// The word this kind is written as on a version history line and in a
    /// snapshot file name (`"save"`, `"checkpoint"`, or `"unsaved"`).
    pub fn tag(self) -> &'static str {
        match self {
            HistoryKind::Save => "save",
            HistoryKind::Checkpoint => "checkpoint",
            HistoryKind::Unsaved => "unsaved",
        }
    }

    /// The kind a version history line's `kind` word names, or `None` for a
    /// word arc does not write.
    pub fn from_tag(tag: &str) -> Option<Self> {
        match tag {
            "save" => Some(HistoryKind::Save),
            "checkpoint" => Some(HistoryKind::Checkpoint),
            "unsaved" => Some(HistoryKind::Unsaved),
            _ => None,
        }
    }
}

/// What a version did to the protocol's steps, as its line in the folder's
/// log names it.
#[derive(Debug, Clone)]
enum StepNote<'a> {
    /// Nothing that recorded the version named a step: a checkpoint, an edit,
    /// an unsaved text, a file that is not the spec, or a save that changed
    /// no step.
    Unnamed,
    /// A verb that adds a step recorded the version, adding the step of this
    /// name.
    Added(&'a str),
    /// A plain save: [`LocalHistory::record_keyed`] names the steps by
    /// comparing the saved text with the state the store held before it, and
    /// turns this into [`StepNote::Steps`] or [`StepNote::Unnamed`].
    Compare,
    /// The steps a comparison found the save to have added, removed or
    /// changed, never empty.
    Steps(Vec<StepChange>),
}

/// What a save did to one step of the spec.
#[derive(Debug, Clone, PartialEq, Eq)]
struct StepChange {
    step: String,
    change: Change,
}

/// What happened to a step between two states of the spec. A step that was
/// renamed reads as one removed and one added, because nothing in the text
/// says the two are the same step.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Change {
    Added,
    Removed,
    Changed,
}

impl Change {
    fn word(self) -> &'static str {
        match self {
            Change::Added => "added",
            Change::Removed => "removed",
            Change::Changed => "changed",
        }
    }
}

/// A checkpoint's line in the folder's log, held until the write the
/// checkpoint was taken for has landed.
pub(crate) struct HeldLine {
    /// The spec the checkpoint is of, whose folder's log takes the line.
    spec_path: PathBuf,
    entry: HistoryEntry,
    /// The author the handle that took the checkpoint named.
    author: Option<HistoryAuthor>,
}

impl HeldLine {
    /// Append the line, now that the write has landed. Best-effort, as every
    /// line is.
    pub(crate) fn land(self) {
        let _ = append_log_line(
            &self.spec_path,
            &self.entry,
            self.author.as_ref(),
            StepNote::Unnamed,
        );
    }
}

/// The way arc was reached when an entry was written: [`TERMINAL`] for the
/// `arc` command line, [`MCP`] for `arc mcp`, or a caller's own word named
/// with [`new`] — `app`, say. A store handle carries one
/// ([`LocalHistory::reached_by`]) and every entry it records carries it too.
///
/// A way is one word of ASCII letters, digits, `-` and `_`, at most 32 of
/// them; anything else cannot be constructed, so it cannot reach the store.
/// Plain data, like the other history values.
///
/// [`TERMINAL`]: HistoryWay::TERMINAL
/// [`MCP`]: HistoryWay::MCP
/// [`new`]: HistoryWay::new
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistoryWay(Cow<'static, str>);

impl HistoryWay {
    /// The `arc` command line: every version a verb of `arc` writes.
    pub const TERMINAL: HistoryWay = HistoryWay(Cow::Borrowed("terminal"));

    /// `arc mcp`: every version one of its tools writes.
    pub const MCP: HistoryWay = HistoryWay(Cow::Borrowed("mcp"));

    /// A caller's own way, named by `word`. Refused with
    /// [`Error::HistoryWay`] when `word` is empty, longer than 32 characters,
    /// or holds a character other than an ASCII letter, a digit, `-` or `_`;
    /// and when it spells one of arc's own ways in any case, so an entry a
    /// caller records cannot read as arc's own unless the caller passes
    /// [`TERMINAL`](Self::TERMINAL) or [`MCP`](Self::MCP) to mean it.
    pub fn new(word: &str) -> Result<Self> {
        let refuse = |detail: String| Error::HistoryWay {
            way: word.to_string(),
            detail,
        };
        if let Some(fault) = word_fault(word) {
            return Err(refuse(fault));
        }
        for (own, name) in [(Self::TERMINAL, "TERMINAL"), (Self::MCP, "MCP")] {
            if own.as_str().eq_ignore_ascii_case(word) {
                return Err(refuse(format!(
                    "`{}` is arc's own way; pass `HistoryWay::{name}` to mean it",
                    own.as_str()
                )));
            }
        }
        Ok(HistoryWay(Cow::Owned(word.to_string())))
    }

    /// The way as the word `arc history list` prints.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// A way read back from an entry's file name: any word a way may be, arc's
    /// own included.
    fn stored(word: &str) -> Option<Self> {
        word_fault(word)
            .is_none()
            .then(|| HistoryWay(Cow::Owned(word.to_string())))
    }
}

/// Why `word` cannot be a way, or `None` when it can.
fn word_fault(word: &str) -> Option<String> {
    if word.is_empty() {
        return Some("a way is one word, and this is empty".to_string());
    }
    if let Some(c) = word
        .chars()
        .find(|c| !c.is_ascii_alphanumeric() && *c != '-' && *c != '_')
    {
        return Some(format!("{c:?} is not an ASCII letter, a digit, `-` or `_`"));
    }
    if word.len() > WAY_MAX_LEN {
        return Some(format!("a way is at most {WAY_MAX_LEN} characters"));
    }
    None
}

/// One recorded state of a spec. Plain data: the id addresses the entry in
/// [`LocalHistory::read`] and [`LocalHistory::restore`], and begins the
/// snapshot's file name for anyone inspecting the store directly.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistoryEntry {
    /// `<millis>-<seq>-<kind>` — sortable, and stable once recorded.
    pub id: String,
    /// Save entry, machine-edit checkpoint, or a text never written to its
    /// file.
    pub kind: HistoryKind,
    /// The way arc was reached when the entry was written, or `None` for an
    /// entry written by a handle that named none — which is every entry an
    /// arc before ways wrote.
    pub way: Option<HistoryWay>,
    /// When the entry was recorded.
    pub at: SystemTime,
    /// The snapshot's size in bytes.
    pub bytes: u64,
}

/// A handle on the local-history store: a root directory and nothing else.
/// [`LocalHistory::open_default`] resolves the conventional root; a tool
/// embedding the store (or a test) can put it anywhere with
/// [`LocalHistory::at_root`].
#[derive(Debug, Clone)]
pub struct LocalHistory {
    root: PathBuf,
    way: Option<HistoryWay>,
    author: Option<HistoryAuthor>,
}

impl LocalHistory {
    /// The store at the conventional root: `$ARCFORM_HISTORY_DIR` when set,
    /// else `~/.arcform/history`. Refused with [`Error::HistoryRootMissing`]
    /// when neither resolves — the message names the env var, because that is
    /// the remedy.
    pub fn open_default() -> Result<Self> {
        resolve_root(std::env::var_os(HISTORY_DIR_ENV), dirs::home_dir()).map(Self::at_root)
    }

    /// The store rooted at `root`, created lazily on first record. The handle
    /// names no way until [`reached_by`](Self::reached_by) gives it one.
    pub fn at_root(root: impl Into<PathBuf>) -> Self {
        LocalHistory {
            root: root.into(),
            way: None,
            author: None,
        }
    }

    /// This store, recording every entry it writes from here on as reached by
    /// `way` — a save, a checkpoint, the checkpoint a restore takes, and both
    /// entries of a checkpointed road. Set once where a process opens the
    /// store: the way is how arc was reached, not what the call does.
    pub fn reached_by(self, way: HistoryWay) -> Self {
        LocalHistory {
            way: Some(way),
            ..self
        }
    }

    /// This store, naming `author` on the line in the folder's log of every
    /// version it records from here on, beside the way. Set once where a process
    /// opens the store, from [`HistoryAuthor::resolve`]: the author is who made
    /// the change, as the way is the door it came through. A handle that names no
    /// author writes lines that name none.
    ///
    /// The author is kept on the line and not in the store's snapshot names,
    /// which hold the way: an entry read back from the store names no author.
    pub fn authored_by(self, author: HistoryAuthor) -> Self {
        LocalHistory {
            author: Some(author),
            ..self
        }
    }

    /// Where this store keeps its entries.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Record `text` as a save entry for the spec in `dir` — the automatic
    /// promotion from undo to local history at the save boundary, and the
    /// only automatic promotion there is.
    ///
    /// Debounced and deduplicated per the module policy: returns
    /// `Ok(Some(entry))` for a recorded (or merged) entry, `Ok(None)` when
    /// the state was already the newest entry and nothing needed recording.
    ///
    /// The folder's log names the version's steps: each one `text` added,
    /// removed or changed since the newest entry before this call, as the
    /// module docs describe.
    pub fn record_save(&self, dir: &Path, text: &str) -> Result<Option<HistoryEntry>> {
        self.record_noted(
            dir,
            text,
            HistoryKind::Save,
            SystemTime::now(),
            true,
            Some(StepNote::Compare),
        )
    }

    /// Record `text` as a save entry for the spec in `dir` with the merge
    /// off: [`record_save`](Self::record_save) in every respect but one, the
    /// debounce. A second save recorded within [`HISTORY_MERGE_WINDOW`] of
    /// the newest save is an entry of its own rather than the newer state
    /// replacing the older entry, so two saves a person made seconds apart
    /// list as two saves, in order.
    ///
    /// The kind is `Save`, not `Checkpoint`: a caller that wants every save
    /// kept as an entry no longer has to record a checkpoint, which lists as
    /// the state before a machine write. Only an exact duplicate of the
    /// newest entry is skipped (`Ok(None)`), as for `record_save`, and the
    /// entry counts toward the bound and gains its line in the folder's log,
    /// naming the steps by comparison, as a save's does.
    pub fn record_save_unmerged(&self, dir: &Path, text: &str) -> Result<Option<HistoryEntry>> {
        self.record_noted(
            dir,
            text,
            HistoryKind::Save,
            SystemTime::now(),
            false,
            Some(StepNote::Compare),
        )
    }

    /// Record `text` — the bytes a machine edit is about to replace — as a
    /// checkpoint entry for the spec in `dir`. Distinct in kind from a save
    /// entry, never merged; only an exact duplicate of the newest entry is
    /// skipped (`Ok(None)`).
    pub fn record_checkpoint(&self, dir: &Path, text: &str) -> Result<Option<HistoryEntry>> {
        self.record(dir, text, HistoryKind::Checkpoint, SystemTime::now(), false)
    }

    /// Every entry recorded for the spec in `dir`, oldest first. A spec with
    /// no history yet has an empty list, not an error.
    pub fn entries(&self, dir: &Path) -> Result<Vec<HistoryEntry>> {
        let (key_dir, _) = self.key_dir(dir)?;
        entries_in(&key_dir)
    }

    /// The exact bytes entry `id` recorded for the spec in `dir`.
    pub fn read(&self, dir: &Path, id: &str) -> Result<String> {
        let (key_dir, _) = self.key_dir(dir)?;
        read_entry(&key_dir, id)
    }

    /// Roll the spec in `dir` back to the state entry `id` recorded, and
    /// return that state's bytes.
    ///
    /// A restore is itself a machine-initiated write, so it follows the same
    /// discipline: the state being replaced is checkpointed **first** — no
    /// checkpoint, no write — which makes every rollback itself reversible.
    /// The recorded bytes then land through the same atomic write as every
    /// other spec write.
    ///
    /// Recovery is byte-faithful and deliberately **not** gated through the
    /// loader: a safety net must be able to reach every state it recorded,
    /// including one that no longer loads. A surface offering restore should
    /// tell the user when the restored state does not load — `arc history
    /// restore` does.
    pub fn restore(&self, dir: &Path, id: &str) -> Result<String> {
        self.restore_keyed(self.key_dir(dir)?, &dir.join(MANIFEST_FILENAME), id)
    }

    // ------------------------------------------------------ the calls on a file

    /// [`record_save`](Self::record_save) for the file at `file` — a chart
    /// file beside a Protocol's spec, say. The file's history is its own:
    /// another file in the same directory, the Protocol's spec included,
    /// neither sees these entries nor shares the bound.
    ///
    /// The file is keyed by its canonical path, which is the key the calls
    /// that take a directory give `<dir>/arcform.yaml`: this call given a
    /// Protocol's `arcform.yaml` reads and writes that Protocol's history.
    /// The file need not exist — a deleted file's history stays readable and
    /// restorable — but its directory must, and a path naming a directory, or
    /// naming no file at all, is refused.
    pub fn record_save_for_file(&self, file: &Path, text: &str) -> Result<Option<HistoryEntry>> {
        self.record_keyed(
            self.file_key(file)?,
            text,
            HistoryKind::Save,
            SystemTime::now(),
            true,
            Some(StepNote::Compare),
        )
    }

    /// [`record_save_unmerged`](Self::record_save_unmerged) for the file at
    /// `file`, keyed as [`record_save_for_file`](Self::record_save_for_file)
    /// describes: a save with the merge off, in that file's history alone.
    pub fn record_save_unmerged_for_file(
        &self,
        file: &Path,
        text: &str,
    ) -> Result<Option<HistoryEntry>> {
        self.record_keyed(
            self.file_key(file)?,
            text,
            HistoryKind::Save,
            SystemTime::now(),
            false,
            Some(StepNote::Compare),
        )
    }

    /// [`record_checkpoint`](Self::record_checkpoint) for the file at
    /// `file`, keyed as [`record_save_for_file`](Self::record_save_for_file)
    /// describes.
    pub fn record_checkpoint_for_file(
        &self,
        file: &Path,
        text: &str,
    ) -> Result<Option<HistoryEntry>> {
        self.record_keyed(
            self.file_key(file)?,
            text,
            HistoryKind::Checkpoint,
            SystemTime::now(),
            false,
            Some(StepNote::Unnamed),
        )
    }

    /// Record `text`, a text that was never written to the file at `file`,
    /// as an unsaved entry in that file's history, keyed as
    /// [`record_save_for_file`](Self::record_save_for_file) describes.
    ///
    /// The store is written, and the folder's log gains the entry's line: the
    /// file keeps its bytes, and a file that does not exist is not created.
    /// The entry is never merged — a save
    /// recorded moments later is an entry of its own, and so is this one
    /// after a save — and it counts toward the file's bound like any other.
    /// Only an exact duplicate of the newest entry is skipped (`Ok(None)`).
    /// [`restore_for_file`](Self::restore_for_file) given its id writes the
    /// text to the file.
    pub fn record_unsaved_for_file(&self, file: &Path, text: &str) -> Result<Option<HistoryEntry>> {
        self.record_keyed(
            self.file_key(file)?,
            text,
            HistoryKind::Unsaved,
            SystemTime::now(),
            false,
            Some(StepNote::Unnamed),
        )
    }

    /// Every entry recorded for the file at `file`, oldest first — that
    /// file's entries and no other's.
    pub fn entries_for_file(&self, file: &Path) -> Result<Vec<HistoryEntry>> {
        let (key_dir, _) = self.file_key(file)?;
        entries_in(&key_dir)
    }

    /// The exact bytes entry `id` recorded for the file at `file`.
    pub fn read_for_file(&self, file: &Path, id: &str) -> Result<String> {
        let (key_dir, _) = self.file_key(file)?;
        read_entry(&key_dir, id)
    }

    /// Roll the file at `file` back to the state entry `id` recorded, with
    /// [`restore`](Self::restore)'s discipline: the text being replaced is
    /// checkpointed in this file's history first, then the recorded bytes land
    /// atomically at `file`.
    pub fn restore_for_file(&self, file: &Path, id: &str) -> Result<String> {
        self.restore_keyed(self.file_key(file)?, file, id)
    }

    // ---------------------------------------------------------------- internals

    /// The restore both kinds of call share: read entry `id` under `key`,
    /// checkpoint what `target` holds now under the same key — no checkpoint,
    /// no write — and write the entry's bytes to `target`.
    fn restore_keyed(&self, key: (PathBuf, PathBuf), target: &Path, id: &str) -> Result<String> {
        let text = read_entry(&key.0, id)?;
        let mut held = None;
        if target.exists() {
            let current = std::fs::read_to_string(target).map_err(|e| Error::FileRead {
                path: target.to_path_buf(),
                source: e,
            })?;
            held = self.checkpoint_held_keyed(key, &current)?;
        }
        write_atomic(target, text.as_bytes())?;
        // The checkpoint's line lands with the write it was taken for.
        if let Some(held) = held {
            held.land();
        }
        Ok(text)
    }

    /// Record one entry for the spec in `dir`. `now` is a parameter so the
    /// debounce window and ordering rules are testable without a clock;
    /// `merge` engages the save debounce, which the save-boundary entry
    /// points ask for through [`record_noted`](Self::record_noted) — see the
    /// retention-policy discussion in the module docs. The folder's log names
    /// no step for a version recorded here; the save-boundary entry points ask
    /// `record_noted` for a comparison.
    fn record(
        &self,
        dir: &Path,
        text: &str,
        kind: HistoryKind,
        now: SystemTime,
        merge: bool,
    ) -> Result<Option<HistoryEntry>> {
        self.record_noted(dir, text, kind, now, merge, Some(StepNote::Unnamed))
    }

    /// [`record`](Self::record), with `line` as what the folder's log says the
    /// version did to the steps, or `None` to hold the line for the caller.
    fn record_noted(
        &self,
        dir: &Path,
        text: &str,
        kind: HistoryKind,
        now: SystemTime,
        merge: bool,
        line: Option<StepNote>,
    ) -> Result<Option<HistoryEntry>> {
        self.record_keyed(self.key_dir(dir)?, text, kind, now, merge, line)
    }

    /// [`checkpoint_held`](Self::checkpoint_held) for the file at `file`, keyed
    /// as [`record_save_for_file`](Self::record_save_for_file) describes.
    pub(crate) fn checkpoint_held_for_file(
        &self,
        file: &Path,
        text: &str,
    ) -> Result<Option<HeldLine>> {
        self.checkpoint_held_keyed(self.file_key(file)?, text)
    }

    /// A checkpoint of `text` under `key`, its line held for the caller.
    fn checkpoint_held_keyed(
        &self,
        key: (PathBuf, PathBuf),
        text: &str,
    ) -> Result<Option<HeldLine>> {
        let spec_path = key.1.clone();
        let entry = self.record_keyed(
            key,
            text,
            HistoryKind::Checkpoint,
            SystemTime::now(),
            false,
            None,
        )?;
        Ok(entry.map(|entry| HeldLine {
            spec_path,
            entry,
            author: self.author.clone(),
        }))
    }

    /// Record `text` as a checkpoint for the spec in `dir`, as
    /// [`record_checkpoint`](Self::record_checkpoint) does, and hold its line
    /// in the folder's log: the checkpoint is taken before a write, and its
    /// line lands with the write, through [`HeldLine::land`]. A write refused
    /// after the checkpoint leaves the folder as it was, and the checkpoint in
    /// the store alone.
    fn checkpoint_held(&self, dir: &Path, text: &str) -> Result<Option<HeldLine>> {
        let entry = self.record_noted(
            dir,
            text,
            HistoryKind::Checkpoint,
            SystemTime::now(),
            false,
            None,
        )?;
        Ok(entry.map(|entry| HeldLine {
            spec_path: dir.join(MANIFEST_FILENAME),
            entry,
            author: self.author.clone(),
        }))
    }

    /// Record one entry under `key`, the pair [`key_for`](Self::key_for)
    /// returns.
    fn record_keyed(
        &self,
        (key_dir, spec_path): (PathBuf, PathBuf),
        text: &str,
        kind: HistoryKind,
        now: SystemTime,
        merge: bool,
        line: Option<StepNote>,
    ) -> Result<Option<HistoryEntry>> {
        std::fs::create_dir_all(&key_dir)?;

        // Name the spec in the clear for anyone inspecting the store.
        let marker = key_dir.join(SPEC_PATH_FILE);
        if !marker.exists() {
            write_atomic(&marker, format!("{}\n", spec_path.display()).as_bytes())?;
        }

        let existing = entries_in(&key_dir)?;
        let newest = existing.last();

        // The state the store held before this one: the newest entry's bytes,
        // which the line's comparison reads too.
        let before = match newest {
            Some(newest) => Some(read_at(&key_dir, newest)?),
            None => None,
        };

        // The newest entry already records exactly this state: nothing new
        // to keep, whatever the kind and whatever the way.
        if before.as_deref() == Some(text) {
            return Ok(None);
        }

        // The debounce: a save hard on the heels of the newest save merges
        // into it — the newer state replaces the older entry. Checkpoints and
        // unsaved entries never merge, and a save never merges across an
        // intervening one (the newest entry would not be a save).
        let merge_into = newest
            .filter(|n| {
                merge
                    && kind == HistoryKind::Save
                    && n.kind == HistoryKind::Save
                    && now
                        .duration_since(n.at)
                        .is_ok_and(|gap| gap <= HISTORY_MERGE_WINDOW)
            })
            .cloned();

        let now_millis = now
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64;
        let (millis, seq) = next_stamp(newest, now_millis);
        let entry = HistoryEntry {
            id: entry_id(millis, seq, kind),
            kind,
            way: self.way.clone(),
            at: UNIX_EPOCH + Duration::from_millis(millis),
            bytes: text.len() as u64,
        };

        // Write the new entry before removing anything, so no moment holds
        // fewer recorded states than before. A merged save keeps the way of
        // the state that replaced the one it merged into.
        write_atomic(&entry_path(&key_dir, &entry), text.as_bytes())?;
        if let Some(old) = merge_into {
            let _ = std::fs::remove_file(entry_path(&key_dir, &old));
        }
        prune(&key_dir)?;

        // The folder's log names the version once it is recorded, unless the
        // caller holds the line for a write still to land. A courtesy: a line
        // arc cannot write refuses nothing the store has kept.
        if let Some(note) = line {
            let note = match note {
                StepNote::Compare => name_steps(&spec_path, before.as_deref(), text),
                other => other,
            };
            let _ = append_log_line(&spec_path, &entry, self.author.as_ref(), note);
        }

        Ok(Some(entry))
    }

    /// The key of the spec in `dir`: its `arcform.yaml` under the canonical
    /// directory, holding what [`adopted`](Self::adopted) finds for it.
    fn key_dir(&self, dir: &Path) -> Result<(PathBuf, PathBuf)> {
        let canonical = dir.canonicalize().map_err(|e| Error::FileRead {
            path: dir.to_path_buf(),
            source: e,
        })?;
        Ok(self.adopted(self.key_for(canonical.join(MANIFEST_FILENAME))))
    }

    /// The key of the file at `file`: its name under its canonical directory,
    /// holding what [`adopted`](Self::adopted) finds for it.
    /// The directory is canonicalised and the name is not, so the key is the
    /// one [`key_dir`](Self::key_dir) gives the file's directory when the
    /// name is `arcform.yaml`, whether or not the file exists or is a link.
    fn file_key(&self, file: &Path) -> Result<(PathBuf, PathBuf)> {
        Ok(self.adopted(self.key_for(canonical_file_path(file)?)))
    }

    /// `key`, a pair [`key_for`](Self::key_for) returns, once it holds the
    /// snapshots of the versions its folder's log names that another key of
    /// this store holds: how a renamed, moved or copied folder finds its
    /// history again, as the module docs describe. Every call that reads or
    /// records a file's history resolves its key here first, so a folder's
    /// first save after a move compares with the state it had before it.
    fn adopted(&self, key: (PathBuf, PathBuf)) -> (PathBuf, PathBuf) {
        // A courtesy, as the log's line is: a snapshot that cannot be read or
        // copied leaves the file's history as it was, and refuses nothing.
        let _ = self.adopt(&key.0, &key.1);
        key
    }

    /// Copy under `key_dir`, the key of the file at `file`, each version the
    /// folder's log names for that file that is newer than the newest entry
    /// `key_dir` holds and that another key holds for a file of the same name
    /// inside its folder, oldest first, then hold `key_dir` to the bound. A
    /// version is found by its id alone, never by its contents. Where several
    /// keys hold an id, the key holding the most of the versions the log names
    /// is read, which is the key the folder came from rather than another
    /// file recorded in the same millisecond.
    ///
    /// A version no key holds is passed over: one recorded on another machine,
    /// or one every key has pruned. A snapshot that cannot be read or written
    /// stops the copy, and `key_dir` keeps the versions copied before it, all
    /// older than the rest, so the next call takes up from there.
    fn adopt(&self, key_dir: &Path, file: &Path) -> Result<()> {
        let Some((folder, name)) = log_place(file) else {
            return Ok(());
        };
        let newest = entries_in(key_dir)?
            .last()
            .and_then(|entry| parse_id(&entry.id));
        let wanted: Vec<String> = logged_versions(folder, &name)
            .into_iter()
            .filter(|(stamp, _)| newest.is_none_or(|(millis, seq, _)| *stamp > (millis, seq)))
            .map(|(_, id)| id)
            .collect();
        if wanted.is_empty() {
            return Ok(());
        }

        let holders = self.holders(&name, &wanted);
        let found: Vec<(&PathBuf, &HistoryEntry)> = wanted
            .iter()
            .filter_map(|id| {
                holders.iter().find_map(|(holder, entries)| {
                    entries
                        .iter()
                        .find(|entry| entry.id == *id)
                        .map(|entry| (holder, entry))
                })
            })
            .collect();
        if found.is_empty() {
            return Ok(());
        }

        std::fs::create_dir_all(key_dir)?;
        let marker = format!("{}\n", file.display());
        write_atomic(&key_dir.join(SPEC_PATH_FILE), marker.as_bytes())?;
        for (holder, entry) in found {
            let text = read_at(holder, entry)?;
            write_atomic(&entry_path(key_dir, entry), text.as_bytes())?;
        }
        prune(key_dir)
    }

    /// Every key of this store whose `spec-path` names a file called `name`
    /// inside its folder, with the entries it holds: the key holding the most
    /// of `wanted` first, and keys holding as many in the order of their
    /// names. A key whose `spec-path` or entries cannot be read is not one.
    fn holders(&self, name: &str, wanted: &[String]) -> Vec<(PathBuf, Vec<HistoryEntry>)> {
        let Ok(listing) = std::fs::read_dir(&self.root) else {
            return Vec::new();
        };
        let mut keys: Vec<PathBuf> = listing.flatten().map(|entry| entry.path()).collect();
        keys.sort();
        let mut holders = Vec::new();
        for key in keys {
            let Ok(path) = std::fs::read_to_string(key.join(SPEC_PATH_FILE)) else {
                continue;
            };
            let path = path.strip_suffix('\n').unwrap_or(&path);
            if !Path::new(path).ends_with(name) {
                continue;
            }
            if let Ok(entries) = entries_in(&key) {
                holders.push((key, entries));
            }
        }
        holders.sort_by_key(|(_, entries)| {
            std::cmp::Reverse(entries.iter().filter(|e| wanted.contains(&e.id)).count())
        });
        holders
    }

    /// The per-file directory for `spec_path`, a canonical file path: the
    /// store root plus a hash of that path. Hashing makes the key
    /// filesystem-safe for any path; `spec-path` inside the directory keeps
    /// it human-legible. Returns the directory and `spec_path`.
    fn key_for(&self, spec_path: PathBuf) -> (PathBuf, PathBuf) {
        let digest = Sha256::digest(spec_path.as_os_str().as_encoded_bytes());
        let mut key = String::with_capacity(16);
        for byte in &digest[..8] {
            key.push_str(&format!("{byte:02x}"));
        }
        (self.root.join(key), spec_path)
    }
}

// ------------------------------------------------------- the checkpointed roads

/// The whole spec write path with the middle history tier engaged: apply
/// `edits` to `<dir>/arcform.yaml`, gate the result through the loader,
/// checkpoint the bytes being replaced, write atomically, and record the
/// after-image as a save entry. Both entries carry `history`'s way.
///
/// The order is the contract. A refusal — an edit that does not apply, or a
/// result that will not load — happens **before** anything is written *or
/// recorded*: the file and the history are both untouched. Once the write is
/// committed to, the checkpoint of the original bytes is load-bearing: if it
/// cannot be recorded, the write is refused and the spec on disk stays
/// byte-identical. The trailing save entry is a courtesy, not a guarantee —
/// its state is also the file now on disk, so a failure to record it loses
/// nothing and is deliberately not surfaced.
pub fn edit_spec_with_history(
    dir: &Path,
    edits: &[SpecEdit],
    history: &LocalHistory,
) -> Result<ValidatedSpec> {
    let path = dir.join(MANIFEST_FILENAME);
    if !path.exists() {
        return Err(Error::ManifestNotFound);
    }
    let original = std::fs::read_to_string(&path).map_err(|e| Error::FileRead {
        path: path.clone(),
        source: e,
    })?;
    let validated = apply_edits(&original, edits)?;
    let held = history.checkpoint_held(dir, &original)?;
    validated.write_to(dir)?;
    if let Some(held) = held {
        held.land();
    }
    // Merge disabled: when the checkpoint deduplicated against a save entry
    // recorded moments ago, a merging save here would replace that entry —
    // folding away the state this write just promised was recoverable.
    let _ = history.record(
        dir,
        validated.text(),
        HistoryKind::Save,
        SystemTime::now(),
        false,
    );
    Ok(validated)
}

/// [`record_step`](crate::record::record_step) with the middle history tier
/// engaged: the manifest as it stands is checkpointed **before** the
/// promotion writes anything — no checkpoint, no write — and the promoted
/// manifest is recorded as a save entry afterwards (best-effort, exactly as
/// in [`edit_spec_with_history`]). Both entries carry `history`'s way.
///
/// A promotion the record path refuses leaves the protocol untouched as
/// ever; the checkpoint of the untouched state may remain, which is
/// harmless — it records bytes that are still on disk, and a repeat attempt
/// will not record them twice.
pub fn record_step_with_history(
    dir: &Path,
    step: &RecordedStep,
    history: &LocalHistory,
) -> Result<(PathBuf, ValidatedSpec)> {
    record_with_history(dir, history, &step.name, || {
        crate::record::record_step(dir, step)
    })
}

/// [`record_step_with_history`] for [`record_sql_step`](crate::record::record_sql_step):
/// the same checkpoint before the write and the same save after it, for a step
/// whose model's bytes are given.
pub(crate) fn record_sql_step_with_history(
    dir: &Path,
    step: &crate::record::SqlStep,
    history: &LocalHistory,
) -> Result<(PathBuf, ValidatedSpec)> {
    record_with_history(dir, history, step.name, || {
        crate::record::record_sql_step(dir, step)
    })
}

/// [`record_step_with_history`] for a step already spliced and gated in memory
/// (see [`record_operator`](crate::record::record_operator)): the same checkpoint
/// before the write and the same save after it, around writing `validated`.
pub(crate) fn record_validated_step_with_history(
    dir: &Path,
    name: &str,
    validated: ValidatedSpec,
    history: &LocalHistory,
) -> Result<ValidatedSpec> {
    let (_, validated) = record_with_history(dir, history, name, || {
        validated.write_to(dir)?;
        Ok((PathBuf::new(), validated))
    })?;
    Ok(validated)
}

/// The checkpoint, the promotion `record` makes and the save, in that order, as
/// [`record_step_with_history`] describes them. The save's line in the
/// folder's log names `name` as the step added.
fn record_with_history(
    dir: &Path,
    history: &LocalHistory,
    name: &str,
    record: impl FnOnce() -> Result<(PathBuf, ValidatedSpec)>,
) -> Result<(PathBuf, ValidatedSpec)> {
    let path = dir.join(MANIFEST_FILENAME);
    if !path.exists() {
        return Err(Error::ManifestNotFound);
    }
    let original = std::fs::read_to_string(&path).map_err(|e| Error::FileRead {
        path: path.clone(),
        source: e,
    })?;
    let held = history.checkpoint_held(dir, &original)?;
    let (sql_rel, validated) = record()?;
    if let Some(held) = held {
        held.land();
    }
    // Merge disabled for the same reason as in `edit_spec_with_history`.
    let _ = history.record_noted(
        dir,
        validated.text(),
        HistoryKind::Save,
        SystemTime::now(),
        false,
        Some(StepNote::Added(name)),
    );
    Ok((sql_rel, validated))
}

// ------------------------------------------------------------------ internals

/// The retention policy in one line, for the surfaces that print it beside
/// the entries it governs. It is the snapshots' policy: the folder's log, which
/// [`log_place_line`] places, is neither pruned nor kept outside the protocol.
/// It says where the snapshots are, what they are keyed to, and that a folder
/// that moves finds them again through its log.
pub(crate) fn policy_line(root: &Path) -> String {
    format!(
        "policy: keeps the last {HISTORY_MAX_ENTRIES} snapshots per file (oldest pruned first); \
         saves within {}s of the newest save merge into it; the snapshots are stored outside \
         the protocol at {}, keyed to the protocol's path and found again through its log when \
         the folder is renamed, moved or copied, and never promoted to git",
        HISTORY_MERGE_WINDOW.as_secs(),
        root.display()
    )
}

/// Where the log naming the versions of `file` is, in one line, for the
/// surfaces that print the policy: the log of `file`'s protocol folder, or the
/// words that say `file` is in no protocol's folder and gets no line.
pub(crate) fn log_place_line(file: &Path) -> String {
    let dir = match file.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    };
    let dir = dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf());
    let folder = file
        .file_name()
        .and_then(|name| protocol_folder(&dir.join(name)).map(Path::to_path_buf));
    match folder {
        Some(folder) => {
            let log = versions_file(&folder);
            format!(
                "versions: one line per version, naming its file and no contents, at {}{} — inside \
                 the protocol, so it goes with the folder and `git add` stages it",
                log.display(),
                if is_plain_file(&log) {
                    ""
                } else {
                    " (no line written yet)"
                }
            )
        }
        None => format!(
            "versions: none — no folder at or above {} holds {MANIFEST_FILENAME}, so no line \
             names its versions",
            dir.display()
        ),
    }
}

/// The folder whose log names the versions of `file`, a path under a canonical
/// directory: the file's own directory when it is named `arcform.yaml`, else the
/// nearest directory at or above it that holds an `arcform.yaml`. `None` for a
/// file in no protocol's folder.
fn protocol_folder(file: &Path) -> Option<&Path> {
    let dir = file.parent()?;
    if file.file_name() == Some(std::ffi::OsStr::new(MANIFEST_FILENAME)) {
        return Some(dir);
    }
    dir.ancestors()
        .find(|dir| dir.join(MANIFEST_FILENAME).is_file())
}

/// The steps a save of the file at `spec_path` added, removed or changed,
/// found by comparing `after`, the text saved, with `before`, the state the
/// store held before it, as the note the save's line carries.
///
/// Only the spec has steps, so a file with any other name is [`StepNote::Unnamed`],
/// as is a save with no earlier state to compare with, a text on either side
/// that does not read as a spec's steps, and a save that changed none: a key at
/// the manifest's top, a comment, the order the steps stand in. The line then
/// names the file, which every line does, and no step.
fn name_steps(spec_path: &Path, before: Option<&str>, after: &str) -> StepNote<'static> {
    let is_spec = spec_path.file_name() == Some(std::ffi::OsStr::new(MANIFEST_FILENAME));
    let (true, Some(before)) = (is_spec, before) else {
        return StepNote::Unnamed;
    };
    let (Some(before), Some(after)) = (steps_of(before), steps_of(after)) else {
        return StepNote::Unnamed;
    };
    let mut found = Vec::new();
    for (name, step) in &after {
        let change = match before.iter().find(|(earlier, _)| earlier == name) {
            None => Change::Added,
            Some((_, earlier)) if earlier != step => Change::Changed,
            Some(_) => continue,
        };
        found.push(StepChange {
            step: name.clone(),
            change,
        });
    }
    for (name, _) in &before {
        if !after.iter().any(|(kept, _)| kept == name) {
            found.push(StepChange {
                step: name.clone(),
                change: Change::Removed,
            });
        }
    }
    if found.is_empty() {
        StepNote::Unnamed
    } else {
        StepNote::Steps(found)
    }
}

/// The steps of the spec in `text`, each with its name, in the order they stand
/// there. The text is read as YAML and not through the loader, which refuses a
/// spec for much besides its steps, and a state the store recorded may be one
/// the loader refuses. `None` when `text` is not a mapping, when its `steps` is
/// not a sequence of mappings each with a text `name`, or when two steps share
/// a name, since a step cannot then be told from its namesake. A spec with no
/// `steps` has none, and a step compares as the value it parses to, so a comment
/// or the order of its keys is no change.
///
/// A step inside a block is named `block/step`, and the block itself compares without
/// its steps, so a change to one step inside names that step and not the block.
fn steps_of(text: &str) -> Option<Vec<(String, serde_yaml::Value)>> {
    let spec = match serde_yaml::from_str::<serde_yaml::Value>(text) {
        Ok(serde_yaml::Value::Mapping(spec)) => spec,
        _ => return None,
    };
    let steps = match spec.get("steps") {
        None | Some(serde_yaml::Value::Null) => return Some(Vec::new()),
        Some(serde_yaml::Value::Sequence(steps)) => steps,
        Some(_) => return None,
    };
    let mut named: Vec<(String, serde_yaml::Value)> = Vec::new();
    let mut add = |name: String, step: serde_yaml::Value| {
        if named.iter().any(|(earlier, _)| *earlier == name) {
            return None;
        }
        named.push((name, step));
        Some(())
    };
    for step in steps {
        let name = step.get("name")?.as_str()?.to_string();
        let Some(serde_yaml::Value::Sequence(inner)) = step.get("steps") else {
            add(name, step.clone())?;
            continue;
        };
        let mut block = step.clone();
        if let Some(block) = block.as_mapping_mut() {
            block.remove("steps");
        }
        for step in inner {
            let inner_name = step.get("name")?.as_str()?;
            add(format!("{name}/{inner_name}"), step.clone())?;
        }
        add(name, block)?;
    }
    Some(named)
}

/// Append the line naming `entry`, a version of the file at `file`, to the log
/// of `file`'s protocol folder, creating the log when there is none. The line
/// lands in one write, so no reader sees half of it; a log whose last byte is
/// not a newline gets one in the same write, ahead of the line. A file in no
/// protocol's folder gets no line.
fn append_log_line(
    file: &Path,
    entry: &HistoryEntry,
    author: Option<&HistoryAuthor>,
    note: StepNote,
) -> std::io::Result<()> {
    use std::io::{Read, Seek, SeekFrom, Write};

    let Some((folder, name)) = log_place(file) else {
        return Ok(());
    };
    // A rename that fails costs the rename, not the line: a reader reads both names.
    let _ = rename_old_versions_file(folder);

    // A log that is a symbolic link could carry the line out of the folder:
    // the open refuses to follow one, so it gets no line (the caller passes
    // over the error), as a folder that is no protocol's gets none.
    let log_path = folder.join(VERSIONS_FILENAME);
    // A spec that links to the log is the same file: a line would land in the spec.
    if same_file(&folder.join(MANIFEST_FILENAME), &log_path) {
        return Ok(());
    }
    let mut options = std::fs::OpenOptions::new();
    options.read(true).append(true).create(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW);
    }
    let mut log = options.open(&log_path)?;
    // A log hard-linked to another file (the spec, say) would carry the line
    // into that file too: it gets no line, as a linked log gets none.
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let meta = log.metadata()?;
        if !meta.is_file() || meta.nlink() > 1 {
            return Ok(());
        }
    }
    let mut bytes = Vec::new();
    if log.metadata()?.len() > 0 {
        let mut last = [0u8; 1];
        log.seek(SeekFrom::End(-1))?;
        log.read_exact(&mut last)?;
        if last[0] != b'\n' {
            bytes.push(b'\n');
        }
    }
    bytes
        .extend_from_slice(log_line(&protocol_name(folder), &name, entry, author, note).as_bytes());
    log.write_all(&bytes)
}

/// The `name:` of the Protocol in `folder`, read from its `arcform.yaml` as YAML
/// and not through the loader, which refuses a spec for much besides its name, so
/// a version of a spec the loader refuses still names its Protocol. `None` when the
/// file cannot be read or holds no text `name`.
fn protocol_name(folder: &Path) -> Option<String> {
    let text = std::fs::read_to_string(folder.join(MANIFEST_FILENAME)).ok()?;
    let spec: serde_yaml::Value = serde_yaml::from_str(&text).ok()?;
    let name = spec.get("name")?.as_str()?.trim();
    (!name.is_empty()).then(|| name.to_string())
}

/// Where a Protocol's version history names a file's versions, and the name
/// each line in it gives that file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VersionPlace {
    /// The canonical Protocol folder whose version history names the file:
    /// the file's own directory when it is named `arcform.yaml`, else the
    /// nearest directory at or above it holding an `arcform.yaml`.
    pub folder: PathBuf,
    /// The version history file inside `folder`: [`VERSIONS_FILENAME`], or the
    /// legacy filename when only that file is present.
    pub versions_file: PathBuf,
    /// The file's path inside `folder`, with `/` between its parts — the value
    /// [`VersionLine::file`] holds.
    pub file: String,
}

/// Resolve `file` to the Protocol folder whose version history names its
/// versions, the version history file there, and the relative path each line
/// records for `file`.
///
/// Follows the exact rules [`LocalHistory::record_save_for_file`] uses: the
/// file's parent directory is canonicalised while the file name is not (so a
/// file not yet written still resolves when its directory exists), a file
/// named `arcform.yaml` belongs to its own directory even when not yet
/// written or nested inside another Protocol, and any other file belongs to
/// the nearest directory at or above it holding an `arcform.yaml`. Returns
/// `None` for a directory, a path naming no file, a path whose parent
/// directory cannot be canonicalised, or a file outside any Protocol folder.
pub fn version_place(file: &Path) -> Option<VersionPlace> {
    let canonical = canonical_file_path(file).ok()?;
    let (folder, inside) = log_place(&canonical)?;
    let folder = folder.to_path_buf();
    let versions_file = versions_file(&folder);
    Some(VersionPlace {
        folder,
        versions_file,
        file: inside,
    })
}

/// Canonicalise `file`'s parent directory while keeping its file name as
/// written, refusing paths that name no file or point to an existing
/// directory. Shared by [`LocalHistory::file_key`] and [`version_place`].
fn canonical_file_path(file: &Path) -> Result<PathBuf> {
    let refuse = |why: &str| Error::FileRead {
        path: file.to_path_buf(),
        source: std::io::Error::new(std::io::ErrorKind::InvalidInput, why),
    };
    // `Path::file_name` reads `a/..` as naming no file; `a/.` it reads as
    // `a`, so the directory check below is what refuses that shape.
    let name = file
        .file_name()
        .ok_or_else(|| refuse("the path names no file"))?;
    if file.is_dir() {
        return Err(refuse(
            "the path is a directory; local history keeps a file's versions",
        ));
    }
    let parent = match file.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    };
    let canonical = parent.canonicalize().map_err(|e| Error::FileRead {
        path: parent.to_path_buf(),
        source: e,
    })?;
    Ok(canonical.join(name))
}

/// The protocol folder whose log names the versions of `file`, a path under a
/// canonical directory, and the name a line gives `file`: its path inside that
/// folder, with `/` between its parts. `None` for a file in no protocol's
/// folder.
fn log_place(file: &Path) -> Option<(&Path, String)> {
    let folder = protocol_folder(file)?;
    let inside = file.strip_prefix(folder).unwrap_or(file);
    let name = inside
        .components()
        .map(|part| part.as_os_str().to_string_lossy())
        .collect::<Vec<_>>()
        .join("/");
    Some((folder, name))
}

/// The versions the version history of `folder` names for the file called
/// `name` in it, each as its id's millis and sequence number and the id, oldest
/// first and each once. A line that does not read as one of the log's, or
/// whose version is not an id, names none; a log that cannot be read names
/// none.
fn logged_versions(folder: &Path, name: &str) -> Vec<((u64, u32), String)> {
    /// The keys of a line that say which version of which file it names.
    #[derive(serde::Deserialize)]
    struct Named {
        file: String,
        version: String,
    }
    let Ok(Some(text)) = read_versions_text(folder) else {
        return Vec::new();
    };
    let mut found: Vec<((u64, u32), String)> = text
        .lines()
        .filter_map(|line| serde_json::from_str::<Named>(line).ok())
        .filter(|line| line.file == name)
        .filter_map(|line| {
            let (millis, seq, _) = parse_id(&line.version)?;
            Some(((millis, seq), line.version))
        })
        .collect();
    found.sort();
    found.dedup();
    found
}

/// One line of a protocol's [`VERSIONS_FILENAME`], as [`parse_version_line`] reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VersionLine {
    /// When the version was recorded, as the line writes it (RFC 3339).
    pub at: String,
    /// The name of the Protocol the line was written for, its `arcform.yaml`'s
    /// `name:` then; `None` for a line that names none, as lines written before
    /// arc named the Protocol on each line do.
    pub protocol: Option<String>,
    /// The file the version is of, as a path inside the protocol's folder.
    pub file: String,
    /// The kind word of the entry, for example `save` or `checkpoint`.
    pub kind: String,
    /// Who made the version, a person's name or the name an agent gave; `None`
    /// for a line that names none, as lines written before arc named authors do.
    pub author: Option<String>,
    /// The way arc was reached when the line was written; `None` for a line that
    /// names none.
    pub interface: Option<String>,
    /// The version's id.
    pub version: String,
    /// Each step the version touched with how it changed, in the line's order.
    pub steps: Vec<(String, String)>,
}

/// The line `text` as a [`VersionLine`], or `None` when it is not one of the log's.
/// A line's `step` and `change` pair and its `steps` list both come back as `steps`.
pub(crate) fn parse_version_line(text: &str) -> Option<VersionLine> {
    /// A step and how it changed.
    #[derive(serde::Deserialize)]
    struct Pair {
        step: String,
        change: String,
    }
    /// The keys a line may hold.
    #[derive(serde::Deserialize)]
    struct Raw {
        at: String,
        protocol: Option<String>,
        file: String,
        kind: String,
        author: Option<String>,
        interface: Option<String>,
        version: String,
        step: Option<String>,
        change: Option<String>,
        steps: Option<Vec<Pair>>,
    }
    let raw: Raw = serde_json::from_str(text).ok()?;
    let mut steps = Vec::new();
    if let (Some(step), Some(change)) = (raw.step, raw.change) {
        steps.push((step, change));
    }
    steps.extend(raw.steps.into_iter().flatten().map(|p| (p.step, p.change)));
    Some(VersionLine {
        at: raw.at,
        protocol: raw.protocol,
        file: raw.file,
        kind: raw.kind,
        author: raw.author,
        interface: raw.interface,
        version: raw.version,
        steps,
    })
}

/// The log's line for `entry`, a version of the file named `name` inside its
/// protocol folder: one JSON object with the keys the module docs give,
/// newline included.
fn log_line(
    protocol: &Option<String>,
    name: &str,
    entry: &HistoryEntry,
    author: Option<&HistoryAuthor>,
    note: StepNote,
) -> String {
    /// One line of the log. The fields serialise in this order, and a field
    /// that is `None` is left out of the object.
    #[derive(serde::Serialize)]
    struct Line<'a> {
        at: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        protocol: Option<&'a str>,
        file: &'a str,
        kind: &'static str,
        #[serde(skip_serializing_if = "Option::is_none")]
        author: Option<&'a str>,
        #[serde(skip_serializing_if = "Option::is_none")]
        interface: Option<&'a str>,
        version: &'a str,
        #[serde(skip_serializing_if = "Option::is_none")]
        step: Option<&'a str>,
        #[serde(skip_serializing_if = "Option::is_none")]
        change: Option<&'static str>,
        #[serde(skip_serializing_if = "Option::is_none")]
        steps: Option<Vec<Named<'a>>>,
    }
    /// One of several steps a save touched.
    #[derive(serde::Serialize)]
    struct Named<'a> {
        step: &'a str,
        change: &'static str,
    }
    let (mut step, mut change, mut steps) = (None, None, None);
    match &note {
        StepNote::Unnamed | StepNote::Compare => {}
        StepNote::Added(added) => (step, change) = (Some(*added), Some(Change::Added.word())),
        StepNote::Steps(found) => match found.as_slice() {
            [one] => (step, change) = (Some(one.step.as_str()), Some(one.change.word())),
            several => {
                steps = Some(
                    several
                        .iter()
                        .map(|one| Named {
                            step: &one.step,
                            change: one.change.word(),
                        })
                        .collect(),
                )
            }
        },
    }
    let line = Line {
        at: humantime::format_rfc3339_millis(entry.at).to_string(),
        protocol: protocol.as_deref(),
        file: name,
        kind: entry.kind.tag(),
        author: author.map(HistoryAuthor::as_str),
        interface: entry.way.as_ref().map(HistoryWay::as_str),
        version: &entry.id,
        step,
        change,
        steps,
    };
    let mut text = serde_json::to_string(&line).expect("a line of strings serialises");
    text.push('\n');
    text
}

/// `$ARCFORM_HISTORY_DIR` when set and non-empty, else `~/.arcform/history`.
fn resolve_root(env: Option<std::ffi::OsString>, home: Option<PathBuf>) -> Result<PathBuf> {
    if let Some(dir) = env
        && !dir.is_empty()
    {
        return Ok(PathBuf::from(dir));
    }
    home.map(|home| home.join(".arcform").join("history"))
        .ok_or(Error::HistoryRootMissing)
}

/// `<millis>-<seq>-<kind>`, fixed-width so the id orders the same way the
/// timestamp does.
fn entry_id(millis: u64, seq: u32, kind: HistoryKind) -> String {
    format!("{millis:013}-{seq:03}-{}", kind.tag())
}

/// An entry id's parts: its millis, its sequence number and its kind.
type IdParts = (u64, u32, HistoryKind);

/// The reverse of [`entry_id`]. Anything that does not parse is not an entry
/// id.
fn parse_id(id: &str) -> Option<IdParts> {
    let mut parts = id.splitn(3, '-');
    let millis = parts.next()?.parse().ok()?;
    let seq = parts.next()?.parse().ok()?;
    let kind = HistoryKind::from_tag(parts.next()?)?;
    Some((millis, seq, kind))
}

/// An entry file's stem as its id, the id's parts, and its way: `<id>` for an
/// entry that names no way — the one shape an arc before ways wrote — and
/// `<id>.<way>` for one that does. A way holds no `.`, so the first `.` is the
/// split, and a stem whose id or way does not parse is not an entry.
fn parse_stem(stem: &str) -> Option<(&str, IdParts, Option<HistoryWay>)> {
    let (id, way) = match stem.split_once('.') {
        None => (stem, None),
        Some((id, word)) => (id, Some(HistoryWay::stored(word)?)),
    };
    Some((id, parse_id(id)?, way))
}

/// Where `entry`'s snapshot lives: its id, then its way when it names one.
fn entry_path(key_dir: &Path, entry: &HistoryEntry) -> PathBuf {
    match &entry.way {
        None => key_dir.join(format!("{}.yaml", entry.id)),
        Some(way) => key_dir.join(format!("{}.{}.yaml", entry.id, way.as_str())),
    }
}

/// The next `(millis, seq)` stamp: strictly after the newest entry even when
/// the clock stands still or steps backwards, so recorded order and id order
/// never disagree.
fn next_stamp(newest: Option<&HistoryEntry>, now_millis: u64) -> (u64, u32) {
    match newest.and_then(|n| parse_id(&n.id)) {
        Some((millis, seq, _)) if now_millis <= millis => (millis, seq + 1),
        _ => (now_millis, 0),
    }
}

/// Every entry under `key_dir`, oldest first. A missing directory is an
/// empty history; a file that does not parse as an entry is not one.
fn entries_in(key_dir: &Path) -> Result<Vec<HistoryEntry>> {
    let read = match std::fs::read_dir(key_dir) {
        Ok(read) => read,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e.into()),
    };
    let mut found = Vec::new();
    for entry in read {
        let entry = entry?;
        let name = entry.file_name();
        let Some(stem) = name.to_str().and_then(|n| n.strip_suffix(".yaml")) else {
            continue;
        };
        let Some((id, (millis, seq, kind), way)) = parse_stem(stem) else {
            continue;
        };
        found.push((
            millis,
            seq,
            HistoryEntry {
                id: id.to_string(),
                kind,
                way,
                at: UNIX_EPOCH + Duration::from_millis(millis),
                bytes: entry.metadata()?.len(),
            },
        ));
    }
    found.sort_by_key(|(millis, seq, _)| (*millis, *seq));
    Ok(found.into_iter().map(|(_, _, entry)| entry).collect())
}

/// The bytes entry `id` recorded under `key_dir`. The id is looked up among
/// the entries listed there, whatever way each names, so an id an earlier arc
/// printed and an id this one prints are found alike — and a path-shaped "id"
/// never reaches the filesystem.
fn read_entry(key_dir: &Path, id: &str) -> Result<String> {
    let entry = entries_in(key_dir)?
        .into_iter()
        .find(|entry| entry.id == id)
        .ok_or_else(|| Error::HistoryEntryNotFound { id: id.to_string() })?;
    read_at(key_dir, &entry)
}

/// The bytes `entry` recorded under `key_dir`. The entry was listed, so a
/// file gone by now is a failed read, named by its path.
fn read_at(key_dir: &Path, entry: &HistoryEntry) -> Result<String> {
    let path = entry_path(key_dir, entry);
    std::fs::read_to_string(&path).map_err(|e| Error::FileRead { path, source: e })
}

/// Enforce [`HISTORY_MAX_ENTRIES`]: remove the oldest entries beyond the
/// bound.
fn prune(key_dir: &Path) -> Result<()> {
    let entries = entries_in(key_dir)?;
    if entries.len() > HISTORY_MAX_ENTRIES {
        for entry in &entries[..entries.len() - HISTORY_MAX_ENTRIES] {
            let _ = std::fs::remove_file(entry_path(key_dir, entry));
        }
    }
    Ok(())
}

// --------------------------------------------------------------------- tests

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn a_linked_version_log_is_passed_over_and_its_target_never_read() {
        let root = tempfile::tempdir().unwrap();
        let folder = root.path().join("p");
        std::fs::create_dir_all(&folder).unwrap();
        let outside = root.path().join("outside.jsonl");
        std::fs::write(&outside, "{\"outside\":true}\n").unwrap();
        std::os::unix::fs::symlink(&outside, folder.join(VERSIONS_FILENAME)).unwrap();
        assert_eq!(read_versions_text(&folder).unwrap(), None);

        std::fs::write(folder.join(OLD_VERSIONS_FILENAME), "{\"old\":true}\n").unwrap();
        assert_eq!(
            read_versions_text(&folder).unwrap().as_deref(),
            Some("{\"old\":true}\n")
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_spec_that_links_to_a_version_log_is_neither_appended_to_nor_renamed() {
        for name in [VERSIONS_FILENAME, OLD_VERSIONS_FILENAME] {
            let (tmp, history) = store();
            let folder = tmp.path().join("p");
            std::fs::create_dir_all(&folder).unwrap();
            let spec = "name: p\nsteps: []\n";
            std::fs::write(folder.join(name), spec).unwrap();
            let manifest = folder.join(MANIFEST_FILENAME);
            std::os::unix::fs::symlink(name, &manifest).unwrap();

            let readme = folder.join("README.md");
            let saved = history.record_save_for_file(&readme, "# p\n").unwrap();
            assert!(saved.is_some(), "{name}: the store keeps the version");
            assert_eq!(std::fs::read_to_string(&manifest).unwrap(), spec, "{name}");
            assert_eq!(
                std::fs::read_to_string(folder.join(name)).unwrap(),
                spec,
                "{name}"
            );
            assert!(manifest.is_symlink(), "{name}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn no_log_is_made_where_a_dangling_spec_link_leads_in_another_case() {
        let (tmp, history) = store();
        let dir = tmp.path().join("p");
        std::fs::create_dir_all(&dir).unwrap();
        let manifest = dir.join(MANIFEST_FILENAME);
        std::os::unix::fs::symlink("PROTOCOL-VERSIONS.JSONL", &manifest).unwrap();
        history
            .record_save_for_file(&manifest, "name: p\n")
            .unwrap();
        assert!(!dir.join(VERSIONS_FILENAME).exists());
        assert!(!manifest.exists());
    }

    /// The spec is a link to a log not yet written: making the log would make it the
    /// spec.
    #[cfg(unix)]
    #[test]
    fn no_log_is_made_where_a_dangling_spec_link_leads() {
        for with_old in [false, true] {
            let (tmp, history) = store();
            let dir = tmp.path().join("p");
            std::fs::create_dir_all(&dir).unwrap();
            let manifest = dir.join(MANIFEST_FILENAME);
            std::os::unix::fs::symlink(VERSIONS_FILENAME, &manifest).unwrap();
            let old = dir.join(OLD_VERSIONS_FILENAME);
            if with_old {
                std::fs::write(&old, "{\"old\":true}\n").unwrap();
            }
            history
                .record_save_for_file(&manifest, "name: p\n")
                .unwrap();
            assert!(!dir.join(VERSIONS_FILENAME).exists());
            assert!(manifest.is_symlink());
            assert_eq!(old.exists(), with_old);
        }
    }

    #[cfg(unix)]
    #[test]
    fn an_old_log_with_a_second_hard_link_is_neither_renamed_nor_appended_to() {
        let (tmp, history) = store();
        let dir = protocol(&tmp);
        let spec = std::fs::read_to_string(dir.join(MANIFEST_FILENAME)).unwrap();
        let old = dir.join(OLD_VERSIONS_FILENAME);
        std::fs::hard_link(dir.join(MANIFEST_FILENAME), &old).unwrap();
        history
            .record_save_for_file(&dir.join("README.md"), "# p\n")
            .unwrap();
        assert_eq!(std::fs::read_to_string(&old).unwrap(), spec);
        assert_eq!(
            std::fs::read_to_string(dir.join(MANIFEST_FILENAME)).unwrap(),
            spec
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_dangling_log_link_is_not_replaced_and_the_old_log_is_the_place_named() {
        let (tmp, history) = store();
        let dir = protocol(&tmp);
        let current = dir.join(VERSIONS_FILENAME);
        let old = dir.join(OLD_VERSIONS_FILENAME);
        std::os::unix::fs::symlink(tmp.path().join("gone"), &current).unwrap();
        std::fs::write(&old, "{\"old\":true}\n").unwrap();

        history
            .record_save_for_file(&dir.join("README.md"), "# p\n")
            .unwrap();
        assert!(current.is_symlink());
        assert!(!tmp.path().join("gone").exists());
        assert_eq!(std::fs::read_to_string(&old).unwrap(), "{\"old\":true}\n");

        // A link that resolves is passed over by the reader too, so it is not named.
        let theirs = tmp.path().join("theirs.jsonl");
        std::fs::write(&theirs, "").unwrap();
        for target in [tmp.path().join("gone"), theirs] {
            std::fs::remove_file(&current).unwrap();
            std::os::unix::fs::symlink(&target, &current).unwrap();
            assert_eq!(versions_file(&dir), old, "{}", target.display());
        }
        std::fs::remove_file(&old).unwrap();
        let line = || log_place_line(&dir.join("README.md"));
        assert!(line().contains("no line written yet"));
        std::fs::remove_file(&current).unwrap();
        std::fs::write(&current, "").unwrap();
        assert!(!line().contains("no line written yet"));
    }

    fn store() -> (tempfile::TempDir, LocalHistory) {
        let tmp = tempfile::tempdir().unwrap();
        let history = LocalHistory::at_root(tmp.path().join("history"));
        (tmp, history)
    }

    fn protocol(tmp: &tempfile::TempDir) -> PathBuf {
        let dir = tmp.path().join("protocol");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(MANIFEST_FILENAME), "name: fixture\n").unwrap();
        dir
    }

    fn at(secs: u64) -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(secs)
    }

    const T0: u64 = 1_700_000_000;

    #[test]
    fn saves_within_the_window_merge_and_the_newer_state_wins() {
        let (tmp, history) = store();
        let dir = protocol(&tmp);
        history
            .record(&dir, "a\n", HistoryKind::Save, at(T0), true)
            .unwrap();
        history
            .record(&dir, "b\n", HistoryKind::Save, at(T0 + 5), true)
            .unwrap();
        let entries = history.entries(&dir).unwrap();
        assert_eq!(entries.len(), 1, "rapid saves debounce to one entry");
        assert_eq!(history.read(&dir, &entries[0].id).unwrap(), "b\n");
        assert_eq!(entries[0].at, at(T0 + 5), "the merged entry is the newer");
    }

    #[test]
    fn saves_outside_the_window_stay_separate() {
        let (tmp, history) = store();
        let dir = protocol(&tmp);
        history
            .record(&dir, "a\n", HistoryKind::Save, at(T0), true)
            .unwrap();
        history
            .record(&dir, "b\n", HistoryKind::Save, at(T0 + 11), true)
            .unwrap();
        assert_eq!(history.entries(&dir).unwrap().len(), 2);
    }

    #[test]
    fn checkpoints_never_merge_and_block_a_save_merge_across_them() {
        let (tmp, history) = store();
        let dir = protocol(&tmp);
        history
            .record(&dir, "a\n", HistoryKind::Checkpoint, at(T0), false)
            .unwrap();
        history
            .record(&dir, "b\n", HistoryKind::Checkpoint, at(T0 + 1), false)
            .unwrap();
        assert_eq!(
            history.entries(&dir).unwrap().len(),
            2,
            "checkpoints are each kept"
        );

        // A save right after a checkpoint records fresh — the checkpoint is
        // not merged into.
        history
            .record(&dir, "c\n", HistoryKind::Save, at(T0 + 2), true)
            .unwrap();
        assert_eq!(history.entries(&dir).unwrap().len(), 3);
    }

    #[test]
    fn a_state_identical_to_the_newest_entry_is_not_recorded_again() {
        let (tmp, history) = store();
        let dir = protocol(&tmp);
        let first = history
            .record(&dir, "a\n", HistoryKind::Save, at(T0), true)
            .unwrap();
        assert!(first.is_some());
        let repeat = history
            .record(&dir, "a\n", HistoryKind::Checkpoint, at(T0 + 60), false)
            .unwrap();
        assert!(repeat.is_none(), "kind does not matter to the dedupe");
        assert_eq!(history.entries(&dir).unwrap().len(), 1);
    }

    #[test]
    fn the_bound_prunes_the_oldest_entries() {
        let (tmp, history) = store();
        let dir = protocol(&tmp);
        for n in 0..HISTORY_MAX_ENTRIES + 5 {
            history
                .record(
                    &dir,
                    &format!("state {n}\n"),
                    HistoryKind::Save,
                    at(T0 + (n as u64) * 60),
                    true,
                )
                .unwrap();
        }
        let entries = history.entries(&dir).unwrap();
        assert_eq!(entries.len(), HISTORY_MAX_ENTRIES);
        assert_eq!(
            history.read(&dir, &entries[0].id).unwrap(),
            "state 5\n",
            "the oldest five were pruned"
        );
        assert_eq!(
            history.read(&dir, &entries.last().unwrap().id).unwrap(),
            format!("state {}\n", HISTORY_MAX_ENTRIES + 4)
        );
    }

    #[test]
    fn a_stalled_or_backwards_clock_never_reorders_entries() {
        let (tmp, history) = store();
        let dir = protocol(&tmp);
        history
            .record(&dir, "a\n", HistoryKind::Checkpoint, at(T0), false)
            .unwrap();
        // Same instant, then five seconds earlier: both must land after.
        history
            .record(&dir, "b\n", HistoryKind::Checkpoint, at(T0), false)
            .unwrap();
        history
            .record(&dir, "c\n", HistoryKind::Checkpoint, at(T0 - 5), false)
            .unwrap();
        let entries = history.entries(&dir).unwrap();
        let texts: Vec<String> = entries
            .iter()
            .map(|e| history.read(&dir, &e.id).unwrap())
            .collect();
        assert_eq!(texts, ["a\n", "b\n", "c\n"]);
        let mut ids: Vec<&str> = entries.iter().map(|e| e.id.as_str()).collect();
        let sorted = ids.clone();
        ids.sort_unstable();
        assert_eq!(ids, sorted, "id order and recorded order agree");
    }

    #[test]
    fn a_machine_save_never_folds_away_the_state_it_replaced() {
        // The trap: a save entry records state A; a machine edit follows
        // within the merge window. Its checkpoint of A deduplicates against
        // the save — so if its after-image save were allowed to merge, the
        // only record of A would be replaced by B and the before-image lost.
        let (tmp, history) = store();
        let dir = protocol(&tmp);
        history
            .record(&dir, "a\n", HistoryKind::Save, at(T0), true)
            .unwrap();
        let deduped = history
            .record(&dir, "a\n", HistoryKind::Checkpoint, at(T0 + 2), false)
            .unwrap();
        assert!(
            deduped.is_none(),
            "the checkpoint deduplicates against the save"
        );
        history
            .record(&dir, "b\n", HistoryKind::Save, at(T0 + 2), false)
            .unwrap();
        let entries = history.entries(&dir).unwrap();
        let texts: Vec<String> = entries
            .iter()
            .map(|e| history.read(&dir, &e.id).unwrap())
            .collect();
        assert_eq!(texts, ["a\n", "b\n"], "the replaced state must survive");
    }

    #[test]
    fn the_root_resolves_env_first_then_home_then_refuses() {
        assert_eq!(
            resolve_root(Some("/elsewhere".into()), Some(PathBuf::from("/home/x"))).unwrap(),
            PathBuf::from("/elsewhere")
        );
        assert_eq!(
            resolve_root(None, Some(PathBuf::from("/home/x"))).unwrap(),
            PathBuf::from("/home/x/.arcform/history")
        );
        assert_eq!(
            resolve_root(Some("".into()), Some(PathBuf::from("/home/x"))).unwrap(),
            PathBuf::from("/home/x/.arcform/history"),
            "an empty env var is not a root"
        );
        assert!(matches!(
            resolve_root(None, None),
            Err(Error::HistoryRootMissing)
        ));
    }

    #[test]
    fn entry_ids_round_trip_and_refuse_path_shapes() {
        let id = entry_id(1_700_000_000_123, 7, HistoryKind::Checkpoint);
        assert_eq!(id, "1700000000123-007-checkpoint");
        assert_eq!(
            parse_id(&id),
            Some((1_700_000_000_123, 7, HistoryKind::Checkpoint))
        );
        for bad in ["", "x", "123-000", "123-000-commit", "../123-000-save"] {
            assert_eq!(parse_id(bad), None, "{bad:?} must not parse");
        }
    }

    #[test]
    fn an_entry_file_names_its_way_after_its_id_and_an_earlier_arcs_names_none() {
        let entry = |way| HistoryEntry {
            id: "1700000000123-007-save".to_string(),
            kind: HistoryKind::Save,
            way,
            at: UNIX_EPOCH,
            bytes: 0,
        };
        let key_dir = Path::new("/store/key");
        assert_eq!(
            entry_path(key_dir, &entry(None)),
            key_dir.join("1700000000123-007-save.yaml")
        );
        assert_eq!(
            entry_path(key_dir, &entry(Some(HistoryWay::MCP))),
            key_dir.join("1700000000123-007-save.mcp.yaml")
        );

        let parts = (1_700_000_000_123, 7, HistoryKind::Save);
        assert_eq!(
            parse_stem("1700000000123-007-save"),
            Some(("1700000000123-007-save", parts, None))
        );
        assert_eq!(
            parse_stem("1700000000123-007-save.my-App_2"),
            Some((
                "1700000000123-007-save",
                parts,
                Some(HistoryWay::new("my-App_2").unwrap())
            ))
        );
        assert_eq!(
            parse_stem("1700000000123-007-save.terminal"),
            Some(("1700000000123-007-save", parts, Some(HistoryWay::TERMINAL))),
            "arc's own words are read back as arc's own"
        );
        for bad in [
            "1700000000123-007-save.",
            "1700000000123-007-save.a b",
            "1700000000123-007-save.a.b",
            "1700000000123-007-commit.app",
            "x.app",
        ] {
            assert_eq!(parse_stem(bad), None, "{bad:?} is not an entry");
        }
    }

    #[test]
    fn a_store_that_cannot_be_listed_is_not_reported_as_a_missing_entry() {
        let (tmp, history) = store();
        let dir = protocol(&tmp);
        let (key_dir, _) = history.key_dir(&dir).unwrap();
        std::fs::create_dir_all(key_dir.parent().unwrap()).unwrap();
        // The spec's place in the store is a file, so its entries cannot be
        // listed; a lookup by id says that, not that the id names nothing.
        std::fs::write(&key_dir, "not a directory\n").unwrap();
        for err in [
            history.read(&dir, "1700000000000-000-save").unwrap_err(),
            history.restore(&dir, "1700000000000-000-save").unwrap_err(),
        ] {
            assert!(matches!(err, Error::Io(_)), "{err}");
        }
    }

    #[test]
    fn a_merged_save_keeps_the_way_of_the_state_that_replaced_it() {
        let (tmp, history) = store();
        let dir = protocol(&tmp);
        let app = history.clone().reached_by(HistoryWay::new("app").unwrap());
        let terminal = history.reached_by(HistoryWay::TERMINAL);
        app.record(&dir, "a\n", HistoryKind::Save, at(T0), true)
            .unwrap();
        terminal
            .record(&dir, "b\n", HistoryKind::Save, at(T0 + 5), true)
            .unwrap();
        let entries = terminal.entries(&dir).unwrap();
        assert_eq!(entries.len(), 1, "the saves merged: {entries:?}");
        assert_eq!(entries[0].way, Some(HistoryWay::TERMINAL));
        assert_eq!(terminal.read(&dir, &entries[0].id).unwrap(), "b\n");

        // A state identical to the newest entry is not recorded again, whatever
        // way records it.
        let again = app
            .record(&dir, "b\n", HistoryKind::Checkpoint, at(T0 + 60), false)
            .unwrap();
        assert_eq!(again, None);
    }

    #[test]
    fn the_policy_line_states_the_bound_the_window_and_the_git_stance() {
        let line = policy_line(Path::new("/somewhere"));
        assert!(line.contains(&format!("{HISTORY_MAX_ENTRIES} snapshots per file")));
        assert!(line.contains(&format!("{}s", HISTORY_MERGE_WINDOW.as_secs())));
        assert!(line.ends_with(
            "the snapshots are stored outside the protocol at /somewhere, keyed to the \
             protocol's path and found again through its log when the folder is renamed, \
             moved or copied, and never promoted to git"
        ));
    }

    // ------------------------------------------------- a folder that moves

    /// The folder at `dir` renamed to `name` beside it.
    fn renamed(dir: &Path, name: &str) -> PathBuf {
        let to = dir.with_file_name(name);
        std::fs::rename(dir, &to).unwrap();
        to
    }

    /// A key of `history`'s store that no folder here resolves to, holding
    /// `text` as entry `id` of a spec elsewhere. Its name sorts ahead of every
    /// key a hash names, so it is read first among keys holding as many of a
    /// log's versions.
    fn stranger(history: &LocalHistory, id: &str, text: &str) {
        let key = history.root().join("0000000000000000");
        std::fs::create_dir_all(&key).unwrap();
        std::fs::write(key.join(SPEC_PATH_FILE), "/elsewhere/arcform.yaml\n").unwrap();
        std::fs::write(key.join(format!("{id}.yaml")), text).unwrap();
    }

    /// The texts of the spec in `dir`, oldest first.
    fn texts(history: &LocalHistory, dir: &Path) -> Vec<String> {
        let entries = history.entries(dir).unwrap();
        entries
            .iter()
            .map(|entry| history.read(dir, &entry.id).unwrap())
            .collect()
    }

    /// Record `texts` in `dir` as checkpoints a second apart from `T0`, which
    /// never merge.
    fn checkpoints(history: &LocalHistory, dir: &Path, texts: &[&str]) {
        for (secs, text) in (0..).zip(texts) {
            history
                .record(dir, text, HistoryKind::Checkpoint, at(T0 + secs), false)
                .unwrap();
        }
    }

    #[test]
    fn a_version_is_read_from_the_key_holding_most_of_the_log_not_another_with_its_id() {
        let (tmp, history) = store();
        let dir = protocol(&tmp);
        checkpoints(&history, &dir, &["a\n", "b\n", "c\n"]);
        let newest = history.entries(&dir).unwrap().pop().unwrap();
        stranger(&history, &newest.id, "stranger\n");
        let dir = renamed(&dir, "renamed");
        assert_eq!(texts(&history, &dir), ["a\n", "b\n", "c\n"]);
    }

    #[test]
    fn the_newest_version_a_key_holds_is_not_taken_again() {
        let (tmp, history) = store();
        let dir = protocol(&tmp);
        checkpoints(&history, &dir, &["a\n"]);
        let dir = renamed(&dir, "renamed");
        let held = history.entries(&dir).unwrap();
        assert_eq!(held.len(), 1, "the rename keeps the one version");
        stranger(&history, &held[0].id, "stranger\n");
        assert_eq!(texts(&history, &dir), ["a\n"]);
    }

    #[test]
    fn a_version_of_another_file_with_the_same_id_is_not_taken() {
        let (tmp, history) = store();
        let dir = protocol(&tmp);
        std::fs::create_dir_all(dir.join("charts")).unwrap();
        let chart = Path::new("charts").join("a.yaml");
        // One millisecond, so the spec's version and the chart's share an id.
        history
            .record(&dir, "spec\n", HistoryKind::Save, at(T0), false)
            .unwrap();
        let key = history.file_key(&dir.join(&chart)).unwrap();
        history
            .record_keyed(
                key,
                "chart\n",
                HistoryKind::Save,
                at(T0),
                false,
                Some(StepNote::Unnamed),
            )
            .unwrap();
        // The spec's own key is cleared by hand; the chart's still holds the id.
        std::fs::remove_dir_all(history.key_dir(&dir).unwrap().0).unwrap();

        let dir = renamed(&dir, "renamed");
        assert_eq!(history.entries(&dir).unwrap(), []);
        let chart = dir.join(&chart);
        let entries = history.entries_for_file(&chart).unwrap();
        assert_eq!(entries.len(), 1, "the chart's own version follows it");
        assert_eq!(
            history.read_for_file(&chart, &entries[0].id).unwrap(),
            "chart\n"
        );
    }

    #[test]
    fn a_snapshot_that_cannot_be_read_stops_the_copy_and_a_later_call_resumes_it() {
        let (tmp, history) = store();
        let dir = protocol(&tmp);
        checkpoints(&history, &dir, &["a\n", "b\n", "c\n"]);
        let (key, _) = history.key_dir(&dir).unwrap();
        let second = entry_path(&key, &history.entries(&dir).unwrap()[1]);
        // A directory where the second snapshot was: listed, and not read.
        let bytes = std::fs::read(&second).unwrap();
        std::fs::remove_file(&second).unwrap();
        std::fs::create_dir(&second).unwrap();

        let dir = renamed(&dir, "renamed");
        assert_eq!(texts(&history, &dir), ["a\n"]);
        std::fs::remove_dir(&second).unwrap();
        std::fs::write(&second, bytes).unwrap();
        assert_eq!(texts(&history, &dir), ["a\n", "b\n", "c\n"]);
    }

    #[test]
    fn a_save_the_debounce_folded_away_is_not_taken_again_after_a_move() {
        let (tmp, history) = store();
        let dir = protocol(&tmp);
        history
            .record(&dir, "a\n", HistoryKind::Checkpoint, at(T0), false)
            .unwrap();
        history
            .record(&dir, "b\n", HistoryKind::Save, at(T0 + 1), true)
            .unwrap();
        let dir = renamed(&dir, "renamed");
        // Within the window of the save before the move, so it merges into it,
        // as it would have in the folder's old place.
        history
            .record(&dir, "c\n", HistoryKind::Save, at(T0 + 3), true)
            .unwrap();
        assert_eq!(texts(&history, &dir), ["a\n", "c\n"]);
    }

    #[test]
    fn versions_taken_from_two_keys_are_held_to_the_bound() {
        let (tmp, history) = store();
        let dir = protocol(&tmp);
        let all: Vec<String> = (0..HISTORY_MAX_ENTRIES + 10)
            .map(|n| format!("n: {n}\n"))
            .collect();
        let all: Vec<&str> = all.iter().map(String::as_str).collect();
        let (first, rest) = all.split_at(HISTORY_MAX_ENTRIES);
        checkpoints(&history, &dir, first);
        // Ten more where the folder moved to: that key prunes the oldest ten,
        // and the old key holds them still.
        let dir = renamed(&dir, "moved");
        for (secs, text) in (HISTORY_MAX_ENTRIES as u64..).zip(rest) {
            history
                .record(&dir, text, HistoryKind::Checkpoint, at(T0 + secs), false)
                .unwrap();
        }
        let kept = texts(&history, &dir);
        assert_eq!(kept, all[10..]);

        // A copy takes the oldest ten from the old key and the rest from the
        // new one, and keeps the newest the bound allows.
        let copy = tmp.path().join("copy");
        std::fs::create_dir_all(&copy).unwrap();
        for name in [MANIFEST_FILENAME, VERSIONS_FILENAME] {
            std::fs::copy(dir.join(name), copy.join(name)).unwrap();
        }
        assert_eq!(texts(&history, &copy), kept);
    }

    #[test]
    fn history_kind_tag_and_from_tag_round_trip() {
        for (kind, tag) in [
            (HistoryKind::Save, "save"),
            (HistoryKind::Checkpoint, "checkpoint"),
            (HistoryKind::Unsaved, "unsaved"),
        ] {
            assert_eq!(kind.tag(), tag);
            assert_eq!(HistoryKind::from_tag(tag), Some(kind));
        }
        for unknown in ["", "SAVE", "restore", "other"] {
            assert_eq!(HistoryKind::from_tag(unknown), None);
        }
    }

    #[test]
    fn version_place_resolves_spec_nested_files_and_unwritten_manifests() {
        let (tmp, history) = store();
        let dir = protocol(&tmp);
        let canon_dir = dir.canonicalize().unwrap();

        // Protocol's own arcform.yaml belongs to its own folder.
        let manifest = dir.join(MANIFEST_FILENAME);
        assert_eq!(
            version_place(&manifest),
            Some(VersionPlace {
                folder: canon_dir.clone(),
                versions_file: canon_dir.join(VERSIONS_FILENAME),
                file: MANIFEST_FILENAME.to_string(),
            })
        );

        // A nested chart file resolves to the nearest ancestor holding arcform.yaml,
        // even before the file itself exists on disk.
        let nested = dir.join("charts").join("deep").join("spread.yaml");
        std::fs::create_dir_all(nested.parent().unwrap()).unwrap();
        assert_eq!(
            version_place(&nested),
            Some(VersionPlace {
                folder: canon_dir.clone(),
                versions_file: canon_dir.join(VERSIONS_FILENAME),
                file: "charts/deep/spread.yaml".to_string(),
            })
        );

        // An unwritten arcform.yaml inside a subfolder of an outer Protocol
        // belongs to its own subfolder, not the outer Protocol.
        let fresh = dir.join("fresh");
        std::fs::create_dir_all(&fresh).unwrap();
        let canon_fresh = fresh.canonicalize().unwrap();
        let unwritten_manifest = fresh.join(MANIFEST_FILENAME);
        assert_eq!(
            version_place(&unwritten_manifest),
            Some(VersionPlace {
                folder: canon_fresh.clone(),
                versions_file: canon_fresh.join(VERSIONS_FILENAME),
                file: MANIFEST_FILENAME.to_string(),
            })
        );

        // Agreement with LocalHistory::record_save_for_file and read_versions.
        for (path, text) in [
            (&manifest, "name: p\nsteps: []\n# edited\n"),
            (&nested, "plot: []\n"),
            (&unwritten_manifest, "name: fresh\nsteps: []\n"),
        ] {
            let entry = history
                .record_save_for_file(path, text)
                .unwrap()
                .expect("a recorded entry");
            let place = version_place(path).expect("place resolves");
            let lines = crate::protocol_read::read_versions(&place.folder).unwrap();
            let matched = lines
                .iter()
                .find(|line| line.file == place.file && line.version == entry.id)
                .expect("recorded line matches VersionPlace");
            assert_eq!(HistoryKind::from_tag(&matched.kind), Some(entry.kind));
            assert!(place.versions_file.is_file());
        }
    }

    #[test]
    fn version_place_honours_legacy_file_and_refuses_non_files_and_outside_paths() {
        let tmp = tempfile::tempdir().unwrap();
        let outside = tmp.path().join("stray.yaml");
        assert_eq!(version_place(&outside), None);

        let dir = protocol(&tmp);
        let canon_dir = dir.canonicalize().unwrap();
        // When only the legacy filename exists, versions_file points to it.
        let old = dir.join(OLD_VERSIONS_FILENAME);
        std::fs::write(&old, "").unwrap();
        let chart = dir.join("charts").join("a.yaml");
        std::fs::create_dir_all(chart.parent().unwrap()).unwrap();
        assert_eq!(
            version_place(&chart),
            Some(VersionPlace {
                folder: canon_dir.clone(),
                versions_file: canon_dir.join(OLD_VERSIONS_FILENAME),
                file: "charts/a.yaml".to_string(),
            })
        );
        // Once the current filename exists, versions_file points to it.
        std::fs::write(dir.join(VERSIONS_FILENAME), "").unwrap();
        assert_eq!(
            version_place(&chart).unwrap().versions_file,
            canon_dir.join(VERSIONS_FILENAME)
        );

        // Directories, `.` / `..` endings, empty paths and missing parents return None.
        assert_eq!(version_place(&dir), None);
        assert_eq!(version_place(&dir.join(".")), None);
        assert_eq!(version_place(&dir.join("charts").join("..")), None);
        assert_eq!(version_place(Path::new("")), None);
        assert_eq!(version_place(&dir.join("no-such-dir").join("a.yaml")), None);
    }

    #[cfg(unix)]
    #[test]
    fn version_place_canonicalises_parent_without_following_file_symlink() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = protocol(&tmp);
        let canon_dir = dir.canonicalize().unwrap();
        let charts = dir.join("charts");
        std::fs::create_dir_all(&charts).unwrap();
        let external = tmp.path().join("external.yaml");
        std::fs::write(&external, "plot: []\n").unwrap();
        let link = charts.join("linked.yaml");
        std::os::unix::fs::symlink(&external, &link).unwrap();

        // Parent is canonicalised, symlinked file name is preserved as written.
        assert_eq!(
            version_place(&link),
            Some(VersionPlace {
                folder: canon_dir.clone(),
                versions_file: canon_dir.join(VERSIONS_FILENAME),
                file: "charts/linked.yaml".to_string(),
            })
        );

        // A symlink to a directory is refused as a directory.
        let dir_link = charts.join("dir-link");
        std::os::unix::fs::symlink(tmp.path(), &dir_link).unwrap();
        assert_eq!(version_place(&dir_link), None);
    }
}
