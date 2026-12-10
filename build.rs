//! Embeds the agent skills under `skills/` into the binary, so `arc skills install` writes the
//! skills of the arc version that is running rather than whatever happens to be on disk.
//!
//! Only skill folders are embedded: each directory directly under `skills/` that holds a
//! `SKILL.md`, with every file beneath it except hidden ones (a stray `.DS_Store`). The
//! maintainer's `skills/README.md` is not a skill and stays out. The result is
//! `$OUT_DIR/skills.rs`, a `static SKILLS: &[(&str, &[u8])]` of `<skill>/<path>` and bytes,
//! sorted by path, which `src/skills.rs` includes.
//!
//! It also passes one linker flag for `bundled-duckdb` on Linux; see `link_bundled_duckdb`,
//! and names the commit arc is built from; see `build_commit`.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

fn main() {
    link_bundled_duckdb();
    build_commit();

    let root = PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").unwrap()).join("skills");
    // A directory here makes Cargo rerun this script when anything beneath it changes.
    println!("cargo:rerun-if-changed=skills");

    let mut files = Vec::new();
    if root.is_dir() {
        let mut skills: Vec<PathBuf> = fs::read_dir(&root)
            .expect("read skills/")
            .map(|e| e.expect("read skills/ entry").path())
            .filter(|p| p.join("SKILL.md").is_file() && !hidden(p))
            .collect();
        skills.sort();
        for skill in skills {
            walk(&root, &skill, &mut files);
        }
    }
    files.sort();

    let mut out = String::from("pub static SKILLS: &[(&str, &[u8])] = &[\n");
    for (rel, abs) in &files {
        out.push_str(&format!("    ({rel:?}, include_bytes!({abs:?})),\n"));
    }
    out.push_str("];\n");

    let dest = PathBuf::from(std::env::var_os("OUT_DIR").unwrap()).join("skills.rs");
    fs::write(dest, out).expect("write skills.rs");
}

// With `bundled-duckdb`, libduckdb-sys links DuckDB's static-extension autoregister
// archive whole-archive, after libduckdb itself. That archive calls
// `duckdb_register_static_extensions`, which libduckdb defines and nothing before it
// references. GNU ld resolves archives in command-line order, so by the time it reads
// the call it has already passed over the definition, and the link fails with an
// undefined reference. rust-lld (the default linker for x86_64 Linux) and macOS's ld
// look back and link it; GNU ld, the default for aarch64 Linux, does not. Naming the
// symbol undefined up front makes GNU ld pull the definition in when it reads
// libduckdb. `-u` is harmless to a linker that needs no help. Applies to arc's own
// binaries and tests; a crate that links this library with `bundled-duckdb` on Linux
// needs the same flag until libduckdb-sys orders the archives itself.
fn link_bundled_duckdb() {
    let bundled = std::env::var_os("CARGO_FEATURE_BUNDLED_DUCKDB").is_some();
    let linux = std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("linux");
    if bundled && linux {
        println!("cargo::rustc-link-arg=-Wl,-u,duckdb_register_static_extensions");
    }
}

/// The paths whose contents go into the binary: the source, the skills, the operator scripts
/// `src/operator.rs` embeds with `include_str!`, and the files that set how it is built. A
/// change under one of them reruns this script, so the `-dirty` mark follows an edit to any
/// of them as well as a new commit. `tests/build_commit.rs` holds the same list.
const BUILT_FROM: &[&str] = &[
    "src",
    "skills",
    "operators",
    "Cargo.toml",
    "Cargo.lock",
    "build.rs",
];

/// Sets `ARCFORM_BUILD_COMMIT` to the full commit arc is built from, with `-dirty` when a
/// path in `BUILT_FROM` differs from that commit, and `ARCFORM_VERSION_LINE` to what
/// `arc --version` prints after `arc `: the crate version, then the commit's first 12
/// characters in brackets. Both are always set, the commit empty when it is unknown, so a
/// variable of the same name in the builder's environment never stands in for it.
///
/// The commit comes from git when the package directory is the top of a git working tree
/// (a clone, a worktree, or Cargo's checkout of a git dependency), and otherwise from the
/// `.cargo_vcs_info.json` Cargo writes into a packaged crate. A package directory inside
/// some other repository (a vendored copy) is not the top of its tree, so that repository's
/// commit is never taken for arc's. A build from copied files with neither, such as the
/// runner image's, passes the commit in `ARCFORM_SOURCE_COMMIT`, read only then and only
/// when it is a full commit (40 hex characters, optionally followed by `-dirty`).
fn build_commit() {
    let manifest_dir = PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").unwrap());
    println!("cargo:rerun-if-env-changed=ARCFORM_SOURCE_COMMIT");
    let commit = git_commit(&manifest_dir)
        .or_else(|| packaged_commit(&manifest_dir))
        .or_else(|| {
            std::env::var("ARCFORM_SOURCE_COMMIT")
                .ok()
                .filter(|c| is_commit(c.strip_suffix("-dirty").unwrap_or(c)))
        })
        .unwrap_or_default();
    let version = std::env::var("CARGO_PKG_VERSION").unwrap();
    let line = if commit.is_empty() {
        version
    } else {
        let short: String = commit.chars().take(12).collect();
        let dirty = if commit.ends_with("-dirty") {
            "-dirty"
        } else {
            ""
        };
        format!("{version} ({short}{dirty})")
    };
    println!("cargo:rustc-env=ARCFORM_BUILD_COMMIT={commit}");
    println!("cargo:rustc-env=ARCFORM_VERSION_LINE={line}");
}

