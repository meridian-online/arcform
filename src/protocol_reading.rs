//! Reading a Protocol without running it: each step's kind, statements, reads,
//! creates and changes, its declared dependencies, and the assets in the graph.
//!
//! Never executes any step, never opens a Protocol database, and never writes to
//! the Protocol directory.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use serde::Serialize;

use crate::asset::{AssetGraph, StepAssets};
use crate::asset_kind::{AssetKind, default_kind_for_declared_name};
use crate::error::{Error, Result};
use crate::introspect::{ReadBy, StepSql, UnreadStatement, unread_warning};
use crate::manifest::{MANIFEST_FILENAME, Manifest, Step};

/// Options controlling how [`read_protocol`] inspects a Protocol.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct ReadOptions {
    /// Path to the DuckDB CLI used to parse SQL steps. When `None`, arc looks
    /// up `ARC_DUCKDB_BIN` and then `duckdb` on `PATH`, falling back to
    /// sqlparser-rs when no DuckDB 2 executable answers.
    pub duckdb: Option<PathBuf>,
}

/// Arc's complete reading of a validated Protocol without running it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ProtocolReading {
    pub name: String,
    /// Steps in run order: `on_init` hook (if any), pipeline `steps`, then `on_success`,
    /// `on_failure`, and `on_exit` hooks (listed with empty statements, assets, and
    /// `Declared::Absent`).
    pub steps: Vec<StepReading>,
    /// Assets touched by the pipeline, sorted by lowercased name.
    pub assets: Vec<AssetReading>,
    /// Warnings emitted while building the asset graph.
    pub warnings: Vec<String>,
}

/// Arc's reading of a single step (or lifecycle hook) in a Protocol.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct StepReading {
    pub name: String,
    pub kind: StepKind,
    /// Resolved operator details for `op:` steps.
    pub operator: Option<OperatorRef>,
    /// Per-statement lineage for `sql:`, `check:`, and `measure:` pipeline steps;
    /// empty for hooks, `op:`, and `command:` steps.
    pub statements: Vec<StatementReading>,
    /// Assets read by this step, lowercased and sorted.
    pub reads: Vec<String>,
    /// Assets created or replaced by this step, lowercased and sorted.
    pub creates: Vec<String>,
    /// Existing assets modified by this step, lowercased and sorted.
    pub changes: Vec<String>,
    /// Remote web origins (URLs) fetched by this step, sorted and deduplicated.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub sources: Vec<String>,
    /// Raw `depends_on:` declaration as written in `arcform.yaml`.
    pub depends_on: Declared,
    /// Raw `produces:` declaration as written in `arcform.yaml`.
    pub produces: Declared,
}

/// The kind of step as arc classifies it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum StepKind {
    /// A `sql:` pipeline step.
    Sql,
    /// An `op:` pipeline step.
    Op,
    /// A `command:` pipeline step.
    Command,
    /// A `check:` pipeline step.
    Check,
    /// A `measure:` pipeline step.
    Measure,
    /// A lifecycle hook (`on_init`, `on_success`, `on_failure`, or `on_exit`), listed in
    /// run order with empty `statements`, `reads`, `creates`, `changes`, and
    /// `Declared::Absent`, consistent with `AssetGraph::build` which only graphs `steps`.
    Hook,
}

/// Operator metadata resolved from the pinned arc catalogue.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct OperatorRef {
    pub name: String,
    pub version: String,
    pub known: bool,
}

/// One role an operator reads or writes through its `with:` block.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct OperatorRole {
    /// The `with:` key (or dotted path into a list or object, such as `inputs.path`
    /// or `tables.from`).
    pub name: String,
    /// Asset kind: `"file"`, `"directory"`, `"pattern"`, `"table"`, `"column"`, or `"any"`.
    pub kind: String,
    /// Whether the role takes a list rather than a single value.
    pub list: bool,
    /// Whether the role is required by the operator's `with:` schema.
    pub required: bool,
    /// For a `"column"` role, the read role whose table or file the column belongs to.
    pub of: Option<String>,
    /// Minimum number of items when `list` is true, if the schema sets one.
    pub min_items: Option<u64>,
    /// Arc's one-sentence description of the role.
    pub description: String,
}

