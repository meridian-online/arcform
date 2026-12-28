//! What a step an operator makes is given, beside what the operator takes.
//!
//! `arc step describe <step>` answers with the operator's description (as `arc
//! operation describe` gives it), the path or columns the step names for each role,
//! and for each value the operator takes: the value the step sets, the value in force
//! when it runs, and any bound worked out on the data the step reads. Arc works every
//! one of these out, so a tool that shows them draws arc's answer and decides nothing.
//!
//! A bound is worked out by [`crate::operator::bound::work_out`], the reading `arc
//! run`'s refusal makes, and a value past it carries the sentence the run refuses
//! with. So the description cannot show a bound the run does not enforce.

use std::path::Path;

use crate::asset::AssetGraph;
use crate::error::{Error, Result};
use crate::manifest::Manifest;
use crate::operator::bound;
use crate::record::refused;

/// The description of the step `step` of the Protocol in `dir`, as one JSON object:
/// `step`, `operator`, `version`, `description`, `roles` and `values`.
///
/// Refused when the Protocol does not load (a `with:` the operator's schema does not
/// take is refused there, in the loader's words), when it has no step called `step`,
/// and when that step is not an operator's.
///
/// Runs nothing and writes nothing: it reads the Protocol's files, the input a bound
/// counts and the run state, read-only, and evaluates no precondition. A Protocol that
/// has never run is described as one whose every step would run, but for a `command:` step
/// whose `preconditions:` alone could decide.
///
/// With `target`, the step is described as a run on that target sees it: the target's
/// parameter values, dotenv files and run state. A target the manifest does not declare
/// is refused.
pub(crate) fn step_describe(
    dir: &Path,
    step: &str,
    target: Option<&str>,
) -> Result<serde_json::Value> {
    let manifest = Manifest::load_on_target(dir, target)?;
    let Some(found) = manifest.leaves().into_iter().find(|s| s.name == step) else {
        let names: Vec<&str> = manifest
            .leaves()
            .into_iter()
            .map(|s| s.name.as_str())
            .collect();
        return Err(refused(format!(
            "no step named `{step}`; the protocol's steps are {}",
            names.join(", ")
        )));
    };
    let Some(op_ref) = found.op.as_deref() else {
        return Err(refused(format!(
            "step `{step}` is not an operator's: only a step with `op:` has an operator's \
             values to describe"
        )));
    };
    let operator = crate::operator::resolve(op_ref)?;
    let name = operator.name();
    let description = crate::record::describe(name).ok_or_else(|| {
        refused(format!(
            "step `{step}`: operator `{name}` has no description in this build"
        ))
    })?;
    let with = match &found.with {
        Some(with) => serde_json::to_value(with).map_err(|e| {
            refused(format!(
                "step `{step}`: its `with:` cannot be read as JSON: {e}"
            ))
        })?,
        None => serde_json::json!({}),
    };

    let mut roles = serde_json::Map::new();
    for role in description["reads"]
        .as_array()
        .into_iter()
        .chain(description["writes"].as_array())
        .flatten()
    {
        if let Some(key) = role["name"].as_str() {
            roles.insert(key.to_string(), with.get(key).cloned().unwrap_or_default());
        }
    }

    // Only worked out when a value has a bound, since it reads the run state.
    let mut writers: Option<Writers> = None;
    let mut values = serde_json::Map::new();
    let empty = serde_json::Map::new();
    let properties = description["parameters"]["properties"]
        .as_object()
        .unwrap_or(&empty);
    for (key, property) in properties {
        let set = with.get(key).cloned();
        let default = property.get("default").cloned();
        let rule = &property["x-at-most"];
        let worked = bound::work_out(rule, &with, dir);

        let mut in_force = set.clone().or_else(|| default.clone());
        let mut past_bound = None;
        let bound_entry = match &worked {
            None => serde_json::Value::Null,
            Some(worked) => {
                if let Some(at_most) = worked.at_most {
                    match set.as_ref().and_then(|v| v.as_u64()) {
                        Some(asked) if asked > at_most => {
                            past_bound = Some(bound::past_bound_sentence(name, key, asked, worked));
                        }
                        Some(_) => {}
                        None if rule["bounds_default"].as_bool() == Some(true) => {
                            if let Some(default) = default.as_ref().and_then(|d| d.as_u64()) {
                                in_force = Some(default.min(at_most).into());
                            }
                        }
                        None => {}
                    }
                }
                let writers = match &mut writers {
                    Some(writers) => writers,
                    None => writers.insert(Writers::read(&manifest, dir)?),
                };
                let writer = writers.of(&worked.path, step);
                serde_json::json!({
                    "at_most": worked.at_most,
                    "role": worked.role,
                    "path": worked.path,
                    "rows": worked.rows,
                    "writer": writer,
                    "writer_stale": writer.map(|w| writers.would_run(w)),
                    "reason": worked.reason,
                })
            }
        };
        values.insert(
            key.clone(),
            serde_json::json!({
                "set": set,
                "in_force": in_force,
                "bound": bound_entry,
                "past_bound": past_bound,
            }),
        );
    }

    Ok(serde_json::json!({
        "step": step,
        "operator": name,
        "version": operator.version().to_string(),
        "description": description,
        "roles": roles,
        "values": values,
    }))
}

