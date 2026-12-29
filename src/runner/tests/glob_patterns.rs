//! The glob matcher, on its own.

use super::*;

// ---- The glob matcher, on its own ----------------------------------------
//
// `hash_pattern_matches` is the only thing standing between a glob read and a
// step that skips over changed bytes, so its matching has to be exercised for
// what it accepts AND what it refuses. A matcher that said yes to everything
// would pass every end-to-end test below, because every one of those manifests
// has exactly one file for the pattern to find.

#[test]
fn a_star_matches_within_a_component_and_a_question_mark_matches_one_character() {
    assert!(component_matches("*.csv", "data.csv"));
    assert!(component_matches("*.csv", ".csv"));
    assert!(component_matches("*", "anything"));
    assert!(component_matches("part-*.parquet", "part-0001.parquet"));
    assert!(!component_matches("*.csv", "data.tsv"));
    assert!(!component_matches("part-*.parquet", "part-0001.csv"));

    assert!(component_matches("x?.csv", "x1.csv"));
    assert!(!component_matches("x?.csv", "x.csv"));
    assert!(!component_matches("x?.csv", "x12.csv"));
}

#[test]
fn a_character_class_accepts_its_members_and_refuses_the_rest() {
    assert!(component_matches("[abc].csv", "b.csv"));
    assert!(!component_matches("[abc].csv", "d.csv"));
    assert!(component_matches("q[0-9].tsv", "q7.tsv"));
    assert!(!component_matches("q[0-9].tsv", "qx.tsv"));
    assert!(component_matches("[!0-9].csv", "a.csv"));
    assert!(!component_matches("[!0-9].csv", "5.csv"));
    // A class lists its members; it is not the RANGE from the first to the last.
    // `[axz]` matching `m` is the difference, and every class in this repo's
    // manifests happens to be contiguous, which is how that reading survives
    // being read.
    assert!(component_matches("[axz].csv", "x.csv"));
    assert!(!component_matches("[axz].csv", "m.csv"));
    // A two-member class has no third character for a range to end at.
    assert!(component_matches("[ab].csv", "b.csv"));
    assert!(!component_matches("[ab].csv", "c.csv"));
    // An unclosed bracket is a literal bracket, not a class that swallows the
    // rest of the name.
    assert!(component_matches("[abc.csv", "[abc.csv"));
    assert!(!component_matches("[abc.csv", "a.csv"));
    // `[]` carries no class either, for the same reason: there is nothing between
    // the brackets to be a member of it. Reading it as an EMPTY class instead
    // makes it match nothing at all, which silently drops a file whose name really
    // does open with a bracket pair.
    assert!(component_matches("[]x.csv", "[]x.csv"));
    assert!(!component_matches("[]x.csv", "x.csv"));
    // A class needs a character to test. Nothing on disk is named "", but a
    // matcher that indexes before it has checked either panics here or answers
    // yes to everything, and both are worse than answering no.
    assert!(!component_matches("[abc]", ""));
    assert!(!component_matches("[!abc]", ""));
    assert!(!component_matches("?", ""));
    assert!(component_matches("*", ""));
}

/// A directory tree for the pattern tests: two CSVs, a sibling of another
/// extension, and a nested CSV a single-component `*` must not reach.
fn pattern_tree() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    fs::create_dir_all(dir.path().join("build/src/nested")).unwrap();
    fs::write(dir.path().join("build/src/a.csv"), b"one").unwrap();
    fs::write(dir.path().join("build/src/b.csv"), b"two").unwrap();
    fs::write(dir.path().join("build/src/notes.txt"), b"ignored").unwrap();
    fs::write(dir.path().join("build/src/nested/c.csv"), b"deep").unwrap();
    dir
}

// Every way the SET a pattern names can move has to move the digest, and the one
// way it can appear to move without moving must not. This is the whole contract
// `is_hash_stale` leans on for a glob read.
#[test]
fn a_patterns_hash_follows_the_files_it_matches_and_nothing_else() {
    let dir = pattern_tree();
    let base = dir.path();
    let pattern = "build/src/*.csv";

    let start = hash_pattern_matches(base, pattern).expect("a readable tree answers");

    // A member's bytes change.
    fs::write(base.join("build/src/a.csv"), b"one more").unwrap();
    let after_edit = hash_pattern_matches(base, pattern).unwrap();
    assert_ne!(start, after_edit, "a matched file's bytes changed");

    // A member is truncated — the case a mtime-based check misses entirely.
    fs::write(base.join("build/src/a.csv"), b"").unwrap();
    let after_truncate = hash_pattern_matches(base, pattern).unwrap();
    assert_ne!(after_edit, after_truncate, "a matched file was truncated");

    // A member arrives.
    fs::write(base.join("build/src/d.csv"), b"new").unwrap();
    let after_add = hash_pattern_matches(base, pattern).unwrap();
    assert_ne!(after_truncate, after_add, "a file joined the match set");

    // A member leaves.
    fs::remove_file(base.join("build/src/d.csv")).unwrap();
    assert_eq!(
        after_truncate,
        hash_pattern_matches(base, pattern).unwrap(),
        "removing what was added returns the same set to the same digest"
    );

    // A NON-member changes. Without this the assertions above are satisfied by a
    // hash of the whole directory, which would drag every reader of any glob in
    // that directory stale on an unrelated write.
    let before_sibling = hash_pattern_matches(base, pattern).unwrap();
    fs::write(base.join("build/src/notes.txt"), b"rewritten entirely").unwrap();
    assert_eq!(
        before_sibling,
        hash_pattern_matches(base, pattern).unwrap(),
        "notes.txt does not match *.csv, so rewriting it is not a change to the set"
    );

    // A single `*` component does not cross a separator.
    fs::write(base.join("build/src/nested/c.csv"), b"rewritten").unwrap();
    assert_eq!(
        before_sibling,
        hash_pattern_matches(base, pattern).unwrap(),
        "build/src/*.csv must not reach build/src/nested/c.csv"
    );
}

