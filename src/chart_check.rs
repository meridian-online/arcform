//! Check a Protocol's charts and dashboards against what the Protocol makes.
//!
//! A chart is a Mosaic spec holding one plot, at `charts/<name>.yaml`. A
//! dashboard, at `dashboards/<name>.yaml`, arranges charts by name (a layout
//! entry `chart: <name>` inside `hconcat:` or `vconcat:` names
//! `charts/<name>.yaml`) and may hold plots written into its own file. A
//! Protocol written before the two folders kept its charts under `panels/`;
//! those files are read as dashboards. `panels/` is otherwise kept for the
//! Panel, a dashboard that ends in an action, and arc writes nothing there.
//!
//! Each mark under `plot` reads a table through `data: {from: T}` and binds
//! columns of it to channels (`x: count`). `T` is either a key of the file's
//! own top-level `data:` (inline rows; for a dashboard, also those of a chart it
//! names) or a table in the Protocol's database, and a channel written as a
//! bare string names a column of it. This module reports a mark that reads a
//! table or a column the Protocol does not make, and a dashboard that names a
//! chart with no file, and nothing else: an object channel (an expression or an
//! aggregate) is not looked into.
//!
//! Once the database exists the tables and columns are read from it, read-only. Before
//! the first run there is no database, so a table is checked against the relations
//! the asset graph says the steps produce (one step can make several), and columns
//! are not checked.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};

use serde_yaml::Value;

use crate::error::{Error, Result};

/// The channels a Mosaic mark binds data to, from the `ChannelName` enum of the
/// Mosaic JSON schema Brightfield vendors (`brightfield-spec/vendor/mosaic-schema/
/// v0.24.2.json`). `symbol` and `ariaLabel` are left out: a bare string there is
/// usually a literal (`symbol: circle`), not a column.
const CHANNELS: [&str; 28] = [
    "fill",
    "fillOpacity",
    "fontSize",
    "fx",
    "fy",
    "geometry",
    "height",
    "href",
    "length",
    "opacity",
    "path",
    "r",
    "rotate",
    "src",
    "stroke",
    "strokeOpacity",
    "strokeWidth",
    "text",
    "title",
    "weight",
    "width",
    "x",
    "x1",
    "x2",
    "y",
    "y1",
    "y2",
    "z",
];

/// The channels where a bare string may be a CSS colour rather than a column.
const COLOUR_CHANNELS: [&str; 2] = ["fill", "stroke"];

/// The CSS named colours (CSS Color Level 4, section 6.1), plus `none`, `transparent` and
/// `currentcolor` (valid paint values, not colours), lowercased. A fixed standard, so it does not go stale.
const COLOUR_NAMES: [&str; 151] = [
    "aliceblue",
    "antiquewhite",
    "aqua",
    "aquamarine",
    "azure",
    "beige",
    "bisque",
    "black",
    "blanchedalmond",
    "blue",
    "blueviolet",
    "brown",
    "burlywood",
    "cadetblue",
    "chartreuse",
    "chocolate",
    "coral",
    "cornflowerblue",
    "cornsilk",
    "crimson",
    "cyan",
    "darkblue",
    "darkcyan",
    "darkgoldenrod",
    "darkgray",
    "darkgreen",
    "darkgrey",
    "darkkhaki",
    "darkmagenta",
    "darkolivegreen",
    "darkorange",
    "darkorchid",
    "darkred",
    "darksalmon",
    "darkseagreen",
    "darkslateblue",
    "darkslategray",
    "darkslategrey",
    "darkturquoise",
    "darkviolet",
    "deeppink",
    "deepskyblue",
    "dimgray",
    "dimgrey",
    "dodgerblue",
    "firebrick",
    "floralwhite",
    "forestgreen",
    "fuchsia",
    "gainsboro",
    "ghostwhite",
    "gold",
    "goldenrod",
    "gray",
    "green",
    "greenyellow",
    "grey",
    "honeydew",
    "hotpink",
    "indianred",
    "indigo",
    "ivory",
    "khaki",
    "lavender",
    "lavenderblush",
    "lawngreen",
    "lemonchiffon",
    "lightblue",
    "lightcoral",
    "lightcyan",
    "lightgoldenrodyellow",
    "lightgray",
    "lightgreen",
    "lightgrey",
    "lightpink",
    "lightsalmon",
    "lightseagreen",
    "lightskyblue",
    "lightslategray",
    "lightslategrey",
    "lightsteelblue",
    "lightyellow",
    "lime",
    "limegreen",
    "linen",
    "magenta",
    "maroon",
    "mediumaquamarine",
    "mediumblue",
    "mediumorchid",
    "mediumpurple",
    "mediumseagreen",
    "mediumslateblue",
    "mediumspringgreen",
    "mediumturquoise",
    "mediumvioletred",
    "midnightblue",
    "mintcream",
    "mistyrose",
    "moccasin",
    "navajowhite",
    "navy",
    "oldlace",
    "olive",
    "olivedrab",
    "orange",
    "orangered",
    "orchid",
    "palegoldenrod",
    "palegreen",
    "paleturquoise",
    "palevioletred",
    "papayawhip",
    "peachpuff",
    "peru",
    "pink",
    "plum",
    "powderblue",
    "purple",
    "rebeccapurple",
    "red",
    "rosybrown",
    "royalblue",
    "saddlebrown",
    "salmon",
    "sandybrown",
    "seagreen",
    "seashell",
    "sienna",
    "silver",
    "skyblue",
    "slateblue",
    "slategray",
    "slategrey",
    "snow",
    "springgreen",
    "steelblue",
    "tan",
    "teal",
    "thistle",
    "tomato",
    "turquoise",
    "violet",
    "wheat",
    "white",
    "whitesmoke",
    "yellow",
    "yellowgreen",
    "none",
    "transparent",
    "currentcolor",
];