/// The roles an operator reads, writes, and fetches from, as arc describes it.
///
/// Answers for every operator arc describes, including operators whose execution
/// sits behind an optional transport feature (such as `opendal_fetch`), so a reader
/// can draw the operator's edges without linking its runtime dependencies.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct OperatorRoles {
    /// The operator's bare name (e.g. `"uv"`, `"opendal_fetch"`).
    pub name: String,
    /// Assets the operator reads from its `with:` keys.
    pub reads: Vec<OperatorRole>,
    /// Assets the operator writes through its `with:` keys.
    pub writes: Vec<OperatorRole>,
    /// `with:` keys (or dotted paths, such as `source.client.base_url`) carrying
    /// remote web origins (URLs) the operator fetches from.
    pub sources: Vec<String>,
}

/// Look up the roles and web source keys arc describes for the operator named
/// by `op_ref` (either a bare name such as `"uv"` or a versioned reference such
/// as `"uv@1"`).
///
/// Returns `None` when `op_ref` does not name an operator arc describes.
/// Answers even for operators whose execution sits behind an optional transport
/// feature (such as `opendal_fetch`), so a graph reader can wire their edges
/// accurately.
pub fn operator_roles(op_ref: &str) -> Option<OperatorRoles> {
    let resolved = crate::operator::roles_in_any_build(op_ref)?;
    let convert = |roles: Vec<crate::record::Role>| -> Vec<OperatorRole> {
        roles
            .into_iter()
            .map(|r| OperatorRole {
                name: r.name.to_string(),
                kind: r.kind.to_string(),
                list: r.list,
                required: r.required,
                of: r.of.map(str::to_string),
                min_items: r.min_items,
                description: r.description.to_string(),
            })
            .collect()
    };
    Some(OperatorRoles {
        name: resolved.name.to_string(),
        reads: convert(resolved.reads),
        writes: convert(resolved.writes),
        sources: resolved.sources.iter().map(|s| (*s).to_string()).collect(),
    })
}

/// Arc's reading of a single SQL statement within a step.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct StatementReading {
    /// 1-based statement index within the step's SQL file.
    pub index: usize,
    /// 1-based starting line number in the SQL file. Falls back to `1` when the
    /// statement's start cannot be placed in the file (`byte_range` is `None`).
    pub line: usize,
    /// `[start, end)` byte offsets in the SQL file, if placeable.
    pub byte_range: Option<(usize, usize)>,
    pub reads: Vec<String>,
    pub creates: Vec<String>,
    pub changes: Vec<String>,
    pub internal: Vec<String>,
    /// Which reader produced this reading: `"duckdb"`, `"sqlparser"`, or `"nothing"`.
    pub read_by: String,
    /// Warning text when `read_by` is `"nothing"`.
    pub unread: Option<String>,
}

/// How `depends_on:` or `produces:` was written in `arcform.yaml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Declared {
    /// The key was omitted or given a YAML null value.
    Absent,
    /// The key was explicitly written as an empty list (`[]`).
    Empty,
    /// The key listed one or more asset names as written.
    Names(Vec<String>),
}

/// A pipeline asset and the steps that create or modify it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AssetReading {
    pub name: String,
    pub kind: String,
    pub created_by: Vec<String>,
    pub changed_by: Vec<String>,
}