/// Which step writes each asset, and which steps a run would run now.
struct Writers {
    graph: AssetGraph,
    /// The steps in the manifest's order, so the first of two writers is named.
    order: Vec<String>,
    would_run: crate::runner::WouldRun,
}

impl Writers {
    fn read(manifest: &Manifest, dir: &Path) -> Result<Self> {
        let graph = AssetGraph::build(manifest, dir);
        // The run state is in the Protocol's database, which a run in progress may hold
        // locked. The values and the bound do not need it, so a state that cannot be
        // read leaves every writer undecided rather than refusing the description.
        let would_run = match crate::runner::would_run(manifest, dir, &graph) {
            Err(Error::StateBackend(_)) => crate::runner::WouldRun {
                stale: Default::default(),
                undecided: manifest
                    .in_run_order()
                    .into_iter()
                    .map(|s| s.name.clone())
                    .collect(),
            },
            answer => answer?,
        };
        Ok(Writers {
            graph,
            order: manifest
                .in_run_order()
                .into_iter()
                .map(|s| s.name.clone())
                .collect(),
            would_run,
        })
    }

    /// Whether `arc run` would run `step` now: `true` or `false`, or `null` when only
    /// a precondition, a remote freshness probe (neither of which describing a step runs)
    /// or an unresolved required parameter (no value from dotenv or a default) could say,
    /// or the run state could not be read.
    fn would_run(&self, step: &str) -> serde_json::Value {
        if self.would_run.stale.contains(step) {
            true.into()
        } else if self.would_run.undecided.contains(step) {
            serde_json::Value::Null
        } else {
            false.into()
        }
    }

    /// The first step other than `reader` that produces `path`, by the asset graph's
    /// reading of each step (a SQL step's `COPY … TO`, an operator's output role, a
    /// `produces:` entry), or `None` when no step does.
    fn of(&self, path: &str, reader: &str) -> Option<&str> {
        if path.is_empty() {
            return None;
        }
        let lowered = path.to_lowercase();
        let makers = || self.order.iter().filter(|name| *name != reader);
        let by_name = makers().find(|name| {
            self.graph
                .steps
                .get(*name)
                .is_some_and(|assets| assets.produces.contains(&lowered))
        });
        // A list's step makes its files under one pattern, so a path no step makes by
        // name is looked for among those.
        // The asset graph has already decided which of the reader's files are a list's
        // (not the file the list is read from, nor a path outside the folder), and holds
        // the list's pattern among the reader's reads for those.
        let by_pattern = || {
            let read = &self.graph.steps.get(reader)?.reads;
            // A path the graph still holds under its own name was not linked to a list.
            if read.contains(&lowered) {
                return None;
            }
            let before = self.order.iter().take_while(|name| *name != reader);
            before.into_iter().find(|name| {
                self.graph.steps.get(*name).is_some_and(|assets| {
                    assets.produces.iter().any(|made| {
                        assets.declared_kind.get(made)
                            == Some(&crate::asset_kind::AssetKind::Pattern)
                            && read.contains(made)
                            && crate::block::may_meet(made, &lowered, false)
                    })
                })
            })
        };
        by_name.or_else(by_pattern).map(String::as_str)
    }
}
