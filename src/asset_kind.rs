//! What kind of thing a declared asset name refers to.

/// Set once, at the point an asset is declared — an operator's own config, SQL
/// introspection, or a manifest author's explicit `produces:`/`depends_on:` — and
/// carried alongside its case-preserved spelling from then on, rather than
/// reconstructed later by inspecting the name or the filesystem. Every earlier
/// attempt to answer "how do I check this asset's bytes for staleness" from the
/// string alone got a different case wrong — `contains('/')`, a directory scan, an
/// extension allowlist, `is_dir()` used to opt *out* of hashing instead of choosing
/// *how*. The kind is knowable exactly where the asset is declared; nothing after
/// that point should have to guess it back.
///
/// One declaration site has no parser and no operator to consult: a `produces:`,
/// `depends_on:` or `assets:` string a human wrote. [`default_kind_for_declared_name`]
/// is that site, and it reads only what such a string carries syntactically — a glob
/// metacharacter — rather than enumerating extensions, splitting on a path separator,
/// or asking the filesystem.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum AssetKind {
    /// A single, literal, readable regular file. Staleness hashes its bytes.
    File,
    /// A directory. Staleness hashes a manifest of its contents — every regular
    /// file within it, path plus content hash — so a directory that is emptied,
    /// has a file added or removed, or has any one file's bytes changed all read
    /// as changed, not just a directory that vanishes outright (which already read
    /// as changed via a plain missing-file check).
    Directory,
    /// A glob pattern, or any other name that can never resolve to one literal
    /// path. Never hashed directly — staleness comes from whatever step produces
    /// the files it matches, through the asset graph, not from the pattern string.
    Pattern,
    /// Not a filesystem path at all: a relational table or view identifier, the way
    /// SQL introspection reads a bare `CREATE OR REPLACE TABLE` target. Never hashed
    /// — staleness comes from the producing step's own config hash and downstream
    /// propagation.
    Table,
    /// A URL DuckDB reads or writes through one of its file systems (`https://`,
    /// `s3://`, `hf://`, and any other `scheme://`), named in the graph by the URL as
    /// written. Never hashed from disk and never checked as missing: freshness is
    /// checked against the source via `remote_freshness` (`ETag`/`Last-Modified` for
    /// HTTP(S), OpenDAL `stat()` ETag for S3), and a step keeps rerunning when no
    /// validator can be obtained.
    Remote,
}

impl AssetKind {
    /// Canonical lowercase name for this asset kind (`"file"`, `"directory"`,
    /// `"pattern"`, `"table"`, or `"remote"`).
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            AssetKind::File => "file",
            AssetKind::Directory => "directory",
            AssetKind::Pattern => "pattern",
            AssetKind::Table => "table",
            AssetKind::Remote => "remote",
        }
    }
}

/// True when `path` is a URL: an ASCII letter, then letters, digits, `+`, `-` or
/// `.`, then `://`. So `https://x.org/a.csv`, `s3://b/k/*.parquet` and `hf://datasets/x`
/// are remote, while `data/a.csv`, `C:\a.csv` and `://x` are not. `file://` counts as
/// remote too: arc never resolves the URL to a path, so forcing the step stale is the
/// only answer that cannot report a false "unchanged".
pub fn is_remote(path: &str) -> bool {
    let Some((scheme, _)) = path.split_once("://") else {
        return false;
    };
    let mut chars = scheme.chars();
    chars.next().is_some_and(|c| c.is_ascii_alphabetic())
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
}