/// The folder of a Protocol that holds its charts, one plot each.
pub(crate) const CHARTS_DIR: &str = "charts";

/// The folder of a Protocol that holds its dashboards.
pub(crate) const DASHBOARDS_DIR: &str = "dashboards";

/// The folder a Protocol written before `charts/` and `dashboards/` kept its
/// charts in. Its files are read as dashboards; arc writes nothing there.
pub(crate) const PANELS_DIR: &str = "panels";

/// What a chart or dashboard names that the Protocol does not make.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChartFinding {
    /// A mark reads a table that is neither in the file's own data nor made by the Protocol.
    MissingTable {
        /// The table the mark names.
        from: String,
    },
    /// A mark reads a column its table does not have.
    MissingColumn {
        /// The table the mark reads.
        from: String,
        /// The column it names.
        column: String,
    },
    /// A dashboard names a chart that has no file under `charts/`, or whose
    /// file is not a YAML mapping.
    MissingChart {
        /// The name the dashboard gives.
        name: String,
        /// Whether a file of that name is there but does not read as a chart.
        unreadable: bool,
    },
    /// The file is not YAML, or is not the shape of its kind: nothing in it
    /// could be checked.
    Unreadable {
        /// Why nothing could be checked.
        reason: String,
    },
}

impl fmt::Display for ChartFinding {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingTable { from } => write!(
                f,
                "a mark reads {from}, which is neither in the file's data nor a table the Protocol makes"
            ),
            Self::Unreadable { reason } => write!(f, "the file could not be checked: {reason}"),
            Self::MissingColumn { from, column } => {
                write!(
                    f,
                    "a mark reads the column {column} of {from}, which {from} does not have"
                )
            }
            Self::MissingChart {
                name,
                unreadable: false,
            } => write!(
                f,
                "the dashboard names the chart {name}, which has no file {CHARTS_DIR}/{name}.yaml"
            ),
            Self::MissingChart {
                name,
                unreadable: true,
            } => write!(
                f,
                "the dashboard names the chart {name}, whose file {CHARTS_DIR}/{name}.yaml does not read as a chart"
            ),
        }
    }
}

/// Whether a file under a Protocol is a chart or a dashboard, by its folder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Chart,
    Dashboard,
}

impl Kind {
    /// The kind of the file at `rel`, a path relative to the Protocol's folder:
    /// a chart under `charts/`, and a dashboard under `dashboards/` or `panels/`.
    fn of(rel: &Path) -> Self {
        match rel
            .components()
            .find(|c| !matches!(c, std::path::Component::CurDir))
        {
            Some(std::path::Component::Normal(first)) if first == CHARTS_DIR => Self::Chart,
            _ => Self::Dashboard,
        }
    }
}