// The two ends of "nothing matches", which are different answers and must stay
// different: an empty set in a readable tree is an ANSWER, and a tree that
// cannot be listed is not.
#[test]
fn an_unmatched_pattern_answers_and_an_unlistable_tree_does_not() {
    let dir = pattern_tree();
    let base = dir.path();

    let with_files = hash_pattern_matches(base, "build/src/*.csv").unwrap();
    let empty = hash_pattern_matches(base, "build/src/*.jsonl")
        .expect("a readable directory that matches nothing still answers");
    assert_ne!(
        with_files, empty,
        "the empty set must not hash like a non-empty one, or deleting the last \
             match would read as unchanged"
    );

    // A tree that is not there at all is the same empty answer, NOT a refusal.
    // Reading it as a refusal forces every step whose glob points at a
    // not-yet-built directory stale on every run — which is a documented
    // regression this repo already pins from the other side, in
    // `test_sql_introspected_glob_does_not_force_perpetual_staleness`.
    assert_eq!(
        hash_pattern_matches(base, "build/missing/*.csv"),
        Some(empty.clone()),
        "a pattern claims nothing exists, so an absent tree is the empty set"
    );

    // Deleting the last match, with the directory left standing, is that same
    // empty answer — and it is a CHANGE, which is the case that matters.
    fs::remove_file(base.join("build/src/a.csv")).unwrap();
    fs::remove_file(base.join("build/src/b.csv")).unwrap();
    assert_eq!(
        hash_pattern_matches(base, "build/src/*.csv"),
        Some(empty),
        "an emptied match set hashes to the empty set"
    );
}

// A pattern hashes FILES. A directory that happens to match it is not one, and
// pushing it as a match makes the whole answer collapse to `None` — every reader
// of `build/src/*` stale forever, on a tree where nothing is wrong.
#[test]
fn a_pattern_matching_a_directory_hashes_the_files_beside_it() {
    let dir = pattern_tree();
    let base = dir.path();

    // `build/src/*` matches a.csv, b.csv, notes.txt AND the `nested` directory.
    let everything = hash_pattern_matches(base, "build/src/*")
        .expect("a directory among the matches is not a refusal to answer");

    // The same set with the directory removed hashes identically, which is what
    // says the directory contributed nothing rather than being read as a file.
    fs::remove_dir_all(base.join("build/src/nested")).unwrap();
    assert_eq!(
        everything,
        hash_pattern_matches(base, "build/src/*").unwrap(),
        "removing a directory that matched the pattern must not change the hash — \
             it was never part of what the pattern names"
    );
}

// A pattern with no components at all cannot be resolved into anything, so it is
// a refusal rather than the empty set. `AssetKind::Pattern` needs a metacharacter,
// so nothing on the staleness path reaches this — it is the degenerate input that
// must not be answered with a confident "nothing matched".
#[test]
fn a_pattern_with_no_components_refuses_to_answer() {
    let dir = pattern_tree();
    assert_eq!(hash_pattern_matches(dir.path(), ""), None);
    assert_eq!(hash_pattern_matches(dir.path(), "/"), None);
    assert_eq!(hash_pattern_matches(dir.path(), "././"), None);
}

/// Take all permissions from `path`, run `f`, and put them back — measuring, while
/// the permissions are still off, whether they actually stopped a read. Running as
/// root they do not, and then there is nothing to assert.
#[cfg(unix)]
fn while_unreadable<T>(path: &Path, f: impl FnOnce() -> T) -> Option<T> {
    use std::os::unix::fs::PermissionsExt;
    let original = fs::metadata(path).unwrap().permissions();
    fs::set_permissions(path, fs::Permissions::from_mode(0o000)).unwrap();
    // Probed HERE, not after the restore below — asking afterwards always says
    // "readable" and turns the whole test into a no-op that reports green.
    let really_unreadable = if path.is_dir() {
        fs::read_dir(path).is_err()
    } else {
        fs::read(path).is_err()
    };
    let answer = f();
    fs::set_permissions(path, original).unwrap();
    really_unreadable.then_some(answer)
}

