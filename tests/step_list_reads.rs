//! A reader of a Protocol's steps that misses the ones inside a block says nothing: a
//! command escapes the allow-list, or a secret isn't asked for. So each read of the
//! top-level list in arc's own source says why it means the entries as written and not the
//! steps inside them, in a `// top level: ` comment on its line or one of the three above.

use std::path::{Path, PathBuf};

/// What a comment that explains a read of the top-level list starts with.
const WHY: &str = "// top level: ";

/// Each read of the top-level step list in `source` that no comment explains, as
/// `file:line`. A read is a call of `top_level_steps` or `top_level_steps_mut`. The source
/// is read up to its unit tests, and a line that is itself a comment is not a read.
fn unexplained_reads(file: &str, source: &str) -> Vec<String> {
    let lines: Vec<&str> = source.lines().collect();
    let tests_start = (0..lines.len())
        .position(|at| opens_tests(&lines, at))
        .unwrap_or(lines.len());
    let is_read = |line: &str| {
        let code = line.trim_start();
        if code.starts_with("//") {
            return false;
        }
        ["top_level_steps(", "top_level_steps_mut("]
            .iter()
            .any(|call| {
                code.match_indices(call).any(|(at, _)| {
                    // The accessors' own definitions are not reads.
                    !code[..at].trim_end().ends_with("fn")
                })
            })
    };
    (0..tests_start)
        .filter(|at| is_read(lines[*at]))
        .filter(|at| {
            !lines[at.saturating_sub(3)..=*at]
                .iter()
                .any(|line| line.contains(WHY))
        })
        .map(|at| format!("{file}:{}", at + 1))
        .collect()
}

/// Whether line `at` of `lines` opens a module of unit tests: a `#[cfg(test)]`, or a
/// `#[cfg(all(test, …))]`, on the line before a `mod`.
fn opens_tests(lines: &[&str], at: usize) -> bool {
    let line = lines[at].trim();
    (line.starts_with("#[cfg(test)]") || line.starts_with("#[cfg(all(test"))
        && lines
            .get(at + 1)
            .is_some_and(|next| next.trim_start().starts_with("mod "))
}

/// The files and folders that hold the unit tests `source`, the file at `path`, keeps in
/// files of their own: `mod name;` under a `#[cfg(test)]` is `name.rs` or the folder
/// `name`, beside a `mod.rs`, `lib.rs` or `main.rs` and otherwise in the folder named as
/// the file is.
fn test_modules(path: &Path, source: &str) -> Vec<PathBuf> {
    let lines: Vec<&str> = source.lines().collect();
    let stem = path.file_stem().unwrap().to_string_lossy();
    let folder = if ["mod", "lib", "main"].contains(&stem.as_ref()) {
        path.parent().unwrap().to_path_buf()
    } else {
        path.with_extension("")
    };
    (0..lines.len())
        .filter(|at| opens_tests(&lines, *at))
        .filter_map(|at| {
            lines[at + 1]
                .trim()
                .strip_prefix("mod ")?
                .strip_suffix(';')
                .map(str::trim)
        })
        .flat_map(|name| [folder.join(format!("{name}.rs")), folder.join(name)])
        .collect()
}

/// Each `.rs` file under `dir`.
fn rust_files(dir: &Path, found: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).unwrap().flatten() {
        let path = entry.path();
        if path.is_dir() {
            rust_files(&path, found);
        } else if path.extension().is_some_and(|e| e == "rs") {
            found.push(path);
        }
    }
}

#[test]
fn every_read_of_the_top_level_list_says_why() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut files = Vec::new();
    rust_files(&root.join("src"), &mut files);
    files.sort();
    assert!(files.len() > 20, "arc's source was not found under src/");
    let sources: Vec<(PathBuf, String)> = files
        .into_iter()
        .map(|path| {
            let source = std::fs::read_to_string(&path).unwrap();
            (path, source)
        })
        .collect();
    // Unit tests kept in files of their own are tests wherever they sit.
    let tests: Vec<PathBuf> = sources
        .iter()
        .flat_map(|(path, source)| test_modules(path, source))
        .collect();
    assert!(
        tests.iter().any(|path| path.exists()),
        "no file of unit tests was found under src/"
    );
    let mut unexplained = Vec::new();
    for (path, source) in &sources {
        if tests.iter().any(|test| path.starts_with(test)) {
            continue;
        }
        let name = path
            .strip_prefix(root)
            .unwrap()
            .to_string_lossy()
            .into_owned();
        unexplained.extend(unexplained_reads(&name, source));
    }
    assert!(
        unexplained.is_empty(),
        "these read a Protocol's top-level steps and so miss the steps inside a block. Read \
         `leaves()` or `in_run_order()`, or say why the entries as written are meant in a \
         `{WHY}` comment on the line or one of the three above it:\n{}",
        unexplained.join("\n")
    );
}

#[test]
fn the_guard_catches_an_unexplained_read() {
    let one_line = "fn f(m: &Manifest) {\n    for step in m.top_level_steps() {}\n}\n";
    let split =
        "fn f(m: &Manifest) {\n    let n = m\n        .top_level_steps()\n        .len();\n}\n";
    assert_eq!(unexplained_reads("a.rs", one_line), ["a.rs:2"]);
    assert_eq!(unexplained_reads("a.rs", split), ["a.rs:3"]);

    let explained = |source: &str, before: &str| {
        source.replacen(
            before,
            &format!("    // top level: the entries as written are meant.\n{before}"),
            1,
        )
    };
    let one_line_explained = explained(one_line, "    for step");
    let split_explained = explained(split, "    let n = m");
    assert!(
        unexplained_reads("a.rs", &one_line_explained).is_empty(),
        "{one_line_explained}"
    );
    assert!(
        unexplained_reads("a.rs", &split_explained).is_empty(),
        "{split_explained}"
    );

    // A change of the list is a read of it too, and a comment too far above explains nothing.
    let changed = "fn f(m: &mut Manifest) {\n    m.top_level_steps_mut().clear();\n}\n";
    assert_eq!(unexplained_reads("a.rs", changed), ["a.rs:2"]);
    let far =
        "// top level: too far above.\n\n\n\nfn f(m: &Manifest) {\n    m.top_level_steps();\n}\n";
    assert_eq!(unexplained_reads("a.rs", far), ["a.rs:6"]);

    // The accessors themselves, a comment that names one, and a unit test are not reads.
    let not_reads = "/// See `top_level_steps()`.\npub fn top_level_steps(&self) -> &[Step] {\n    &self.steps\n}\n#[cfg(test)]\nmod tests {\n    fn t(m: &Manifest) {\n        m.top_level_steps();\n    }\n}\n";
    assert!(unexplained_reads("a.rs", not_reads).is_empty());

    // Unit tests in a file of their own are found from where the module is declared.
    let declares = "mod read;\n#[cfg(test)]\nmod tests;\n#[cfg(all(test, feature = \"x\"))]\nmod more_tests;\n";
    assert_eq!(
        test_modules(Path::new("src/runner.rs"), declares),
        [
            Path::new("src/runner/tests.rs"),
            Path::new("src/runner/tests"),
            Path::new("src/runner/more_tests.rs"),
            Path::new("src/runner/more_tests"),
        ]
    );
    assert_eq!(
        test_modules(Path::new("src/lake/mod.rs"), "#[cfg(test)]\nmod tests;\n")[0],
        Path::new("src/lake/tests.rs")
    );
}
