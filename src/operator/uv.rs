//! uv (activate) — a Protocol's OWN Python step, inside the asset graph.
//!
//! The generic counterpart to the frozen-script operators (`splink`,
//! `umap_project`, `text_embed`): the same `uv run --script`
//! substrate, but the script is the Protocol's rather than one compiled into this
//! binary. Without it, a Python step has to be `command:` — which addresses no exact
//! bytes, declares no assets, and runs under whatever `python3` the machine has.
//!
//! TWO PROPERTIES ARE ENFORCED, NOT DOCUMENTED, and they are the whole reason to build
//! this rather than ship a nicer `command:`:
//!
//!   * `reads:`/`produces:` are REFUSED when absent, so the step cannot be a graph
//!     island. The shape this closes is a `command:` step declaring neither: nothing
//!     downstream knows its output went stale, and the step beside it skips
//!     `hash_clean` against inputs that moved weeks ago.
//!   * `sha256:` pins the script's bytes, so `op: uv@1` addresses an EXACT script the
//!     way `op: text_embed@1` addresses an exact frozen one.
//!
//! THE COST, ACCEPTED WHEN THIS WAS CUT: an ordinary edit to a `.py` file becomes a
//! manifest edit too. That is the trade the frozen-bytes operators already make, and
//! here it also does the staleness work — the digest is inside `op_config_hash`, so
//! re-pinning is itself what marks the step stale. The refusal carries the digest
//! found, so re-pinning is a copy-paste rather than a hunt.
//!
//! THE SCRIPT IS DELIBERATELY NOT A `reads:` ASSET. Declaring it would be a weaker
//! version of the pin — a hash compared against the last run rather than against what
//! the manifest says the step is entitled to run — and it would let an edited script
//! execute once before anything objected. The pin refuses it instead.

use std::path::Path;

use serde::Deserialize;
use serde_yaml::Value;

use crate::engine::StepOutput;
use crate::error::{Error, Result};

use super::process::{OutputMode, run_process};
use super::{OpAssets, OpContext, Operator, pinned_script};

pub(super) struct Uv;

#[derive(Deserialize)]
#[cfg_attr(test, derive(Debug))]
#[serde(deny_unknown_fields)]
pub(super) struct UvConfig {
    /// The Python script to run, relative to the protocol directory.
    script: String,
    /// The script's SHA-256, lowercase hex. Checked against the bytes on disk before
    /// `uv` is spawned; a mismatch is the step's refusal, not a warning.
    sha256: String,
    /// Third-party requirements, each pinned `package==version`. Passed to `uv run`
    /// as `--with`, so the step gets them whether or not the host has them. An
    /// unpinned entry is refused at load — see [`unpinned_dependency`].
    #[serde(default)]
    deps: Vec<String>,
    /// Arguments appended after the script path, verbatim and in order.
    #[serde(default)]
    args: Vec<String>,
    /// What the step reads. REQUIRED and non-empty: a Python step invisible to
    /// staleness is the defect this operator exists to close.
    #[serde(default)]
    reads: Vec<String>,
    /// What the step produces. REQUIRED and non-empty, for the same reason.
    #[serde(default)]
    produces: Vec<String>,
}

/// Why `spec` is not a pin, or `None` when it is one.
///
/// The rule is `package==version` and nothing else, and the reason is a fact about
/// time rather than about style: a range resolves to whatever the index holds on the
/// day it runs, so two Runs a month apart install different code while the manifest,
/// the digest and the asset graph all read as unchanged. Every other 508 spelling
/// that leaves the version open is refused by name so the message says which one.
pub(super) fn unpinned_dependency(spec: &str) -> Option<String> {
    let s = spec.trim();
    if s.is_empty() {
        return Some("it is blank, so it names no package".to_string());
    }
    if s.contains(';') {
        return Some(
            "an environment marker (`;`) makes what is installed a property of the \
             machine rather than of the manifest"
                .to_string(),
        );
    }
    if s.contains('@') {
        return Some(
            "a direct reference (`@`) names a location, not a version — what is at \
             that location can change without the manifest changing"
                .to_string(),
        );
    }
    let Some((name, version)) = s.split_once("==") else {
        return Some(
            "it carries no `==`, so the resolver picks the version on the day it runs".to_string(),
        );
    };
    // `!=` rather than a bare `!`, so a PEP 440 epoch (`1!5.5`) is not refused with a
    // message about a second constraint it does not carry. The epoch is still refused
    // — by the version character check below, which says so truthfully.
    let second_constraint =
        |part: &str| part.contains("!=") || part.contains(['<', '>', '~', '=', ',']);
    if second_constraint(name) || second_constraint(version) {
        return Some(
            "a pin is exactly one `==` and nothing else — this carries a second \
             constraint, which leaves a range open"
                .to_string(),
        );
    }
    let base = match name.split_once('[') {
        Some((base, extras)) => {
            let Some(extras) = extras.strip_suffix(']') else {
                return Some("its `[` is never closed".to_string());
            };
            if extras.trim().is_empty()
                || !extras
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | ','))
            {
                return Some(format!("`[{}]` is not a list of extras", extras));
            }
            base
        }
        None => name,
    };
    let base = base.trim();
    if base.is_empty()
        || !base
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
    {
        return Some(format!("`{}` is not a distribution name", base));
    }
    let v = version.trim();
    if v.is_empty() {
        return Some("its `==` has nothing after it".to_string());
    }
    if v.contains('*') {
        return Some(format!(
            "`{}` is a wildcard, which is a range written as a pin",
            v
        ));
    }
    if !v
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | '+'))
    {
        return Some(format!("`{}` is not a version", v));
    }
    None
}

