//! Who made a version: the author each line of a Protocol's version log names
//! beside the way arc was reached.
//!
//! The way ([`HistoryWay`](crate::history::HistoryWay)) says which door a
//! version came through: `terminal`, `mcp`, or a caller's own word such as
//! `app`. The author says who came through it, so a colleague reading a
//! Protocol's versions tells an agent's change from the explorer's by name.
//!
//! # Where the name comes from
//!
//! A store handle carries an author as it carries a way
//! ([`LocalHistory::authored_by`](crate::history::LocalHistory::authored_by)),
//! and [`HistoryAuthor::resolve`] finds the one a process records under, first
//! found first:
//!
//! 1. the name declared on the command line, `arc --author <NAME>`;
//! 2. the name in [`AUTHOR_ENV`], `ARCFORM_AUTHOR`, when set and not empty;
//! 3. the name the client of `arc mcp` gives for itself in the `initialize`
//!    handshake, its `clientInfo.name`, so an agent is named without being
//!    told to declare itself;
//! 4. the explorer's name, the `author` setting in arc's configuration file
//!    ([`config_path`]), which the command line reads and an app that embeds
//!    arc reads and sets ([`configured_author`], [`set_configured_author`]), so
//!    a person is one author in the app and in their terminal;
//! 5. the machine's account name, from `USER`, `USERNAME` or `LOGNAME`.
//!
//! A declaration beats the handshake, and both beat the configuration: an agent
//! that reaches arc under the explorer's account still reads as the agent when
//! it says who it is. A version nothing declared an author for carries the
//! account name, so an agent that declares nothing under a person's account
//! reads as that person. When none of the five gives a name, the line names no
//! author.
//!
//! # What a name may be
//!
//! An author is a name, not a word: spaces and letters outside ASCII are
//! fine. It is trimmed, and it must then hold between 1 and
//! [`AUTHOR_MAX_CHARS`] characters, none of them a control character. A
//! declared name or a configured one that breaks the rule is refused, saying
//! where it came from; a handshake's or an account's name that breaks it is
//! passed over for the next.
//!
//! # The configuration file
//!
//! `$ARCFORM_CONFIG` when set and not empty, else `~/.arcform/config.yaml`: a
//! YAML mapping whose `author` key holds the name. A missing file sets
//! nothing. Setting the name keeps every other key the file holds.

use std::path::{Path, PathBuf};

use crate::error::{Error, Result};

/// Declares the author of every version the process writes, as `--author` does on
/// the command line. Unset or empty, it declares nothing.
pub const AUTHOR_ENV: &str = "ARCFORM_AUTHOR";

/// Overrides where arc's configuration file is; without it the file is
/// `~/.arcform/config.yaml`.
pub const CONFIG_ENV: &str = "ARCFORM_CONFIG";

/// The most characters an author's name may hold.
pub const AUTHOR_MAX_CHARS: usize = 64;

/// The configuration key that holds the explorer's name.
const AUTHOR_KEY: &str = "author";

/// The variables the machine's account name is read from, first set first.
const ACCOUNT_VARS: [&str; 3] = ["USER", "USERNAME", "LOGNAME"];

/// Who made a version: a person's name or the name an agent gives itself.
/// Trimmed, 1 to [`AUTHOR_MAX_CHARS`] characters, with no control character;
/// anything else cannot be constructed. Plain data, like the other history
/// values.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistoryAuthor(String);

impl HistoryAuthor {
    /// The author named `name`, trimmed. Refused with [`Error::HistoryAuthor`]
    /// when nothing is left after trimming, when more than
    /// [`AUTHOR_MAX_CHARS`] characters are, or when one is a control character.
    pub fn new(name: &str) -> Result<Self> {
        let trimmed = name.trim();
        match name_fault(trimmed) {
            Some(detail) => Err(Error::HistoryAuthor {
                author: name.to_string(),
                detail,
            }),
            None => Ok(HistoryAuthor(trimmed.to_string())),
        }
    }