/// Read and validate the Protocol in `dir` without executing any step or writing
/// to the folder.
///
/// Refuses the same manifests and graph defects that `arc run` refuses before
/// running: missing or invalid `arcform.yaml`, unknown operators,
/// unreadable DuckDB parses, invalid check/measure shapes or
/// publish-before-check order, case collisions, and dependency order violations.
/// It does not refuse a Protocol whose `engine:` is not `duckdb`, which `arc run` and
/// `arc test` refuse when it holds SQL: such a Protocol is read in its engine's dialect,
/// and arc cannot run it.
pub fn read_protocol(dir: &Path, options: &ReadOptions) -> Result<ProtocolReading> {
    let path = dir.join(MANIFEST_FILENAME);
    if !path.exists() {
        return Err(Error::ManifestNotFound);
    }
    let contents = std::fs::read_to_string(&path).map_err(|e| Error::FileRead {
        path: path.clone(),
        source: e,
    })?;
    let manifest = Manifest::from_yaml_str(&contents)?;

    let raw_yaml: serde_yaml::Value = serde_yaml::from_str(&contents)?;
    let raw_steps = raw_yaml
        .get("steps")
        .and_then(serde_yaml::Value::as_sequence);

    let built = AssetGraph::build_with_sql(&manifest, dir, options.duckdb.as_deref());
    let graph = built.graph;

    if !graph.unreadable.is_empty() {
        let refusals: Vec<String> = graph.unreadable.iter().map(|u| u.refusal()).collect();
        return Err(Error::SqlReader(refusals.join("\n")));
    }
    crate::check::refuse_check_shapes_with_sql(&manifest, dir, &graph, Some(&built.sql_steps))?;
    crate::check::refuse_publish_before_error_check(&manifest, &graph)?;
    graph.validate_no_case_collisions()?;
    let step_order: Vec<String> = manifest.steps.iter().map(|s| s.name.clone()).collect();
    graph.validate_order(&step_order)?;

    let mut steps = Vec::with_capacity(manifest.steps.len() + 4);
    if let Some(ref hook) = manifest.hooks.on_init {
        steps.push(hook_reading(hook));
    }
    for (idx, step) in manifest.steps.iter().enumerate() {
        let raw_step = raw_steps.and_then(|seq| seq.get(idx));
        let step_sql = built.sql_steps.get(&step.name);
        let step_assets = graph.steps.get(&step.name);
        steps.push(build_step_reading(step, raw_step, step_sql, step_assets));
    }
    for hook in [
        &manifest.hooks.on_success,
        &manifest.hooks.on_failure,
        &manifest.hooks.on_exit,
    ]
    .into_iter()
    .flatten()
    {
        steps.push(hook_reading(hook));
    }

    let assets = build_asset_readings(&manifest, &graph);

    Ok(ProtocolReading {
        name: manifest.name,
        steps,
        assets,
        warnings: graph.warnings,
    })
}

fn hook_reading(hook: &Step) -> StepReading {
    StepReading {
        name: hook.name.clone(),
        kind: StepKind::Hook,
        operator: None,
        statements: Vec::new(),
        reads: Vec::new(),
        creates: Vec::new(),
        changes: Vec::new(),
        sources: Vec::new(),
        depends_on: Declared::Absent,
        produces: Declared::Absent,
    }
}

fn build_step_reading(
    step: &Step,
    raw_step: Option<&serde_yaml::Value>,
    step_sql: Option<&StepSql>,
    step_assets: Option<&StepAssets>,
) -> StepReading {
    let kind = if step.sql.is_some() {
        StepKind::Sql
    } else if step.is_check() {
        StepKind::Check
    } else if step.is_measure() {
        StepKind::Measure
    } else if step.op.is_some() {
        StepKind::Op
    } else {
        StepKind::Command
    };

    let operator = step.op.as_deref().map(operator_ref);
    let statements = step_sql
        .map(|sql| build_statement_readings(step, sql))
        .unwrap_or_default();

    let (reads, creates, changes) = match step_assets {
        Some(sa) => (
            sa.reads.iter().cloned().collect(),
            sa.creates.iter().cloned().collect(),
            sa.changes.iter().cloned().collect(),
        ),
        None => (Vec::new(), Vec::new(), Vec::new()),
    };

    let sources = step
        .op
        .as_deref()
        .map(|op_ref| crate::operator::remote_sources_for(op_ref, step.with.as_ref()))
        .unwrap_or_default();

    StepReading {
        name: step.name.clone(),
        kind,
        operator,
        statements,
        reads,
        creates,
        changes,
        sources,
        depends_on: declared_field(raw_step, "depends_on"),
        produces: declared_field(raw_step, "produces"),
    }
}

fn operator_ref(reference: &str) -> OperatorRef {
    let (raw_name, constraint) = match reference.split_once('@') {
        Some((n, c)) => (n.trim(), Some(c.trim())),
        None => (reference.trim(), None),
    };
    match crate::operator::resolve(reference) {
        Ok(op) => OperatorRef {
            name: op.name().to_string(),
            version: op.version().to_string(),
            known: true,
        },
        Err(_) => OperatorRef {
            name: raw_name.to_string(),
            version: constraint.unwrap_or_default().to_string(),
            known: false,
        },
    }
}