/// What the Protocol makes, as far as it can be known.
enum Catalogue {
    /// The database exists: every table with its columns, both lowercased, keyed by
    /// `schema.table`.
    Database(BTreeMap<String, BTreeSet<String>>),
    /// No database yet: the relations the steps produce, lowercased.
    Produced(BTreeSet<String>),
}

impl Catalogue {
    fn load(dir: &Path, target: Option<&str>) -> Result<Self> {
        let manifest = crate::manifest::Manifest::load_on_target(dir, target)?;
        if !manifest.db_path(dir)?.is_file() {
            let graph = crate::asset::AssetGraph::build(&manifest, dir);
            let produced = graph
                .steps
                .values()
                .flat_map(|step| step.produces.iter().map(|name| bare(name)))
                .collect();
            return Ok(Self::Produced(produced));
        }
        let (conn, _) = crate::inspect::open_read_only(dir, target)?;
        let db = |e: duckdb::Error| Error::Io(std::io::Error::other(format!("database: {e}")));
        let mut stmt = conn
            .prepare(
                "SELECT table_schema, table_name, column_name FROM information_schema.columns \
                 WHERE table_schema NOT IN ('information_schema', 'pg_catalog') \
                 AND NOT starts_with(table_schema, '_arcform_')",
            )
            .map_err(db)?;
        let rows = stmt
            .query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                ))
            })
            .map_err(db)?;
        let mut tables: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        for row in rows {
            let (schema, table, column) = row.map_err(db)?;
            tables
                .entry(format!("{schema}.{table}").to_lowercase())
                .or_default()
                .insert(column.to_lowercase());
        }
        Ok(Self::Database(tables))
    }

    /// Findings for one mark's `from` and bare-string channels.
    fn check(&self, from: &str, channels: &[String], into: &mut Vec<ChartFinding>) {
        let wanted = from.to_lowercase();
        // `catalog.schema.table` is not looked into, whether or not the Protocol has run.
        if wanted.matches('.').count() >= 2 {
            return;
        }
        match self {
            Self::Produced(names) => {
                if !names.contains(&bare(&wanted)) {
                    push_once(into, ChartFinding::MissingTable { from: from.into() });
                }
            }
            Self::Database(tables) => {
                let found = if wanted.contains('.') {
                    tables.get(&wanted)
                } else {
                    tables.get(&format!("main.{wanted}")).or_else(|| {
                        tables
                            .iter()
                            .find(|(key, _)| bare(key) == wanted)
                            .map(|(_, columns)| columns)
                    })
                };
                match found {
                    None => push_once(into, ChartFinding::MissingTable { from: from.into() }),
                    Some(columns) => {
                        for column in channels {
                            if !columns.contains(&column.to_lowercase()) {
                                push_once(
                                    into,
                                    ChartFinding::MissingColumn {
                                        from: from.into(),
                                        column: column.clone(),
                                    },
                                );
                            }
                        }
                    }
                }
            }
        }
    }
}

/// `name` without a leading schema.
fn bare(name: &str) -> String {
    name.rsplit('.').next().unwrap_or(name).to_string()
}

fn push_once(into: &mut Vec<ChartFinding>, finding: ChartFinding) {
    if !into.contains(&finding) {
        into.push(finding);
    }
}

/// Whether `value` is a colour rather than a column name: a hex colour, a CSS
/// colour function, a CSS custom property read with `var(--…)` (as a theme's
/// `var(--plot-background)`), or a named colour.
fn is_colour(value: &str) -> bool {
    let lowered = value.to_lowercase();
    lowered.starts_with('#')
        || lowered.starts_with("var(--")
        || [
            "rgb(", "rgba(", "hsl(", "hsla(", "hwb(", "lab(", "lch(", "oklab(", "oklch(", "color(",
        ]
        .iter()
        .any(|prefix| lowered.starts_with(prefix))
        || COLOUR_NAMES.contains(&lowered.as_str())
}