    /// The name as a version's line writes it.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The author a process records under, found in the order the module docs
    /// give: `declared` (a command line's `--author`), [`AUTHOR_ENV`],
    /// `handshake` (the name an `arc mcp` client gave), the configuration's
    /// `author`, then the machine's account name. `Ok(None)` when none of them
    /// names one.
    ///
    /// Refused when `declared`, the variable or the configuration names an
    /// author [`new`](Self::new) refuses, or when the configuration file exists
    /// and cannot be read as YAML: a name a person set is never passed over
    /// without saying so.
    pub fn resolve(declared: Option<&str>, handshake: Option<&str>) -> Result<Option<Self>> {
        resolve_from(Sources {
            declared,
            env: std::env::var(AUTHOR_ENV).ok().as_deref(),
            handshake,
            config: config_path().as_deref(),
            account: account_name().as_deref(),
        })
    }
}

/// Why `name`, already trimmed, cannot be an author, or `None` when it can.
fn name_fault(name: &str) -> Option<String> {
    if name.is_empty() {
        return Some("an author is a name, and this is empty".to_string());
    }
    if let Some(c) = name.chars().find(|c| c.is_control()) {
        return Some(format!("{c:?} is a control character"));
    }
    if name.chars().count() > AUTHOR_MAX_CHARS {
        return Some(format!(
            "an author is at most {AUTHOR_MAX_CHARS} characters"
        ));
    }
    None
}

/// Everything [`HistoryAuthor::resolve`] reads, passed in so a test sets each.
#[derive(Clone, Copy)]
struct Sources<'a> {
    declared: Option<&'a str>,
    env: Option<&'a str>,
    handshake: Option<&'a str>,
    config: Option<&'a Path>,
    account: Option<&'a str>,
}

fn resolve_from(sources: Sources<'_>) -> Result<Option<HistoryAuthor>> {
    if let Some(name) = sources.declared {
        return HistoryAuthor::new(name)
            .map(Some)
            .map_err(|e| from_source(e, "--author names it"));
    }
    if let Some(name) = sources.env.filter(|name| !name.is_empty()) {
        return HistoryAuthor::new(name)
            .map(Some)
            .map_err(|e| from_source(e, &format!("{AUTHOR_ENV} is set to it")));
    }
    if let Some(author) = sources
        .handshake
        .and_then(|name| HistoryAuthor::new(name).ok())
    {
        return Ok(Some(author));
    }
    if let Some(path) = sources.config
        && let Some(author) = read_author(path)?
    {
        return Ok(Some(author));
    }
    Ok(sources
        .account
        .and_then(|name| HistoryAuthor::new(name).ok()))
}

/// `error`, an author refused, with where the name came from before why.
fn from_source(error: Error, source: &str) -> Error {
    match error {
        Error::HistoryAuthor { author, detail } => Error::HistoryAuthor {
            author,
            detail: format!("{source}; {detail}"),
        },
        other => other,
    }
}

/// The machine's account name: the first of `USER`, `USERNAME` and `LOGNAME`
/// that is set and not empty.
fn account_name() -> Option<String> {
    ACCOUNT_VARS
        .iter()
        .filter_map(|var| std::env::var(var).ok())
        .find(|name| !name.trim().is_empty())
}

// ------------------------------------------------------------ the configuration

/// Where arc's configuration file is: `$ARCFORM_CONFIG` when set and not
/// empty, else `~/.arcform/config.yaml`. `None` when neither resolves.
pub fn config_path() -> Option<PathBuf> {
    resolve_config_path(std::env::var_os(CONFIG_ENV), dirs::home_dir())
}

fn resolve_config_path(env: Option<std::ffi::OsString>, home: Option<PathBuf>) -> Option<PathBuf> {
    if let Some(path) = env
        && !path.is_empty()
    {
        return Some(PathBuf::from(path));
    }
    home.map(|home| home.join(".arcform").join("config.yaml"))
}

/// The explorer's name, the `author` arc's configuration file sets, or
/// `Ok(None)` when the file, or its `author`, is absent. Refused as
/// [`HistoryAuthor::resolve`] says.
pub fn configured_author() -> Result<Option<HistoryAuthor>> {
    match config_path() {
        Some(path) => read_author(&path),
        None => Ok(None),
    }
}

/// Set the explorer's name in arc's configuration file to `author`, or remove it
/// with `None`, keeping every other key the file holds. The file and its
/// directory are made when absent, and the file is replaced in one atomic
/// write. Refused when the configuration file's place cannot be resolved, or
/// when the file exists and is not a YAML mapping.
pub fn set_configured_author(author: Option<&HistoryAuthor>) -> Result<()> {
    let path = config_path().ok_or_else(|| Error::Config {
        path: PathBuf::from("~/.arcform/config.yaml"),
        detail: format!("no home directory, and {CONFIG_ENV} is not set"),
    })?;
    write_author(&path, author)
}