/// The default for a `produces:`, `depends_on:` or `assets:` name with no operator
/// or SQL parser behind it to consult — a plain manifest string a human wrote, with
/// no type syntax available.
///
/// Decided on the three things such a string carries syntactically, and nothing else.
/// A `scheme://` prefix means it is a URL DuckDB reads through a file system, so the
/// name is a [`AssetKind::Remote`], and that wins over a glob in the same string. A
/// glob metacharacter means it can never resolve to one path, so the name is a
/// [`AssetKind::Pattern`]. A TRAILING path separator means it can never be a regular
/// file — `build/parts/` and `build/parts` name the same place, and only the first
/// spelling says which of the two it is — so the name is a [`AssetKind::Directory`].
/// Everything else is a file. Both rules read the string itself; neither enumerates
/// extensions and neither asks the filesystem.
///
/// The trailing separator used to fall through to [`AssetKind::File`], and the cost
/// was silent: `fs::read` on a directory errors, `runner::produced_artifact_hash`
/// withholds the hash, and the step re-runs on every run — for a `depends_on:`
/// entry with nothing on stderr, because `runner::missing_declared_produces`
/// reports the `produces:` side only.
///
/// **A separator-free `produces:` token is a path too, and for an ordering-edge
/// token such as `produces: [raw_tables]` that is a deliberate, loud cost.** There is no file at `<protocol dir>/raw_tables`, so
/// `fs::read` fails, `runner::produced_artifact_hash` returns `None`, the step is
/// stale on every run, and `runner::missing_declared_produces` names it on stderr
/// each time.
///
/// The alternative — reading a separator-free `produces:` name as [`AssetKind::Table`]
/// and dropping it out of the staleness path entirely — was built, driven and
/// withdrawn. It fabricates a false "unchanged": what the code can test is whether
/// arcform's introspection recorded the name, not whether the step's own work wrote
/// bytes under it, and those differ wherever a step writes through a path
/// introspection does not model — `ATTACH 'side.db'` inside a `sql:` step, or an
/// `assets:` override, which exists precisely for an asset arcform cannot discover.
/// A `side.db` declared that way could be truncated or deleted and the step still
/// reported `[skip: hash_clean]` at exit 0. A step that re-runs forever is expensive
/// and visible; a step certifying an artifact it can no longer read is neither.
/// `runner::tests::directory_assets::test_bare_produces_ordering_token_reruns_rather_than_settling`
/// and `tests/bare_produces_ordering_token.rs` pin that trade from both ends.
///
/// The failure mode when this lands on a name that is really a directory: `fs::read`
/// on a directory errors, which forces staleness exactly as a missing file does, so it
/// does not fabricate a false "unchanged" — the step re-runs on every run instead.
/// That is safe and it is expensive, and on the `depends_on:` side it is also
/// **silent**: nothing prints, because `missing_declared_produces` reports the
/// `produces:` side only.
pub fn default_kind_for_declared_name(raw: &str) -> AssetKind {
    if is_remote(raw) {
        AssetKind::Remote
    } else if raw.contains(['*', '?', '[']) {
        AssetKind::Pattern
    } else if raw.ends_with(['/', std::path::MAIN_SEPARATOR]) {
        AssetKind::Directory
    } else {
        AssetKind::File
    }
}

/// Whether two single-component path segments (either of which may contain glob wildcards
/// `*`, `?`, `[...]`) can match the same file name. Two patterns fail to meet when the fixed
/// text before the first wildcard, or after the last wildcard, cannot fit both (so `*.csv`
/// and `*.json`, or `foo*` and `bar*`, do not meet).
pub(crate) fn component_patterns_meet(a: &str, b: &str) -> bool {
    let wild = |s: &str| s.contains(['*', '?', '[']);
    let wa = wild(a);
    let wb = wild(b);
    if !wa && !wb {
        return a == b;
    }
    if !wa {
        return crate::runner::component_matches(b, a);
    }
    if !wb {
        return crate::runner::component_matches(a, b);
    }
    // Both carry wildcards. First check fixed prefixes before the first wildcard and
    // fixed suffixes after the last wildcard.
    fn prefix(s: &str) -> &str {
        &s[..s.find(['*', '?', '[']).unwrap_or(s.len())]
    }
    let pa = prefix(a);
    let pb = prefix(b);
    if !pa.starts_with(pb) && !pb.starts_with(pa) {
        return false;
    }
    fn suffix(s: &str) -> &str {
        let last_open = s.rfind(['*', '?', '[']);
        let last_close = s.rfind(']');
        match (last_open, last_close) {
            (Some(open), Some(close)) if close > open => &s[close + 1..],
            (Some(open), _) if s.as_bytes()[open] == b'[' => "",
            (Some(open), _) => &s[open + 1..],
            (None, _) => s,
        }
    }
    let sa = suffix(a);
    let sb = suffix(b);
    if !sa.ends_with(sb) && !sb.ends_with(sa) {
        return false;
    }
    // When neither uses `?` or `[`, exact `*`-pattern intersection decides.
    if !a.contains(['?', '[']) && !b.contains(['?', '[']) {
        fn meet_stars(a: &[char], b: &[char]) -> bool {
            match (a.first(), b.first()) {
                (None, None) => true,
                (Some('*'), _) => {
                    meet_stars(&a[1..], b) || (!b.is_empty() && meet_stars(a, &b[1..]))
                }
                (_, Some('*')) => {
                    meet_stars(a, &b[1..]) || (!a.is_empty() && meet_stars(&a[1..], b))
                }
                (Some(x), Some(y)) => x == y && meet_stars(&a[1..], &b[1..]),
                _ => false,
            }
        }
        let ca: Vec<char> = a.chars().collect();
        let cb: Vec<char> = b.chars().collect();
        return meet_stars(&ca, &cb);
    }
    true
}