/// Every mark of the file: those under `plot`, and those of a plot nested in
/// `hconcat`/`vconcat` lists (or any mapping holding a `plot`), as Brightfield's
/// examples lay out linked views. Counts the `plot` keys met.
fn marks<'a>(node: &'a Value, into: &mut Vec<&'a Value>, plots: &mut usize) {
    if let Some(list) = node.get("plot").and_then(Value::as_sequence) {
        *plots += 1;
        into.extend(list);
    }
    for child in layout(node) {
        marks(child, into, plots);
    }
}

/// The components a layout node arranges: its `hconcat` and `vconcat` lists.
fn layout(node: &Value) -> impl Iterator<Item = &Value> {
    ["hconcat", "vconcat"].into_iter().flat_map(|key| {
        node.get(key)
            .and_then(Value::as_sequence)
            .into_iter()
            .flatten()
    })
}

/// The names of the charts a dashboard arranges, in layout order, each once: a
/// `chart: <name>` entry anywhere in its `hconcat`/`vconcat` lists.
fn chart_names(node: &Value, into: &mut Vec<String>) {
    for child in layout(node) {
        if let Some(name) = child.get("chart").and_then(Value::as_str) {
            if !into.iter().any(|n| n == name) {
                into.push(name.to_string());
            }
        } else {
            chart_names(child, into);
        }
    }
}

/// Whether `file` holds a plot anywhere `marks` looks: under `plot`, or in
/// a `hconcat`/`vconcat` child.
fn has_plot(file: &Value) -> bool {
    file.get("plot").is_some() || layout(file).any(has_plot)
}

/// Why `content`, written as a chart, is not one: `None` when it is YAML whose
/// top level holds a `plot` and no layout.
pub(crate) fn not_a_chart(content: &str) -> Option<String> {
    let chart: Value = match serde_yaml::from_str(content) {
        Ok(chart) => chart,
        Err(e) => return Some(format!("the chart is not valid YAML: {e}")),
    };
    if layout(&chart).next().is_some() {
        return Some(format!(
            "a chart holds one plot, with no `hconcat` or `vconcat`; arrange several in \
             a dashboard under {DASHBOARDS_DIR}/"
        ));
    }
    if chart.get("plot").is_none() {
        return Some("the chart has no `plot` key at its top level".to_string());
    }
    None
}

/// Why `content`, written as a dashboard, is not one: `None` when it is YAML
/// holding a plot or naming a chart.
pub(crate) fn not_a_dashboard(content: &str) -> Option<String> {
    let dashboard: Value = match serde_yaml::from_str(content) {
        Ok(dashboard) => dashboard,
        Err(e) => return Some(format!("the dashboard is not valid YAML: {e}")),
    };
    let mut named = Vec::new();
    chart_names(&dashboard, &mut named);
    if has_plot(&dashboard) || !named.is_empty() {
        None
    } else {
        Some(
            "the dashboard has no `plot` key and names no chart (`chart: <name>` in a \
             `hconcat` or `vconcat` list)"
                .to_string(),
        )
    }
}

/// The top-level `data:` keys of `file`.
fn data_keys(file: &Value) -> impl Iterator<Item = String> + '_ {
    file.get("data")
        .and_then(Value::as_mapping)
        .into_iter()
        .flat_map(|m| m.keys().filter_map(Value::as_str).map(str::to_string))
}

/// The chart `name` names under `dir`: `Ok` with it when the name is a file
/// name and the file is a YAML mapping, and otherwise `Err` saying whether a
/// file is there that does not read as one.
fn read_chart(dir: &Path, name: &str) -> std::result::Result<Value, bool> {
    if name.is_empty() || name.contains(['/', '\\']) || name == ".." || name == "." {
        return Err(false);
    }
    let path = dir.join(CHARTS_DIR).join(format!("{name}.yaml"));
    let text = fs::read_to_string(&path).map_err(|_| path.exists())?;
    serde_yaml::from_str::<Value>(&text)
        .ok()
        .filter(Value::is_mapping)
        .ok_or(true)
}

/// The database table `mark` reads (`data: { from: <name> }`), or `None` when
/// the mark names no source, reads a table defined in `inline`, or names a
/// three-part `catalog.schema.table` reference (which [`check_chart`] leaves alone).
fn mark_database_table<'a>(mark: &'a Value, inline: &BTreeSet<String>) -> Option<&'a str> {
    let from = mark
        .get("data")
        .and_then(|d| d.get("from"))
        .and_then(Value::as_str)?;
    if inline.contains(from) || from.matches('.').count() >= 2 {
        return None;
    }
    Some(from)
}