/// A full SHA-1 commit id: 40 hex characters.
fn is_commit(s: &str) -> bool {
    s.len() == 40 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

fn git(dir: &Path, args: &[&str]) -> Option<String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    Some(String::from_utf8(out.stdout).ok()?.trim().to_string())
}

fn git_commit(dir: &Path) -> Option<String> {
    let top = PathBuf::from(git(dir, &["rev-parse", "--show-toplevel"])?);
    if fs::canonicalize(&top).ok()? != fs::canonicalize(dir).ok()? {
        return None;
    }
    let sha = git(dir, &["rev-parse", "--verify", "HEAD"])?;
    if !is_commit(&sha) {
        return None;
    }
    // Rerun when HEAD moves (a checkout, a commit, a reset), when the branch it names moves,
    // when refs are packed, when the index changes, and when a built path is edited. Cargo
    // takes a path that does not exist as changed on every build, so a missing one is
    // watched through the nearest folder above it that exists: a branch held only in
    // `packed-refs` gets its own file there when it next moves. A missing `packed-refs` is
    // left unwatched rather than watched through the whole git folder, which every fetch
    // touches: refs are packed only by moving loose refs, whose folder is watched.
    let mut watch = vec![("HEAD".to_string(), false), ("index".into(), false)];
    watch.push(("packed-refs".into(), true));
    if let Some(head_ref) = git(dir, &["symbolic-ref", "-q", "HEAD"]) {
        watch.push((head_ref, false));
    }
    for (name, only_if_present) in watch {
        if let Some(path) = git(dir, &["rev-parse", "--git-path", &name]) {
            let path = if Path::new(&path).is_absolute() {
                PathBuf::from(path)
            } else {
                dir.join(path)
            };
            let existing = if only_if_present {
                path.exists().then_some(path.as_path())
            } else {
                path.ancestors().find(|p| p.exists())
            };
            if let Some(existing) = existing {
                println!("cargo:rerun-if-changed={}", existing.display());
            }
        }
    }
    for path in BUILT_FROM {
        if dir.join(path).exists() {
            println!("cargo:rerun-if-changed={path}");
        }
    }
    let mut status = vec!["status", "--porcelain", "--"];
    status.extend(BUILT_FROM);
    let dirty = !git(dir, &status)?.is_empty();
    Some(if dirty { format!("{sha}-dirty") } else { sha })
}

/// `git.sha1` (and `git.dirty`) from the `.cargo_vcs_info.json` that `cargo package` writes.
fn packaged_commit(dir: &Path) -> Option<String> {
    let text = fs::read_to_string(dir.join(".cargo_vcs_info.json")).ok()?;
    println!("cargo:rerun-if-changed=.cargo_vcs_info.json");
    let sha = json_string_after(&text, "\"sha1\"")?;
    if !is_commit(&sha) {
        return None;
    }
    let dirty = text.split_once("\"dirty\"").is_some_and(|(_, rest)| {
        rest.trim_start()
            .trim_start_matches(':')
            .trim_start()
            .starts_with("true")
    });
    Some(if dirty { format!("{sha}-dirty") } else { sha })
}

/// The string value after `key` in a small, flat-enough JSON text, without a JSON parser:
/// a build script's dependencies would be compiled into every build of arc.
fn json_string_after(text: &str, key: &str) -> Option<String> {
    let rest = text
        .split_once(key)?
        .1
        .trim_start()
        .strip_prefix(':')?
        .trim_start();
    let rest = rest.strip_prefix('"')?;
    Some(rest[..rest.find('"')?].to_string())
}

fn hidden(path: &Path) -> bool {
    path.file_name()
        .is_some_and(|n| n.to_string_lossy().starts_with('.'))
}

/// Every non-hidden file beneath `dir`, as (path relative to `root` with `/` separators,
/// absolute path).
fn walk(root: &Path, dir: &Path, files: &mut Vec<(String, String)>) {
    for entry in fs::read_dir(dir).expect("read a skill folder") {
        let path = entry.expect("read a skill folder entry").path();
        if hidden(&path) {
            continue;
        }
        if path.is_dir() {
            walk(root, &path, files);
        } else {
            let rel = path
                .strip_prefix(root)
                .expect("under skills/")
                .components()
                .map(|c| c.as_os_str().to_string_lossy().into_owned())
                .collect::<Vec<_>>()
                .join("/");
            files.push((rel, path.to_string_lossy().into_owned()));
        }
    }
}