/// The configuration at `path` as a mapping: empty when the file is absent or
/// holds nothing.
fn read_config(path: &Path) -> Result<serde_yaml::Mapping> {
    let refuse = |detail: String| Error::Config {
        path: path.to_path_buf(),
        detail,
    };
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok(serde_yaml::Mapping::new());
        }
        Err(e) => return Err(refuse(e.to_string())),
    };
    match serde_yaml::from_str::<serde_yaml::Value>(&text) {
        Ok(serde_yaml::Value::Mapping(map)) => Ok(map),
        Ok(serde_yaml::Value::Null) => Ok(serde_yaml::Mapping::new()),
        Ok(_) => Err(refuse(
            "the file is not a YAML mapping of settings".to_string(),
        )),
        Err(e) => Err(refuse(e.to_string())),
    }
}

fn read_author(path: &Path) -> Result<Option<HistoryAuthor>> {
    let config = read_config(path)?;
    let refuse = |detail: String| Error::Config {
        path: path.to_path_buf(),
        detail,
    };
    match config.get(AUTHOR_KEY) {
        None | Some(serde_yaml::Value::Null) => Ok(None),
        Some(serde_yaml::Value::String(name)) => {
            HistoryAuthor::new(name).map(Some).map_err(|e| match e {
                Error::HistoryAuthor { author, detail } => {
                    refuse(format!("`{AUTHOR_KEY}` is {author:?}: {detail}"))
                }
                other => other,
            })
        }
        Some(_) => Err(refuse(format!("`{AUTHOR_KEY}` is not a name"))),
    }
}