/// The database tables the marks in `yaml` read directly (`data: { from: <name> }`
/// under `plot`, `hconcat`, or `vconcat`) that its own top-level `data:` does not
/// define, sorted and deduplicated as written.
///
/// `catalog.schema.table` names (two or more dots) are left out, matching
/// [`check_chart`]. Returns an empty set when `yaml` is not valid YAML or holds
/// no such marks.
pub fn chart_tables(yaml: &str) -> BTreeSet<String> {
    let Ok(file) = serde_yaml::from_str::<Value>(yaml) else {
        return BTreeSet::new();
    };
    let inline: BTreeSet<String> = data_keys(&file).collect();
    let (mut all, mut plots) = (Vec::new(), 0);
    marks(&file, &mut all, &mut plots);
    all.into_iter()
        .filter_map(|mark| mark_database_table(mark, &inline))
        .map(str::to_string)
        .collect()
}

/// The file's findings against `catalogue`. `dir` is the Protocol's folder,
/// where a dashboard's chart names are looked up.
fn findings_in(file: &Value, kind: Kind, dir: &Path, catalogue: &Catalogue) -> Vec<ChartFinding> {
    let mut inline: BTreeSet<String> = data_keys(file).collect();
    let mut findings = Vec::new();
    let mut named = Vec::new();
    if kind == Kind::Dashboard {
        chart_names(file, &mut named);
        // A chart's own `data:` joins the dashboard's when it is drawn there.
        for name in &named {
            match read_chart(dir, name) {
                Ok(chart) => inline.extend(data_keys(&chart)),
                Err(unreadable) => findings.push(ChartFinding::MissingChart {
                    name: name.clone(),
                    unreadable,
                }),
            }
        }
    }
    let (mut all, mut plots) = (Vec::new(), 0);
    marks(file, &mut all, &mut plots);
    match kind {
        Kind::Chart if layout(file).next().is_some() => {
            findings.push(ChartFinding::Unreadable {
                reason: format!(
                    "a chart holds one plot, with no `hconcat` or `vconcat`; arrange \
                     several in a dashboard under {DASHBOARDS_DIR}/"
                ),
            });
        }
        Kind::Chart if file.get("plot").is_none() => findings.push(ChartFinding::Unreadable {
            reason: "it has no `plot` at its top level".to_string(),
        }),
        Kind::Dashboard if plots == 0 && named.is_empty() => {
            findings.push(ChartFinding::Unreadable {
                reason: "it has no `plot` and names no chart".to_string(),
            });
        }
        _ => {}
    }
    for mark in all {
        let Some(from) = mark_database_table(mark, &inline) else {
            continue;
        };
        let channels: Vec<String> = CHANNELS
            .iter()
            .filter_map(|name| {
                let value = mark.get(*name)?.as_str()?;
                let literal =
                    value.starts_with('$') || (COLOUR_CHANNELS.contains(name) && is_colour(value));
                (!literal).then(|| value.to_string())
            })
            .collect();
        catalogue.check(from, &channels, &mut findings);
    }
    findings
}

/// The file at `rel` under `dir` read and checked as its folder says; a file
/// that is not YAML is a finding.
fn check_file(dir: &Path, rel: &Path, catalogue: &Catalogue) -> Result<Vec<ChartFinding>> {
    let path = dir.join(rel);
    let text = fs::read_to_string(&path).map_err(|e| Error::FileRead {
        path: path.clone(),
        source: e,
    })?;
    Ok(match serde_yaml::from_str::<Value>(&text) {
        Ok(file) => findings_in(&file, Kind::of(rel), dir, catalogue),
        Err(e) => vec![ChartFinding::Unreadable {
            reason: format!("it is not valid YAML: {e}"),
        }],
    })
}

/// What the chart or dashboard at `file` (a path relative to `dir`) names that
/// the Protocol in `dir` does not make. A file under `charts/` is checked as a
/// chart, and any other as a dashboard.
pub fn check_chart(dir: &Path, file: &Path) -> Result<Vec<ChartFinding>> {
    check_chart_for_target(dir, file, None)
}