fn build_statement_readings(step: &Step, step_sql: &StepSql) -> Vec<StatementReading> {
    let file = step.sql_file().unwrap_or_default();
    let filter_reserved = step.is_check() || step.is_measure();
    step_sql
        .statements
        .iter()
        .enumerate()
        .map(|(i, assets)| {
            let index = i + 1;
            let line = step_sql.lines.get(i).copied().unwrap_or(1);
            let byte_range = step_sql.byte_ranges.get(i).copied().flatten();
            let read_by_kind = step_sql.read_by.get(i).copied().unwrap_or(ReadBy::Nothing);
            let unread = if read_by_kind == ReadBy::Nothing {
                let entry = step_sql
                    .unread
                    .iter()
                    .find(|u| u.statement == index)
                    .cloned()
                    .unwrap_or(UnreadStatement {
                        statement: index,
                        line,
                    });
                Some(unread_warning(&step.name, file, &entry))
            } else {
                None
            };
            let reads = assets
                .inputs
                .iter()
                .filter(|name| !(filter_reserved && crate::check::is_reserved_table(name)))
                .cloned()
                .collect();
            StatementReading {
                index,
                line,
                byte_range,
                reads,
                creates: assets.creates.iter().cloned().collect(),
                changes: assets.changes.iter().cloned().collect(),
                internal: assets.internal.iter().cloned().collect(),
                read_by: read_by_kind.as_str().to_string(),
                unread,
            }
        })
        .collect()
}

fn declared_field(raw_step: Option<&serde_yaml::Value>, key: &str) -> Declared {
    let Some(mapping) = raw_step.and_then(serde_yaml::Value::as_mapping) else {
        return Declared::Absent;
    };
    let Some(value) = mapping.get(serde_yaml::Value::String(key.to_string())) else {
        return Declared::Absent;
    };
    match value {
        serde_yaml::Value::Null => Declared::Absent,
        serde_yaml::Value::Sequence(items) if items.is_empty() => Declared::Empty,
        serde_yaml::Value::Sequence(items) => Declared::Names(
            items
                .iter()
                .filter_map(|item| item.as_str().map(str::to_string))
                .collect(),
        ),
        _ => Declared::Absent,
    }
}

fn build_asset_readings(manifest: &Manifest, graph: &AssetGraph) -> Vec<AssetReading> {
    let mut created_by: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut changed_by: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut consumed_by: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut universe: BTreeSet<String> = BTreeSet::new();

    for step in &manifest.steps {
        let Some(sa) = graph.steps.get(&step.name) else {
            continue;
        };
        for name in &sa.creates {
            universe.insert(name.clone());
            created_by
                .entry(name.clone())
                .or_default()
                .push(step.name.clone());
        }
        for name in &sa.changes {
            universe.insert(name.clone());
            changed_by
                .entry(name.clone())
                .or_default()
                .push(step.name.clone());
        }
        for name in &sa.reads {
            universe.insert(name.clone());
            consumed_by
                .entry(name.clone())
                .or_default()
                .push(step.name.clone());
        }
    }

    universe
        .into_iter()
        .map(|name| {
            let creators = created_by.remove(&name).unwrap_or_default();
            let changers = changed_by.remove(&name).unwrap_or_default();
            let readers = consumed_by.remove(&name).unwrap_or_default();

            let asset_kind = creators
                .iter()
                .chain(&changers)
                .chain(&readers)
                .find_map(|step_name| {
                    graph
                        .steps
                        .get(step_name)
                        .and_then(|sa| sa.declared_kind.get(&name))
                        .copied()
                })
                .unwrap_or_else(|| default_kind_for_declared_name(&name));

            let kind = match asset_kind {
                AssetKind::File => "file",
                AssetKind::Directory => "directory",
                AssetKind::Remote => "remote",
                AssetKind::Pattern | AssetKind::Table => {
                    if creators.is_empty() && changers.is_empty() {
                        "source"
                    } else {
                        "table"
                    }
                }
            };

            AssetReading {
                name,
                kind: kind.to_string(),
                created_by: creators,
                changed_by: changers,
            }
        })
        .collect()
}