// The one genuine refusal: something that IS there and cannot be read. The
// question was asked and the filesystem would not answer it, which is different
// from asking it and getting nothing back.
#[cfg(unix)]
#[test]
fn an_unreadable_directory_or_file_refuses_to_answer() {
    let dir = pattern_tree();
    let base = dir.path();

    // A directory the walk has to enumerate.
    match while_unreadable(&base.join("build/src"), || {
        hash_pattern_matches(base, "build/src/*.csv")
    }) {
        Some(answer) => assert_eq!(
            answer, None,
            "a directory that exists and cannot be listed is undetermined — the \
                 caller must force staleness rather than compare against a fabricated \
                 empty set"
        ),
        None => {
            eprintln!("skipping the directory half: this process reads a 0o000 directory")
        }
    }

    // A file the walk found and has to hash. An unreadable member is the same
    // absence of an answer as an unreadable directory: folding it into empty
    // bytes gives a real-looking digest for content nobody read.
    match while_unreadable(&base.join("build/src/a.csv"), || {
        hash_pattern_matches(base, "build/src/*.csv")
    }) {
        Some(answer) => assert_eq!(
            answer, None,
            "a matched file that cannot be read is undetermined, not empty bytes"
        ),
        None => eprintln!("skipping the file half: this process reads a 0o000 file"),
    }
}

// `**`'s zero-segment branch resolves the rest of the pattern from where it
// stands, BEFORE descending anywhere, and a refusal there has to propagate.
// Swallowing it would answer confidently from the subtrees that did resolve.
//
// Reaching that branch on its own takes a symlink, and the reason is worth
// stating: `**` descends with `DirEntry::file_type`, which does not follow
// symlinks, while a literal component resolves with `Path::is_dir`, which does.
// So a symlink to an unreadable directory OUTSIDE the tree is refused by the
// zero-segment resolution and never visited by the descent — every unreadable
// directory INSIDE the tree is read by both, and either one alone would look
// like it had covered this.
#[cfg(unix)]
#[test]
fn a_refusal_in_the_zero_segment_branch_of_a_double_star_propagates() {
    let outside = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path();
    fs::create_dir_all(base.join("other")).unwrap();
    fs::write(base.join("other/x.csv"), b"readable").unwrap();
    std::os::unix::fs::symlink(outside.path(), base.join("link")).unwrap();

    match while_unreadable(outside.path(), || {
        hash_pattern_matches(base, "**/link/*.csv")
    }) {
        Some(answer) => assert_eq!(
            answer, None,
            "the pattern reached a directory it could not read, so there is no                  answer — not the empty set assembled from `other/`"
        ),
        None => eprintln!(
            "skipping a_refusal_in_the_zero_segment_branch_of_a_double_star_propagates:                  this process reads a 0o000 directory"
        ),
    }

    // The control: with that directory readable, the same pattern answers.
    assert!(
        hash_pattern_matches(base, "**/link/*.csv").is_some(),
        "the refusal above was the permissions, not the shape of the pattern"
    );
}

// `**` spans ZERO or more levels, and both ends have to be pinned separately: a
// `**` that consumed exactly one level would still reach the nested file, so a
// test that only checks the deep match cannot tell the two apart.
#[test]
fn a_double_star_spans_zero_or_more_directory_levels() {
    let dir = pattern_tree();
    let base = dir.path();

    let all = hash_pattern_matches(base, "build/src/**/*.csv").unwrap();
    let shallow_only = hash_pattern_matches(base, "build/src/*.csv").unwrap();
    assert_ne!(
        all, shallow_only,
        "`**` must reach build/src/nested/c.csv, which `*` does not"
    );

    // ONE level down: changing the nested file moves the `**` hash and not the
    // `*` one.
    fs::write(base.join("build/src/nested/c.csv"), b"changed").unwrap();
    let after_deep = hash_pattern_matches(base, "build/src/**/*.csv").unwrap();
    assert_ne!(all, after_deep);
    assert_eq!(
        shallow_only,
        hash_pattern_matches(base, "build/src/*.csv").unwrap()
    );

    // ZERO levels down: changing a file directly in build/src moves it too. This
    // is the half a `**` that always consumes a segment silently drops, and it is
    // the half that matters for `build/**/*.parquet`-shaped reads of a flat
    // directory.
    fs::write(base.join("build/src/a.csv"), b"also changed").unwrap();
    assert_ne!(
        after_deep,
        hash_pattern_matches(base, "build/src/**/*.csv").unwrap(),
        "`**` must also match zero segments, so build/src/a.csv is in the set"
    );

    // `**` as the LAST component is every file below, at any depth, and it must
    // be the files rather than the directories between them.
    let everything = hash_pattern_matches(base, "build/src/**").unwrap();
    let empty = hash_pattern_matches(base, "build/src/*.nothing").unwrap();
    assert_ne!(
        everything, empty,
        "a trailing `**` must reach the files, not stop at the directories"
    );
    fs::write(base.join("build/src/nested/c.csv"), b"changed again").unwrap();
    assert_ne!(
        everything,
        hash_pattern_matches(base, "build/src/**").unwrap(),
        "and it must reach the ones below the top level too"
    );
}