/// Whether two paths, either of which may be a pattern, can name the same file or one a
/// folder the other is in. A `**` meets everything beneath it; two patterns in one
/// component meet only when [`component_patterns_meet`] allows it.
pub(crate) fn paths_meet(a: &str, b: &str) -> bool {
    a.split('/')
        .zip(b.split('/'))
        .take_while(|(a, b)| *a != "**" && *b != "**")
        .all(|(a, b)| component_patterns_meet(a, b))
}

#[cfg(test)]
mod tests {
    use super::*;

    // The ordering-token shape this repo's own examples ship, and the file-shaped
    // spellings an extension allowlist walked into from the other side (`tides_csv`
    // and `report_csv` in `examples/almanac`, and `cask_json`, which brewtrend's fetch
    // steps declared before they became `http_fetch` operators).
    // Each is a path here; beyond a glob metacharacter the spelling is not read.
    #[test]
    fn every_non_glob_name_is_a_path_on_both_sides() {
        for name in [
            "raw_tables",
            "license_cleared",
            "tides_csv",
            "cask_json",
            "output.parquet",
            "build/resolved.parquet",
            "./output.parquet",
            "external.csv",
        ] {
            assert_eq!(
                default_kind_for_declared_name(name),
                AssetKind::File,
                "{name} carries no glob metacharacter"
            );
        }
    }

    #[test]
    fn is_remote_reads_a_scheme_prefix() {
        for yes in [
            "https://x.org/a.csv",
            "s3://b/k/*.parquet",
            "hf://datasets/x",
            "file:///abs/a.csv",
        ] {
            assert!(is_remote(yes), "{yes}");
        }
        for no in ["data/a.csv", "/abs/a.csv", "C:\\a.csv", "file.csv", "://x"] {
            assert!(!is_remote(no), "{no}");
        }
    }

    #[test]
    fn a_url_is_remote_even_when_it_looks_like_a_glob() {
        for name in ["https://x.org/a.csv", "s3://b/*.parquet"] {
            assert_eq!(default_kind_for_declared_name(name), AssetKind::Remote);
        }
    }

    #[test]
    fn a_glob_is_a_pattern() {
        for name in ["build/ncen/*/REGISTRANT.tsv", "*.parquet", "x?.csv"] {
            assert_eq!(default_kind_for_declared_name(name), AssetKind::Pattern);
        }
    }

    // A name ending in a separator cannot be a regular file, and that is the whole
    // of the reasoning — nothing is enumerated and the filesystem is not asked.
    #[test]
    fn a_trailing_separator_is_a_directory() {
        for name in ["build/parts/", "build/", "data/ncen/2026q2/"] {
            assert_eq!(
                default_kind_for_declared_name(name),
                AssetKind::Directory,
                "{name} ends in a separator, so it cannot be a regular file"
            );
        }
    }

    // The rule reads the LAST character, not any separator: the same name without
    // its trailing slash stays a file, which is what keeps every existing
    // declaration on its current side.
    #[test]
    fn the_same_name_without_the_trailing_separator_stays_a_file() {
        for name in ["build/parts", "build", "data/ncen/2026q2"] {
            assert_eq!(default_kind_for_declared_name(name), AssetKind::File);
        }
    }

    // A glob wins over a trailing separator: `build/*/` can still match several
    // directories, so it is not one directory to hash.
    #[test]
    fn a_glob_with_a_trailing_separator_is_still_a_pattern() {
        assert_eq!(
            default_kind_for_declared_name("build/*/"),
            AssetKind::Pattern
        );
    }

    #[test]
    fn paths_meet_rejects_disjoint_fixed_prefixes_and_suffixes() {
        assert!(paths_meet(
            "build/companies/*.csv",
            "build/companies/acme.csv"
        ));
        assert!(paths_meet(
            "build/companies/*.csv",
            "build/companies/a*.csv"
        ));
        assert!(paths_meet("build/companies/*.csv", "build/companies"));
        assert!(paths_meet("build/files/*/**", "build/files/acme/data.csv"));
        assert!(!paths_meet(
            "build/companies/*.csv",
            "build/companies/*.json"
        ));
        assert!(!paths_meet(
            "build/companies/foo*.csv",
            "build/companies/bar*.csv"
        ));
        assert!(!paths_meet(
            "build/companies/[a-z]*.json",
            "build/companies/*.csv"
        ));
        assert!(!paths_meet(
            "build/companies/a?.json",
            "build/companies/b*.json"
        ));
        assert!(paths_meet(
            "build/companies/[a-z]*.csv",
            "build/companies/*.csv"
        ));
    }
}