/// The `dependencies` a script declares in its own PEP 723 header, or `Err` when the
/// header is there and cannot be read.
///
/// **THIS IS WHY THE DIGEST PIN IS NOT ENOUGH ON ITS OWN.** `uv run --script` reads a
/// `# /// script … ///` block inside the file and installs what it names, *in addition
/// to* every `--with` on the command line. So a step can declare no `deps:` at all,
/// pin its script byte-for-byte, and still resolve an unpinned package on the day it
/// runs — because the unpinned declaration is *part of the bytes the digest pins*.
/// Reproduced end to end before this existed: a script whose header said
/// `dependencies = ["iniconfig"]` installed one and the Run succeeded.
///
/// The class, which is worth more than the instance: **a byte digest over an artifact
/// secures the artifact's bytes, not what the artifact's own declarative sub-language
/// asks the runtime to fetch at execution time.** A Dockerfile's `FROM` tag inside a
/// pinned Dockerfile is the same shape. Pinning the wrapper is not pinning the
/// behaviour.
///
/// Returning `Err` rather than an empty list when a block cannot be parsed is
/// deliberate: an unreadable declaration is not an absent one, and the whole point of
/// this function is that what it cannot see gets installed anyway.
pub(super) fn script_declared_dependencies(
    source: &str,
) -> std::result::Result<Vec<String>, String> {
    // The block is comment lines between `# /// script` and a closing `# ///`, per
    // PEP 723. Anchored at line starts so a mention inside the script's own prose is
    // not read as the block.
    let opener = "# /// script";
    let Some(open_at) = source
        .find(opener)
        .filter(|i| *i == 0 || source.as_bytes()[i - 1] == b'\n')
    else {
        return Ok(Vec::new());
    };
    let body_start = open_at + opener.len();
    let mut lines = Vec::new();
    let mut closed = false;
    for line in source[body_start..].lines().skip(1) {
        let trimmed = line.trim_end();
        if trimmed == "# ///" || trimmed == "#///" {
            closed = true;
            break;
        }
        let Some(rest) = trimmed.strip_prefix('#') else {
            return Err(format!(
                "the PEP 723 block is not closed by a `# ///` line — it runs into \
                 non-comment source at {:?}",
                trimmed.chars().take(40).collect::<String>()
            ));
        };
        lines.push(rest.strip_prefix(' ').unwrap_or(rest).to_string());
    }
    if !closed {
        return Err(
            "the PEP 723 block opens with `# /// script` and never closes with `# ///`".to_string(),
        );
    }
    let block = lines.join("\n");

    // `dependencies = [ … ]`, as a key at the start of a line. Anything else named
    // `dependencies` (a value inside another table, a word in a comment) is not it.
    let key = "dependencies";
    let Some(key_at) = block
        .match_indices(key)
        .find(|(i, _)| *i == 0 || block.as_bytes()[i - 1] == b'\n')
        .map(|(i, _)| i)
    else {
        return Ok(Vec::new());
    };
    let after = &block[key_at + key.len()..];
    let Some(open_bracket) = after.find('[') else {
        return Err("the PEP 723 block declares `dependencies` without a list".to_string());
    };
    // Reject anything between the key and the bracket that is not `=` and whitespace,
    // so `dependencies_note = "…" … [` cannot be read as the list.
    if after[..open_bracket]
        .chars()
        .any(|c| c != '=' && !c.is_whitespace())
    {
        return Err("the PEP 723 block's `dependencies` is not a list assignment".to_string());
    }
    let rest = &after[open_bracket + 1..];
    let Some(close_bracket) = rest.find(']') else {
        return Err("the PEP 723 block's `dependencies` list is not closed".to_string());
    };
    let mut out = Vec::new();
    let mut chars = rest[..close_bracket].chars().peekable();
    while let Some(c) = chars.next() {
        if c == '"' || c == '\'' {
            let quote = c;
            let mut value = String::new();
            let mut terminated = false;
            for c in chars.by_ref() {
                if c == quote {
                    terminated = true;
                    break;
                }
                value.push(c);
            }
            if !terminated {
                return Err("the PEP 723 block has an unterminated dependency string".to_string());
            }
            out.push(value);
        }
    }
    Ok(out)
}

