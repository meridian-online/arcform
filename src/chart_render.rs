//! Draws a chart or dashboard of a Protocol to PNG files, so whoever wrote it
//! can look at it: `arc chart render` and the `chart_render` tool.
//!
//! arc has no renderer. Brightfield draws the picture, through its headless
//! `export-png`, so what is looked at is what the user will see. The pictures
//! go under `build/.arcform/renders/`, which the ignore list arc writes beside
//! `arcform.yaml` already covers: they are for looking at, not part of the
//! Protocol, and each render replaces the last.

use std::fs;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Output, Stdio};

use crate::chart_check::{CHARTS_DIR, DASHBOARDS_DIR, PANELS_DIR};
use crate::error::Result;
use crate::manifest::MANIFEST_FILENAME;
use crate::record::refused;

/// Where the pictures go, relative to the Protocol's folder.
const RENDERS_DIR: &str = "build/.arcform/renders";

/// The Brightfield a render needs, as a refusal names it. v0.1.10 is the last
/// release whose `export-png` draws only `panels/` and only in light.
const NEEDED: &str = "a Brightfield release after v0.1.10";

/// The theme a picture is drawn in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Theme {
    Light,
    Dark,
}

impl Theme {
    /// Both, in the order they are drawn when none is asked for.
    pub(crate) const ALL: [Self; 2] = [Self::Light, Self::Dark];

    /// The word Brightfield's `--theme`, the file name and the result use.
    pub(crate) fn word(self) -> &'static str {
        match self {
            Self::Light => "light",
            Self::Dark => "dark",
        }
    }
}

/// What a render made.
#[derive(Debug)]
pub(crate) struct Rendered {
    /// Each picture's theme and absolute path, in the order asked for.
    pub(crate) pictures: Vec<(Theme, PathBuf)>,
    /// What Brightfield said while drawing, such as a mark it left out; each
    /// line once.
    pub(crate) warnings: Vec<String>,
}

/// The `brightfield` binary to run: `$BRIGHTFIELD_BIN` if set, else
/// `brightfield` on PATH.
fn brightfield_bin() -> String {
    std::env::var("BRIGHTFIELD_BIN")
        .ok()
        .filter(|bin| !bin.is_empty())
        .unwrap_or_else(|| "brightfield".to_string())
}

/// Draw the chart or dashboard at `rel` (`charts/<name>.yaml`,
/// `dashboards/<name>.yaml` or an older Protocol's `panels/<name>.yaml`) of the
/// Protocol in `dir`, once in each of `themes`.
///
/// Refused before Brightfield runs: a path that is none of those places or
/// leaves the folder through a link, a file that is not there, and a folder
/// with no `arcform.yaml`. An error too when Brightfield is missing or too old,
/// or could not draw the file, with what it said.
pub(crate) fn render_chart(dir: &Path, rel: &Path, themes: &[Theme]) -> Result<Rendered> {
    render_with(&brightfield_bin(), dir, rel, themes)
}