fn write_author(path: &Path, author: Option<&HistoryAuthor>) -> Result<()> {
    let mut config = read_config(path)?;
    let key = serde_yaml::Value::String(AUTHOR_KEY.to_string());
    match author {
        Some(author) => {
            config.insert(key, serde_yaml::Value::String(author.as_str().to_string()));
        }
        None => {
            config.remove(&key);
        }
    }
    let text = serde_yaml::to_string(&config).map_err(|e| Error::Config {
        path: path.to_path_buf(),
        detail: e.to_string(),
    })?;
    if let Some(dir) = path.parent().filter(|dir| !dir.as_os_str().is_empty()) {
        std::fs::create_dir_all(dir)?;
    }
    crate::edit::write_atomic(path, text.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sources<'a>() -> Sources<'a> {
        Sources {
            declared: None,
            env: None,
            handshake: None,
            config: None,
            account: None,
        }
    }

    fn name(found: Result<Option<HistoryAuthor>>) -> Option<String> {
        found.unwrap().map(|a| a.as_str().to_string())
    }

    #[test]
    fn a_name_is_trimmed_and_may_hold_spaces_and_letters_outside_ascii() {
        let author = HistoryAuthor::new("  Zoë Brontë ").unwrap();
        assert_eq!(author.as_str(), "Zoë Brontë");
    }

    #[test]
    fn an_empty_long_or_control_bearing_name_is_refused() {
        for bad in [
            "",
            "   ",
            "a\nb",
            "tab\there",
            &"x".repeat(AUTHOR_MAX_CHARS + 1),
        ] {
            assert!(
                matches!(HistoryAuthor::new(bad), Err(Error::HistoryAuthor { .. })),
                "{bad:?} should be refused"
            );
        }
        assert!(HistoryAuthor::new(&"é".repeat(AUTHOR_MAX_CHARS)).is_ok());
    }

    #[test]
    fn each_source_beats_the_ones_after_it() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("config.yaml");
        std::fs::write(&config, "author: Ana Rivera\n").unwrap();
        let all = Sources {
            declared: Some("flagged"),
            env: Some("from-env"),
            handshake: Some("claude-code"),
            config: Some(&config),
            account: Some("hugh"),
        };
        assert_eq!(name(resolve_from(all)).as_deref(), Some("flagged"));
        let no_flag = Sources {
            declared: None,
            ..all
        };
        assert_eq!(name(resolve_from(no_flag)).as_deref(), Some("from-env"));
        let no_env = Sources {
            env: None,
            ..no_flag
        };
        assert_eq!(name(resolve_from(no_env)).as_deref(), Some("claude-code"));
        let no_handshake = Sources {
            handshake: None,
            ..no_env
        };
        assert_eq!(
            name(resolve_from(no_handshake)).as_deref(),
            Some("Ana Rivera")
        );
        let no_config = Sources {
            config: None,
            ..no_handshake
        };
        assert_eq!(name(resolve_from(no_config)).as_deref(), Some("hugh"));
        assert_eq!(name(resolve_from(sources())), None);
    }

    #[test]
    fn an_empty_variable_declares_nothing() {
        let found = resolve_from(Sources {
            env: Some(""),
            account: Some("hugh"),
            ..sources()
        });
        assert_eq!(name(found).as_deref(), Some("hugh"));
    }

    #[test]
    fn a_bad_declared_name_is_refused_saying_where_it_came_from() {
        let flagged = resolve_from(Sources {
            declared: Some(""),
            account: Some("hugh"),
            ..sources()
        })
        .unwrap_err()
        .to_string();
        assert!(flagged.contains("--author"), "{flagged}");
        let env = resolve_from(Sources {
            env: Some("a\nb"),
            account: Some("hugh"),
            ..sources()
        })
        .unwrap_err()
        .to_string();
        assert!(env.contains(AUTHOR_ENV), "{env}");
    }

    #[test]
    fn a_bad_handshake_or_account_name_is_passed_over() {
        let found = resolve_from(Sources {
            handshake: Some("\u{7}"),
            account: Some("hugh"),
            ..sources()
        });
        assert_eq!(name(found).as_deref(), Some("hugh"));
        let none = resolve_from(Sources {
            account: Some(" "),
            ..sources()
        });
        assert_eq!(name(none), None);
    }

    #[test]
    fn a_configuration_without_an_author_falls_to_the_account() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("config.yaml");
        std::fs::write(&config, "other: 1\n").unwrap();
        let found = resolve_from(Sources {
            config: Some(&config),
            account: Some("hugh"),
            ..sources()
        });
        assert_eq!(name(found).as_deref(), Some("hugh"));
        let missing = dir.path().join("absent.yaml");
        let found = resolve_from(Sources {
            config: Some(&missing),
            account: Some("hugh"),
            ..sources()
        });
        assert_eq!(name(found).as_deref(), Some("hugh"));
    }

    #[test]
    fn a_configuration_that_does_not_read_is_refused_naming_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("config.yaml");
        for text in ["author: [1, 2]\n", "- a list\n", "author: \"\"\n", "{"] {
            std::fs::write(&config, text).unwrap();
            let err = resolve_from(Sources {
                config: Some(&config),
                account: Some("hugh"),
                ..sources()
            })
            .unwrap_err();
            assert!(matches!(err, Error::Config { .. }), "{text:?}: {err}");
            assert!(err.to_string().contains("config.yaml"), "{err}");
        }
    }

    #[test]
    fn setting_the_author_keeps_the_other_settings() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("nested").join("config.yaml");
        write_author(&config, Some(&HistoryAuthor::new("Ana").unwrap())).unwrap();
        assert_eq!(read_author(&config).unwrap().unwrap().as_str(), "Ana");

        std::fs::write(&config, "author: Ana\ntheme: dark\n").unwrap();
        write_author(&config, Some(&HistoryAuthor::new("Ana Rivera").unwrap())).unwrap();
        let text = std::fs::read_to_string(&config).unwrap();
        assert!(text.contains("theme: dark"), "{text}");
        assert_eq!(
            read_author(&config).unwrap().unwrap().as_str(),
            "Ana Rivera"
        );

        write_author(&config, None).unwrap();
        assert_eq!(read_author(&config).unwrap(), None);
        let text = std::fs::read_to_string(&config).unwrap();
        assert!(text.contains("theme: dark"), "{text}");
    }

    #[test]
    fn the_configuration_lives_under_the_home_unless_the_variable_moves_it() {
        assert_eq!(
            resolve_config_path(None, Some(PathBuf::from("/home/a"))),
            Some(PathBuf::from("/home/a/.arcform/config.yaml"))
        );
        assert_eq!(
            resolve_config_path(Some("".into()), Some(PathBuf::from("/home/a"))),
            Some(PathBuf::from("/home/a/.arcform/config.yaml"))
        );
        assert_eq!(
            resolve_config_path(Some("/etc/arc.yaml".into()), Some(PathBuf::from("/home/a"))),
            Some(PathBuf::from("/etc/arc.yaml"))
        );
        assert_eq!(resolve_config_path(None, None), None);
    }
}