impl UvConfig {
    pub(super) fn parse(with: &Value) -> Result<Self> {
        serde_yaml::from_value(with.clone())
            .map_err(|e| Error::ManifestValidation(format!("uv: invalid `with:` config: {}", e)))
    }

    fn declared(&self) -> pinned_script::CarriedScript<'_> {
        pinned_script::CarriedScript {
            op: "uv",
            script: &self.script,
            sha256: &self.sha256,
            reads: &self.reads,
            produces: &self.produces,
        }
    }

    fn validate(&self) -> Result<()> {
        self.declared().validate()?;
        for dep in &self.deps {
            if let Some(why) = unpinned_dependency(dep) {
                return Err(Error::ManifestValidation(format!(
                    "uv: dependency `{}` is not pinned — {}. Write it as \
                     `package==version`, so this Run and a Run next month install the \
                     same code.",
                    dep, why
                )));
            }
        }
        Ok(())
    }
}

/// `uv run --with <dep>… --script <path> <arg>…` — every `--with` before `--script`,
/// in the order the manifest wrote them, so the argv is a function of the config and
/// nothing else. Factored out for the same reason [`text_embed_args`] is: a machine
/// without `uv` can still drive this half.
pub(super) fn uv_op_args(script: &str, deps: &[String], args: &[String]) -> Vec<String> {
    let mut extra: Vec<String> = Vec::with_capacity(deps.len() * 2);
    for dep in deps {
        extra.push("--with".to_string());
        extra.push(dep.trim().to_string());
    }
    let mut a = vec!["run".to_string()];
    a.extend(extra);
    a.push("--script".to_string());
    a.push(script.to_string());
    a.extend_from_slice(args);
    a
}

/// Everything decided BEFORE `uv` is spawned: resolve the script, check its bytes
/// against the pin, build the argv.
///
/// Both refusals are NON-retryable [`Error::StepExecution`], the missing-binary class.
/// A script that is absent will be absent on the second attempt, and one whose bytes
/// disagree with the manifest will disagree again — a Protocol carrying
/// `defaults.retry` would otherwise pay its backoff three times to be told the same
/// thing.
pub(super) fn uv_invocation(cfg: &UvConfig, dir: &Path) -> Result<Vec<String>> {
    let script = dir.join(cfg.script.trim());
    let bytes = cfg.declared().pinned_bytes(dir)?;
    // EVERY DEPENDENCY REACHING `uv` IS PINNED, WHEREVER IT IS DECLARED. The digest
    // above secures the script's bytes; it says nothing about what those bytes ask
    // `uv` to fetch. `uv run --script` reads the file's own PEP 723 header and
    // installs what it names IN ADDITION TO every `--with`, so a step with no `deps:`
    // at all could resolve an unpinned package on the day it ran, with the manifest,
    // the digest and the asset graph all reading as unchanged. Same rule, both sites.
    let source = String::from_utf8_lossy(&bytes);
    let declared = script_declared_dependencies(&source).map_err(|why| Error::StepExecution {
        step: "uv".to_string(),
        source: std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!(
                "{} carries a PEP 723 script block this operator cannot read: {}. \
                 What it cannot read, `uv` installs anyway, so it is refused rather \
                 than ignored.",
                cfg.script, why
            ),
        ),
    })?;
    for dep in &declared {
        if let Some(why) = unpinned_dependency(dep) {
            return Err(Error::StepExecution {
                step: "uv".to_string(),
                source: std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!(
                        "{}'s own PEP 723 block declares `{}`, which is not pinned — \
                         {}. `uv run --script` installs what that block names as well \
                         as what `deps:` names, so pinning the script's bytes does not \
                         pin what it fetches. Write it as `package==version` there, or \
                         move it to the step's `deps:`.",
                        cfg.script, dep, why
                    ),
                ),
            });
        }
    }
    Ok(uv_op_args(&script.to_string_lossy(), &cfg.deps, &cfg.args))
}

impl Operator for Uv {
    fn name(&self) -> &'static str {
        "uv"
    }

    fn version(&self) -> semver::Version {
        semver::Version::new(1, 0, 0)
    }

    fn assets(&self, with: &Value) -> Result<OpAssets> {
        let cfg = UvConfig::parse(with)?;
        cfg.validate()?;
        Ok(cfg.declared().assets())
    }

    fn run(&self, with: &Value, ctx: &OpContext) -> Result<StepOutput> {
        let cfg = UvConfig::parse(with)?;
        cfg.validate()?;
        let args = uv_invocation(&cfg, ctx.dir)?;
        // Inherit, not Capture: a Protocol's own script is the one place a person
        // put print statements on purpose, and Inherit shows them as they are printed.
        run_process("uv", &args, ctx, OutputMode::Inherit, "uv")
    }
}