/// [`check_chart`] against the database a run on `target` uses.
pub(crate) fn check_chart_for_target(
    dir: &Path,
    file: &Path,
    target: Option<&str>,
) -> Result<Vec<ChartFinding>> {
    let catalogue = Catalogue::load(dir, target)?;
    // A path given under `dir` is read relative to it, so its folder decides its kind.
    let rel = file.strip_prefix(dir).unwrap_or(file);
    check_file(dir, rel, &catalogue)
}

/// Whether the tables came from the database, and each chart or dashboard file
/// with its findings.
pub type CheckedCharts = (bool, Vec<(PathBuf, Vec<ChartFinding>)>);

/// The `*.yaml` files directly in `dir/folder`, relative to `dir`, in name order.
pub(crate) fn yaml_files(dir: &Path, folder: &str) -> Result<Vec<PathBuf>> {
    let path = dir.join(folder);
    if !path.is_dir() {
        return Ok(Vec::new());
    }
    let mut files: Vec<PathBuf> = fs::read_dir(&path)?
        .filter_map(|entry| entry.ok().map(|e| e.path()))
        .filter(|p| p.is_file() && p.extension().is_some_and(|e| e == "yaml"))
        .filter_map(|p| p.file_name().map(|name| Path::new(folder).join(name)))
        .collect();
    files.sort();
    Ok(files)
}

/// Every chart and dashboard of the Protocol in `dir` with its findings: the
/// `charts/*.yaml`, then the `dashboards/*.yaml`, then any `panels/*.yaml` a
/// Protocol written before those folders holds, read as dashboards, each folder
/// in name order. Also whether the tables were read from the Protocol's
/// database (true) or taken from what its steps produce because it has none
/// yet (false). With none of those files nothing is loaded and the answer is
/// false. The database is the one a run on no target uses: [`check_charts_for_target`]
/// reads a target's.
pub fn check_charts(dir: &Path) -> Result<CheckedCharts> {
    check_charts_for_target(dir, None)
}

/// [`check_charts`] against the database a run on `target` uses, as `arc run --target`
/// names one from the manifest's `targets:`, or a run on no target when it is `None`.
/// A target the manifest does not declare is refused.
pub fn check_charts_for_target(dir: &Path, target: Option<&str>) -> Result<CheckedCharts> {
    let mut files = Vec::new();
    for folder in [CHARTS_DIR, DASHBOARDS_DIR, PANELS_DIR] {
        files.extend(yaml_files(dir, folder)?);
    }
    if files.is_empty() {
        return Ok((false, Vec::new()));
    }
    let catalogue = Catalogue::load(dir, target)?;
    let from_database = matches!(catalogue, Catalogue::Database(_));
    let checked = files
        .into_iter()
        .map(|rel| {
            let findings = check_file(dir, &rel, &catalogue)?;
            Ok((rel, findings))
        })
        .collect::<Result<Vec<_>>>()?;
    Ok((from_database, checked))
}

/// Where a file of `panels/`, read as a dashboard, goes when it is moved:
/// `dashboards/` with the same name.
pub(crate) fn dashboard_for_panel(rel: &Path) -> PathBuf {
    Path::new(DASHBOARDS_DIR).join(rel.file_name().unwrap_or(rel.as_os_str()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chart_tables_collects_marked_database_tables_and_skips_inline_and_three_part() {
        let yaml = r#"
data:
  inline_rows:
    - { x: 1, y: 2 }
vconcat:
  - plot:
      - mark: barY
        data: { from: Sales }
        x: region
        y: total
      - mark: dot
        data: { from: inline_rows }
        x: x
        y: y
  - hconcat:
      - plot:
          - mark: lineY
            data: { from: analytics.daily }
            x: day
            y: value
          - mark: ruleY
            data: { from: other_cat.main.external_tbl }
            y: 0
          - mark: barY
            data: { from: Sales }
"#;
        let expected: BTreeSet<String> = ["Sales".to_string(), "analytics.daily".to_string()]
            .into_iter()
            .collect();
        assert_eq!(chart_tables(yaml), expected);
    }

    #[test]
    fn chart_tables_returns_empty_for_invalid_yaml_or_no_marks() {
        assert!(chart_tables(":::not yaml").is_empty());
        assert!(chart_tables("just a scalar").is_empty());
        assert!(chart_tables("plot: []\n").is_empty());
    }
}