fn render_with(bin: &str, dir: &Path, rel: &Path, themes: &[Theme]) -> Result<Rendered> {
    let (folder, stem) = chart_place(rel).ok_or_else(|| {
        refused(format!(
            "{} is not a chart or dashboard; name one as charts/<name>.yaml or \
             dashboards/<name>.yaml",
            rel.display()
        ))
    })?;
    let root = match fs::canonicalize(dir) {
        Ok(root) if root.join(MANIFEST_FILENAME).is_file() => root,
        _ => {
            return Err(refused(format!(
                "{} holds no {MANIFEST_FILENAME}",
                dir.display()
            )));
        }
    };
    let source = root.join(folder).join(format!("{stem}.yaml"));
    crate::subflow::canonicalize_inside(&root, &source)?;
    if !source.is_file() {
        return Err(refused(format!(
            "{} has no {folder}/{stem}.yaml",
            dir.display()
        )));
    }
    require_themed_export(bin)?;

    let renders = crate::subflow::canonicalize_inside(&root, &root.join(RENDERS_DIR).join(folder))?;
    fs::create_dir_all(&renders)?;
    let mut rendered = Rendered {
        pictures: Vec::new(),
        warnings: Vec::new(),
    };
    let place = |theme: Theme| renders.join(format!("{stem}-{}.png", theme.word()));
    // Every theme asked for, before any is drawn: a render that fails partway
    // must not leave an earlier picture to be taken for its own.
    for &theme in themes {
        match fs::remove_file(place(theme)) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
            _ => {}
        }
    }
    for &theme in themes {
        let out = place(theme);
        let output = run(
            Command::new(bin)
                .arg("export-png")
                .arg(&root)
                .arg(format!("{folder}/{stem}.yaml"))
                .arg("--out")
                .arg(&out)
                // One device pixel to a logical one: enough to read, and small
                // enough to hand back over MCP.
                .args(["--scale", "1", "--theme", theme.word()]),
            bin,
        )?;
        let said = String::from_utf8_lossy(&output.stderr);
        if !output.status.success() {
            return Err(refused(format!(
                "Brightfield could not draw {folder}/{stem}.yaml in {} ({}): {}",
                theme.word(),
                output.status,
                said.trim()
            )));
        }
        if !out.is_file() {
            return Err(refused(format!(
                "Brightfield reported success but wrote no picture at {}",
                out.display()
            )));
        }
        for line in said.lines().map(str::trim).filter(|l| !l.is_empty()) {
            if !rendered.warnings.iter().any(|w| w == line) {
                rendered.warnings.push(line.to_string());
            }
        }
        rendered.pictures.push((theme, out));
    }
    Ok(rendered)
}

/// The folder and the name without `.yaml` of a chart, dashboard or old panel
/// at `rel`; none for any other path.
fn chart_place(rel: &Path) -> Option<(&'static str, &str)> {
    let parts: Option<Vec<&str>> = rel
        .components()
        .filter(|c| !matches!(c, Component::CurDir))
        .map(|c| match c {
            Component::Normal(part) => part.to_str(),
            _ => None,
        })
        .collect();
    let Some([folder, file]) = parts.as_deref() else {
        return None;
    };
    let folder = [CHARTS_DIR, DASHBOARDS_DIR, PANELS_DIR]
        .into_iter()
        .find(|known| known == folder)?;
    let stem = file.strip_suffix(".yaml").filter(|stem| !stem.is_empty())?;
    Some((folder, stem))
}

/// Refuse a Brightfield whose `export-png` takes no `--theme`. Its help is read
/// rather than its version, because a build between releases keeps the last
/// release's number; the change that added `--theme` came after the one that
/// drew `charts/` and `dashboards/`, so it stands for both.
fn require_themed_export(bin: &str) -> Result<()> {
    let output = run(Command::new(bin).arg("--help"), bin)?;
    if String::from_utf8_lossy(&output.stdout)
        .lines()
        .any(|line| line.contains("export-png") && line.contains("--theme"))
    {
        return Ok(());
    }
    Err(refused(format!(
        "`{bin}` cannot draw charts and dashboards in light and dark; rendering needs {NEEDED}. \
         Upgrade Brightfield, or set BRIGHTFIELD_BIN to a newer one"
    )))
}

fn run(command: &mut Command, bin: &str) -> Result<Output> {
    command.stdin(Stdio::null()).output().map_err(|e| {
        refused(format!(
            "could not run `{bin}`: {e}. Brightfield draws the picture; install {NEEDED}, or set \
             BRIGHTFIELD_BIN to its binary"
        ))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_chart_dashboard_or_old_panel_has_a_place() {
        for (path, place) in [
            ("charts/a.yaml", Some(("charts", "a"))),
            ("./dashboards/b.yaml", Some(("dashboards", "b"))),
            ("panels/c.yaml", Some(("panels", "c"))),
            ("charts/.yaml", None),
            ("charts/a.yml", None),
            ("charts/x/a.yaml", None),
            ("charts/../arcform.yaml", None),
            ("/charts/a.yaml", None),
            ("models/a.yaml", None),
            ("a.yaml", None),
        ] {
            assert_eq!(chart_place(Path::new(path)), place, "{path}");
        }
    }
}
