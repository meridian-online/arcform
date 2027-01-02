//! The shell arc runs every `command:` on.
//!
//! A `command:` on a step, a hook or a precondition, and a `tool:` precondition's
//! `version:`, runs on brush, a bash-compatible shell written in Rust, built into arc at
//! the version pinned in `Cargo.toml`. arc does not ask the machine for `sh`, so a line
//! means the same on a laptop and in CI whichever shell each has. The programs the line
//! calls (`curl`, `awk`, `python3`) still come from the machine's `PATH`: the shell pins
//! itself, not them.
//!
//! Each line runs in a process of its own, `arc shell -c <line>`, started from the arc
//! executable that is running the Protocol. That keeps what a separate `sh` process gave:
//! a timeout stops the line by stopping its process, the line's standard output and error
//! are pipes arc reads as before, and a line that changes directory or sets a variable
//! changes nothing in arc.
//!
//! Before a run starts, arc parses every such line with brush's own parser and checks
//! every program it invokes against the line's allowed set, naming where each offending
//! line sits in `arcform.yaml`, so a syntax error or undeclared external program stops
//! the run before its first step rather than partway through.
//!
//! See `docs/COMMAND_SHELL.md` for why brush, the allowed-programs contract, and the
//! other shells weighed against it.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::path::PathBuf;
use std::process::Command;

use serde::Serialize;

/// The brush release arc runs commands on, as `Cargo.toml` pins `brush-core`. Keep the two
/// in step: `the_pinned_brush_is_the_one_cargo_resolved` reads `Cargo.lock` to check.
pub(crate) const BRUSH_VERSION: &str = "0.6.0";

/// The subcommand of `arc` that runs one line on the shell.
pub(crate) const SUBCOMMAND: &str = "shell";

/// The 11 POSIX file and path utilities allowed in any `command:` line without a `tool:`
/// precondition. Sorted for binary search.
const CORE_UTILITIES: &[&str] = &[
    "basename", "cat", "cp", "dirname", "head", "ln", "mkdir", "mv", "rm", "tail", "touch",
];

/// Brush `BashMode` builtins allowed in any `command:` line without declaration.
/// Kept in step with `brush_builtins::default_builtins(BuiltinSet::BashMode)` by
/// `tests::builtin_lists_match_brush_bash_mode` (under `#[cfg(feature = "cli")]`).
const ALLOWED_BUILTINS: &[&str] = &[
    ":", "[", "bg", "break", "caller", "cd", "continue", "declare", "dirs", "disown", "echo",
    "exit", "export", "false", "fg", "getopts", "help", "history", "jobs", "kill", "let", "local",
    "logout", "popd", "printf", "pushd", "pwd", "read", "readonly", "return", "set", "shift",
    "shopt", "suspend", "test", "times", "true", "type", "typeset", "ulimit", "umask", "unalias",
    "unset", "wait",
];

/// Brush `BashMode` builtins that wrap another command or builtin; unwrapped and checked
/// against the allowed set rather than accepted blindly. Kept here for the pin test.
#[cfg(all(test, feature = "cli"))]
const WRAPPER_BUILTINS: &[&str] = &["builtin", "command", "exec"];

/// Brush `BashMode` builtins refused outright because they execute unparsed code strings,
/// alias or remap command lookup, disable builtins, or run interactive callbacks.
const REFUSED_BUILTINS: &[&str] = &[
    ".",
    "alias",
    "bind",
    "compgen",
    "complete",
    "compopt",
    "enable",
    "eval",
    "fc",
    "hash",
    "mapfile",
    "readarray",
    "source",
    "trap",
];

/// Programs a `command:` line may invoke beyond the core set (allowed builtins, `arc run`
/// and the 11 core file/path utilities).
#[derive(Debug, Default, Clone)]
pub(crate) struct AllowedPrograms {
    /// Bare program names declared via `tool: { name: ... }`.
    pub(crate) names: BTreeSet<String>,
    /// Lexically normalised paths declared via `tool: { path: ... }`.
    pub(crate) paths: BTreeSet<String>,
    /// Environment variable names whose expansion alone is an allowed command word:
    /// `tool: { env: ... }` variables on a step, or `"ARC_TOOL"` inside a `tool:` `version:`.
    pub(crate) env_vars: BTreeSet<String>,
}

impl AllowedPrograms {
    /// Only the core set (used for lifecycle hooks).
    pub(crate) fn core() -> Self {
        Self::default()
    }

    /// Core set plus `$ARC_TOOL` (used for a `tool:` precondition's `version:` command).
    pub(crate) fn with_arc_tool() -> Self {
        let mut allowed = Self::default();
        allowed.env_vars.insert("ARC_TOOL".to_string());
        allowed
    }

    /// Core set plus every `tool:` precondition declared on a step (used for that step's
    /// `command:` and its `command:` preconditions).
    pub(crate) fn from_tools<'a>(
        tools: impl IntoIterator<Item = &'a crate::precondition::ToolConfig>,
    ) -> Self {
        let mut allowed = Self::default();
        for tool in tools {
            if let Some(name) = tool
                .name
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                allowed.names.insert(name.to_string());
            }
            if let Some(path) = tool
                .path
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                allowed
                    .paths
                    .insert(crate::manifest::normalize_declared_path(path));
            }
            if let Some(var) = tool.trimmed_env() {
                allowed.env_vars.insert(var.to_string());
            }
        }
        allowed
    }
}

/// How brush reads a line: bash syntax, not POSIX `sh` mode, which is what `arc shell`
/// runs it with (brush's defaults for a shell built without `--posix` or `--sh`).
fn parser_options() -> brush_parser::ParserOptions {
    brush_parser::ParserOptions {
        enable_extended_globbing: true,
        posix_mode: false,
        sh_mode: false,
        tilde_expansion_at_word_start: true,
        tilde_expansion_after_colon: false,
        ..Default::default()
    }
}

fn parse_program(line: &str) -> std::result::Result<brush_parser::ast::Program, String> {
    let mut parser = brush_parser::Parser::new(line.as_bytes(), &parser_options());
    parser.parse_program().map_err(|e| e.to_string())
}

/// Parse `line` as the shell will before running it. The error is brush's own message.
pub(crate) fn parse(line: &str) -> std::result::Result<(), String> {
    parse_program(line).map(|_| ())
}

/// One fault found in a step's shell command line (either a shell syntax error or a
/// disallowed program or construct), with its place as `arc run` names it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CommandFault {
    /// Where the offending line sits in `arcform.yaml`, as `arc run` names it
    /// (for example `"step 'fetch', command"`, `"step 'fetch', precondition command"`,
    /// or `"step 'fetch', tool version"`).
    pub place: String,
    /// Why the line was refused.
    pub reason: String,
}

impl fmt::Display for CommandFault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.place, self.reason)
    }
}

/// One shell line a step or hook runs, with its place in `arcform.yaml` and the
/// programs allowed in that slot beyond the core set.
pub(crate) struct CommandLine<'a> {
    pub(crate) place: String,
    pub(crate) line: &'a str,
    pub(crate) allowed: AllowedPrograms,
}

/// Collect every shell line `step` runs (its `command:`, any `command:`
/// preconditions, and any `tool:` precondition `version:` lines — recursing into
/// inner steps when `step` is a block), each with its place as `arc run` names it
/// and its allowed-programs set.
pub(crate) fn step_command_lines<'a>(
    step: &'a crate::manifest::Step,
    out: &mut Vec<CommandLine<'a>>,
) {
    let place = format!("step '{}'", step.name);
    let step_tools = step.preconditions.iter().filter_map(|p| match p {
        crate::precondition::Precondition::Tool { tool } => Some(tool),
        _ => None,
    });
    let step_allowed = AllowedPrograms::from_tools(step_tools);
    if let Some(command) = &step.command {
        out.push(CommandLine {
            place: format!("{place}, command"),
            line: command.as_str(),
            allowed: step_allowed.clone(),
        });
    }
    for precondition in &step.preconditions {
        match precondition {
            crate::precondition::Precondition::Command { command } => {
                out.push(CommandLine {
                    place: format!("{place}, precondition command"),
                    line: command.as_str(),
                    allowed: step_allowed.clone(),
                });
            }
            crate::precondition::Precondition::Tool { tool } => {
                if let Some(version) = &tool.version {
                    out.push(CommandLine {
                        place: format!("{place}, tool version"),
                        line: version.as_str(),
                        allowed: AllowedPrograms::with_arc_tool(),
                    });
                }
            }
            _ => {}
        }
    }
    if let Some(inner) = &step.steps {
        for child in inner {
            step_command_lines(child, out);
        }
    }
}

/// Check every shell command line on `step` (its `command:`, any `command:`
/// preconditions, and any `tool:` precondition `version:` lines — recursing into
/// inner steps when `step` is a block) with the same shell parser and
/// allowed-programs rules `arc run` applies before step 1.
///
/// Returns an empty list when every line parses and calls only allowed programs
/// and constructs. Otherwise returns each fault in order with its place as
/// `arc run` names it.
pub fn check_step_commands(step: &crate::manifest::Step) -> Vec<CommandFault> {
    let mut lines = Vec::new();
    step_command_lines(step, &mut lines);
    let mut faults = Vec::new();
    for entry in lines {
        if let Err(reasons) = check_allowed(entry.line, &entry.allowed) {
            for reason in reasons {
                faults.push(CommandFault {
                    place: entry.place.clone(),
                    reason,
                });
            }
        }
    }
    faults
}

/// Check that every program and construct in `line` is allowed under `allowed`.
/// Returns `Ok(())` when allowed, or `Err(reasons)` listing every offending call in order.
pub(crate) fn check_allowed(
    line: &str,
    allowed: &AllowedPrograms,
) -> std::result::Result<(), Vec<String>> {
    let program = match parse_program(line) {
        Ok(program) => program,
        Err(reason) => return Err(vec![format!("cannot parse command line: {reason}")]),
    };
    let mut checker = AllowedChecker {
        allowed,
        refusals: Vec::new(),
    };
    let mut scope = CheckScope::default();
    checker.check_program(&program, &mut scope);
    if checker.refusals.is_empty() {
        Ok(())
    } else {
        Err(checker.refusals)
    }
}

/// Prompt variables expanded by brush during prompt/trace evaluation (with `promptvars`
/// enabled by default, `PS4='$(...) '` executes command substitutions under `set -x`).
/// Sorted for binary search.
const PROMPT_VARS: &[&str] = &["BRUSH_PS_ALT", "PS0", "PS1", "PS2", "PS4"];

#[derive(Default, Clone, PartialEq, Eq)]
struct FunctionSummary {
    changes_dir: bool,
    uses_cwd_tool: bool,
    uses_unquoted_env_tool: bool,
    modifies_ifs: bool,
    unset_functions: BTreeSet<String>,
    clears_all_functions: bool,
    called_outer_functions: BTreeSet<String>,
    redefined_functions: BTreeMap<String, FunctionSummary>,
}

impl FunctionSummary {
    fn merge_from(&mut self, other: &FunctionSummary) {
        self.changes_dir |= other.changes_dir;
        self.uses_cwd_tool |= other.uses_cwd_tool;
        self.uses_unquoted_env_tool |= other.uses_unquoted_env_tool;
        self.modifies_ifs |= other.modifies_ifs;
        self.unset_functions
            .extend(other.unset_functions.iter().cloned());
        self.clears_all_functions |= other.clears_all_functions;
        self.called_outer_functions
            .extend(other.called_outer_functions.iter().cloned());
        for (name, summary) in &other.redefined_functions {
            self.redefined_functions
                .entry(name.clone())
                .and_modify(|existing| existing.merge_from(summary))
                .or_insert_with(|| summary.clone());
        }
    }
}

#[derive(Default, Clone)]
struct CheckScope {
    functions: BTreeMap<String, FunctionSummary>,
    dir_changed: bool,
    used_cwd_tool: bool,
    used_unquoted_env_tool: bool,
    ifs_modified: bool,
    unset_functions: BTreeSet<String>,
    clears_all_functions: bool,
    defined_in_body: BTreeSet<String>,
    called_outer_functions: BTreeSet<String>,
    redefined_functions: BTreeMap<String, FunctionSummary>,
}

enum ResolvedWord {
    Literal(String),
    EnvVar { name: String, quoted: bool },
    Dynamic,
}

enum ArgItem<'a> {
    Word(&'a brush_parser::ast::Word),
    Assignment(
        &'a brush_parser::ast::Assignment,
        &'a brush_parser::ast::Word,
    ),
    Dynamic,
}

impl<'a> ArgItem<'a> {
    fn raw_text(&self) -> &str {
        match self {
            ArgItem::Word(w) | ArgItem::Assignment(_, w) => w.value.as_str(),
            ArgItem::Dynamic => "<process substitution>",
        }
    }
}

struct AllowedChecker<'a> {
    allowed: &'a AllowedPrograms,
    refusals: Vec<String>,
}

impl<'a> AllowedChecker<'a> {
    fn is_protected_var(&self, name: &str) -> bool {
        name == "PATH"
            || PROMPT_VARS.binary_search(&name).is_ok()
            || self.allowed.env_vars.contains(name)
    }

    fn record_var_write(&mut self, name: &str, scope: &mut CheckScope, how: &str) {
        if name == "IFS" {
            scope.ifs_modified = true;
        }
        if self.is_protected_var(name) {
            self.refusals.push(format!("{how} '{name}' is not allowed"));
        }
    }

    fn check_program(&mut self, program: &brush_parser::ast::Program, scope: &mut CheckScope) {
        for complete in &program.complete_commands {
            self.check_compound_list(complete, scope);
        }
    }

    fn check_compound_list(
        &mut self,
        list: &brush_parser::ast::CompoundList,
        scope: &mut CheckScope,
    ) {
        for item in &list.0 {
            if matches!(item.1, brush_parser::ast::SeparatorOperator::Async) {
                // Background items run on a cloned shell in brush, so their function
                // definitions and scope changes never reach later commands in the parent,
                // while usage facts (cwd/env tools and outer callees) still apply to the
                // enclosing function's summary.
                let mut bg_scope = scope.clone();
                self.check_and_or_list(&item.0, &mut bg_scope);
                Self::merge_usage_facts(scope, &bg_scope);
            } else {
                self.check_and_or_list(&item.0, scope);
            }
        }
    }

    fn check_and_or_list(&mut self, list: &brush_parser::ast::AndOrList, scope: &mut CheckScope) {
        self.check_pipeline(&list.first, scope);
        for additional in &list.additional {
            match additional {
                brush_parser::ast::AndOr::And(pipeline)
                | brush_parser::ast::AndOr::Or(pipeline) => {
                    // Right-hand `&&`/`||` operands execute conditionally, so check them
                    // on a cloned scope and merge conservative effects without leaking
                    // conditional function definitions.
                    let mut branch_scope = scope.clone();
                    self.check_pipeline(pipeline, &mut branch_scope);
                    Self::merge_branch_effects(scope, &branch_scope);
                }
            }
        }
    }

    fn check_pipeline(&mut self, pipeline: &brush_parser::ast::Pipeline, scope: &mut CheckScope) {
        if pipeline.seq.len() > 1 {
            // Each stage of a multi-stage pipeline runs in a subshell in bash.
            for cmd in &pipeline.seq {
                let mut stage_scope = scope.clone();
                self.check_command(cmd, &mut stage_scope);
                Self::merge_usage_facts(scope, &stage_scope);
            }
        } else if let Some(cmd) = pipeline.seq.first() {
            self.check_command(cmd, scope);
        }
    }

    fn check_command(&mut self, command: &brush_parser::ast::Command, scope: &mut CheckScope) {
        use brush_parser::ast::Command as AstCommand;
        match command {
            AstCommand::Simple(simple) => self.check_simple_command(simple, scope),
            AstCommand::Compound(compound, redirects) => {
                self.check_compound_command(compound, scope);
                if let Some(redirects) = redirects {
                    self.check_redirect_list(redirects, scope);
                }
            }
            AstCommand::Function(def) => {
                // Check the body in a clean execution context (inheriting functions
                // already defined plus self-recursion) to capture whether the body
                // changes directory, modifies IFS, or invokes a cwd-dependent tool.
                let mut body_scope = CheckScope {
                    functions: scope.functions.clone(),
                    ..CheckScope::default()
                };
                body_scope
                    .functions
                    .insert(def.fname.value.clone(), FunctionSummary::default());
                body_scope.defined_in_body.insert(def.fname.value.clone());
                self.check_compound_command(&def.body.0, &mut body_scope);
                if let Some(redirects) = &def.body.1 {
                    self.check_redirect_list(redirects, &mut body_scope);
                }
                let summary = FunctionSummary {
                    changes_dir: body_scope.dir_changed,
                    uses_cwd_tool: body_scope.used_cwd_tool,
                    uses_unquoted_env_tool: body_scope.used_unquoted_env_tool,
                    modifies_ifs: body_scope.ifs_modified,
                    unset_functions: body_scope.unset_functions,
                    clears_all_functions: body_scope.clears_all_functions,
                    called_outer_functions: body_scope.called_outer_functions,
                    redefined_functions: body_scope.redefined_functions,
                };
                scope.defined_in_body.insert(def.fname.value.clone());
                scope
                    .redefined_functions
                    .entry(def.fname.value.clone())
                    .and_modify(|existing| existing.merge_from(&summary))
                    .or_insert_with(|| summary.clone());
                scope.functions.insert(def.fname.value.clone(), summary);
            }
        }
    }

    fn check_compound_command(
        &mut self,
        compound: &brush_parser::ast::CompoundCommand,
        scope: &mut CheckScope,
    ) {
        use brush_parser::ast::CompoundCommand;
        match compound {
            CompoundCommand::Arithmetic(arith) => {
                self.check_arithmetic_expr(&arith.expr.value, scope);
            }
            CompoundCommand::ArithmeticForClause(for_clause) => {
                if let Some(init) = &for_clause.initializer {
                    self.check_arithmetic_expr(&init.value, scope);
                }
                self.check_loop_body(scope, |this, loop_scope| {
                    if let Some(cond) = &for_clause.condition {
                        this.check_arithmetic_expr(&cond.value, loop_scope);
                    }
                    let mut body_scope = loop_scope.clone();
                    this.check_compound_list(&for_clause.body.list, &mut body_scope);
                    Self::merge_branch_effects(loop_scope, &body_scope);
                    if let Some(upd) = &for_clause.updater {
                        this.check_arithmetic_expr(&upd.value, loop_scope);
                    }
                });
            }
            CompoundCommand::BraceGroup(group) => {
                self.check_compound_list(&group.list, scope);
            }
            CompoundCommand::Subshell(subshell) => {
                let mut sub_scope = scope.clone();
                self.check_compound_list(&subshell.list, &mut sub_scope);
                Self::merge_usage_facts(scope, &sub_scope);
            }
            CompoundCommand::ForClause(for_clause) => {
                self.record_var_write(&for_clause.variable_name, scope, "assigning");
                if let Some(values) = &for_clause.values {
                    for value in values {
                        self.check_word_expansions(&value.value, false, scope);
                    }
                }
                self.check_loop_body(scope, |this, loop_scope| {
                    let mut body_scope = loop_scope.clone();
                    this.check_compound_list(&for_clause.body.list, &mut body_scope);
                    Self::merge_branch_effects(loop_scope, &body_scope);
                });
            }
            CompoundCommand::CaseClause(case_clause) => {
                self.check_word_expansions(&case_clause.value.value, false, scope);
                for item in &case_clause.cases {
                    for pattern in &item.patterns {
                        self.check_word_expansions(&pattern.value, false, scope);
                    }
                    if let Some(cmd) = &item.cmd {
                        let mut branch_scope = scope.clone();
                        self.check_compound_list(cmd, &mut branch_scope);
                        Self::merge_branch_effects(scope, &branch_scope);
                    }
                }
            }
            CompoundCommand::IfClause(if_clause) => {
                let mut cond_scope = scope.clone();
                self.check_compound_list(&if_clause.condition, &mut cond_scope);
                Self::merge_branch_effects(scope, &cond_scope);

                let mut then_scope = scope.clone();
                self.check_compound_list(&if_clause.then, &mut then_scope);
                Self::merge_branch_effects(scope, &then_scope);

                if let Some(elses) = &if_clause.elses {
                    for else_clause in elses {
                        if let Some(cond) = &else_clause.condition {
                            let mut elif_cond = scope.clone();
                            self.check_compound_list(cond, &mut elif_cond);
                            Self::merge_branch_effects(scope, &elif_cond);
                        }
                        let mut else_scope = scope.clone();
                        self.check_compound_list(&else_clause.body, &mut else_scope);
                        Self::merge_branch_effects(scope, &else_scope);
                    }
                }
            }
            CompoundCommand::WhileClause(clause) | CompoundCommand::UntilClause(clause) => {
                self.check_loop_body(scope, |this, loop_scope| {
                    let mut cond_scope = loop_scope.clone();
                    this.check_compound_list(&clause.0, &mut cond_scope);
                    Self::merge_branch_effects(loop_scope, &cond_scope);

                    let mut body_scope = loop_scope.clone();
                    this.check_compound_list(&clause.1.list, &mut body_scope);
                    Self::merge_branch_effects(loop_scope, &body_scope);
                });
            }
            CompoundCommand::Coprocess(coproc) => {
                let mut sub_scope = scope.clone();
                self.check_command(&coproc.body, &mut sub_scope);
                Self::merge_usage_facts(scope, &sub_scope);
            }
            CompoundCommand::ExtendedTest(test) => {
                self.check_extended_test_expr(&test.expr, scope);
            }
        }
    }

    /// Re-run a loop iteration to a bounded fixed point while an iteration changes
    /// directory, modifies `IFS`, removes a local function, or redefines a function with
    /// new effects, catching back-edge calls on later iterations without duplicating
    /// earlier-pass refusal messages.
    fn check_loop_body(
        &mut self,
        scope: &mut CheckScope,
        mut run_iteration: impl FnMut(&mut Self, &mut CheckScope),
    ) {
        let before_refusals = self.refusals.len();
        let mut snapshot = (
            scope.dir_changed,
            scope.ifs_modified,
            scope.functions.clone(),
        );
        run_iteration(self, scope);
        for _ in 0..8 {
            let after = (
                scope.dir_changed,
                scope.ifs_modified,
                scope.functions.clone(),
            );
            if after == snapshot {
                break;
            }
            snapshot = after;
            let pass_start = self.refusals.len();
            let mut next_scope = scope.clone();
            run_iteration(self, &mut next_scope);
            Self::merge_branch_effects(scope, &next_scope);
            let extra = self.refusals.split_off(pass_start);
            for msg in extra {
                if !self.refusals[before_refusals..].contains(&msg) {
                    self.refusals.push(msg);
                }
            }
        }
    }

    /// Propagate usage facts (`used_cwd_tool`, `used_unquoted_env_tool`, and outer
    /// callees) from an isolated child scope (subshell, background job, pipeline stage,
    /// substitution, coprocess) without leaking its state mutations.
    fn merge_usage_facts(parent: &mut CheckScope, child: &CheckScope) {
        parent.used_cwd_tool |= child.used_cwd_tool;
        parent.used_unquoted_env_tool |= child.used_unquoted_env_tool;
        for callee in &child.called_outer_functions {
            if !parent.defined_in_body.contains(callee) {
                parent.called_outer_functions.insert(callee.clone());
            }
        }
    }

    /// Propagate conservative side effects (`dir_changed`, `used_cwd_tool`, `ifs_modified`,
    /// function removals, and function redefinitions) from a conditional or loop body
    /// without letting conditional function definitions become unconditionally available
    /// after the branch.
    fn merge_branch_effects(parent: &mut CheckScope, branch: &CheckScope) {
        Self::merge_usage_facts(parent, branch);
        parent.dir_changed |= branch.dir_changed;
        parent.ifs_modified |= branch.ifs_modified;
        parent.functions.retain(|k, parent_summary| {
            if let Some(branch_summary) = branch.functions.get(k) {
                parent_summary.merge_from(branch_summary);
                true
            } else {
                false
            }
        });
        parent
            .unset_functions
            .extend(branch.unset_functions.iter().cloned());
        parent.clears_all_functions |= branch.clears_all_functions;
        for (name, summary) in &branch.redefined_functions {
            parent
                .redefined_functions
                .entry(name.clone())
                .and_modify(|existing| existing.merge_from(summary))
                .or_insert_with(|| summary.clone());
        }
    }

    /// Resolve a function's effective summary against the definitions currently in scope
    /// at the call site, traversing transitively called outer functions with cycle
    /// protection and collecting any outer callees that have since been unset.
    fn resolve_function_summary(
        name: &str,
        functions: &BTreeMap<String, FunctionSummary>,
    ) -> (FunctionSummary, Vec<String>) {
        let mut combined = FunctionSummary::default();
        let mut missing_callees = Vec::new();
        let mut visited = BTreeSet::new();
        let mut stack = vec![name.to_string()];
        while let Some(current) = stack.pop() {
            if !visited.insert(current.clone()) {
                continue;
            }
            if let Some(summary) = functions.get(&current) {
                combined.merge_from(summary);
                for callee in &summary.called_outer_functions {
                    if functions.contains_key(callee) {
                        if !visited.contains(callee) {
                            stack.push(callee.clone());
                        }
                    } else if !missing_callees.contains(callee) {
                        missing_callees.push(callee.clone());
                    }
                }
            }
        }
        (combined, missing_callees)
    }

    fn check_extended_test_expr(
        &mut self,
        expr: &brush_parser::ast::ExtendedTestExpr,
        scope: &mut CheckScope,
    ) {
        use brush_parser::ast::ExtendedTestExpr;
        match expr {
            ExtendedTestExpr::And(l, r) | ExtendedTestExpr::Or(l, r) => {
                self.check_extended_test_expr(l, scope);
                self.check_extended_test_expr(r, scope);
            }
            ExtendedTestExpr::Not(inner) | ExtendedTestExpr::Parenthesized(inner) => {
                self.check_extended_test_expr(inner, scope);
            }
            ExtendedTestExpr::UnaryTest(_, word) => {
                self.check_word_expansions(&word.value, false, scope);
            }
            ExtendedTestExpr::BinaryTest(_, left, right) => {
                self.check_word_expansions(&left.value, false, scope);
                self.check_word_expansions(&right.value, false, scope);
            }
        }
    }

    fn check_simple_command(
        &mut self,
        simple: &brush_parser::ast::SimpleCommand,
        scope: &mut CheckScope,
    ) {
        use brush_parser::ast::CommandPrefixOrSuffixItem as Item;

        let mut prefix_ifs_modified = false;
        if let Some(prefix) = &simple.prefix {
            for item in &prefix.0 {
                match item {
                    Item::AssignmentWord(assignment, _) => {
                        self.check_assignment(assignment, scope, &mut prefix_ifs_modified);
                    }
                    Item::IoRedirect(redirect) => self.check_redirect(redirect, scope),
                    Item::Word(word) => self.check_word_expansions(&word.value, false, scope),
                    Item::ProcessSubstitution(_, subshell) => {
                        let mut sub_scope = scope.clone();
                        self.check_compound_list(&subshell.list, &mut sub_scope);
                        Self::merge_usage_facts(scope, &sub_scope);
                    }
                }
            }
        }

        let mut args: Vec<ArgItem<'_>> = Vec::new();
        if let Some(suffix) = &simple.suffix {
            for item in &suffix.0 {
                match item {
                    Item::Word(word) => {
                        self.check_word_expansions(&word.value, false, scope);
                        args.push(ArgItem::Word(word));
                    }
                    Item::AssignmentWord(assignment, word) => {
                        // brush-parser's suffix grammar parses any unquoted `NAME=val`
                        // argument as `AssignmentWord` regardless of command (e.g.
                        // `echo PATH=$PATH`). Only check its expansions here; variable
                        // writes are enforced when the command is a declaration builtin.
                        self.check_assignment_expansions(assignment, scope);
                        args.push(ArgItem::Assignment(assignment, word));
                    }
                    Item::IoRedirect(redirect) => self.check_redirect(redirect, scope),
                    Item::ProcessSubstitution(_, subshell) => {
                        let mut sub_scope = scope.clone();
                        self.check_compound_list(&subshell.list, &mut sub_scope);
                        Self::merge_usage_facts(scope, &sub_scope);
                        args.push(ArgItem::Dynamic);
                    }
                }
            }
        }

        let Some(cmd_word) = &simple.word_or_name else {
            // Standalone assignment or redirect-only command: prefix IFS persists in scope.
            scope.ifs_modified |= prefix_ifs_modified;
            return;
        };

        self.check_word_expansions(&cmd_word.value, false, scope);

        // If a prefix assignment touched IFS on this command (e.g. `IFS=/ $MY_TOOL`),
        // make that visible during invocation checking without leaking past a normal
        // external/non-special command (e.g. `IFS=, read -r a b`).
        let saved_ifs = scope.ifs_modified;
        scope.ifs_modified |= prefix_ifs_modified;
        self.check_invocation(cmd_word, &args, scope, true, false);
        if !saved_ifs && prefix_ifs_modified {
            scope.ifs_modified = false;
        }
    }

    fn check_assignment(
        &mut self,
        assignment: &brush_parser::ast::Assignment,
        scope: &mut CheckScope,
        ifs_modified: &mut bool,
    ) {
        let base_name = assignment.name.base_name();
        if base_name == "IFS" {
            *ifs_modified = true;
        }
        if self.is_protected_var(base_name) {
            self.refusals
                .push(format!("assigning '{base_name}' is not allowed"));
        }
        self.check_assignment_expansions(assignment, scope);
    }

    fn check_assignment_expansions(
        &mut self,
        assignment: &brush_parser::ast::Assignment,
        scope: &mut CheckScope,
    ) {
        if let brush_parser::ast::AssignmentName::ArrayElementName(_, index) = &assignment.name {
            self.check_arithmetic_expr(index, scope);
        }
        match &assignment.value {
            brush_parser::ast::AssignmentValue::Scalar(word) => {
                self.check_word_expansions(&word.value, false, scope);
            }
            brush_parser::ast::AssignmentValue::Array(elements) => {
                for (key, value) in elements {
                    if let Some(key) = key {
                        self.check_word_expansions(&key.value, false, scope);
                    }
                    self.check_word_expansions(&value.value, false, scope);
                }
            }
        }
    }

    fn check_redirect_list(
        &mut self,
        redirects: &brush_parser::ast::RedirectList,
        scope: &mut CheckScope,
    ) {
        for redirect in &redirects.0 {
            self.check_redirect(redirect, scope);
        }
    }

    fn check_redirect(&mut self, redirect: &brush_parser::ast::IoRedirect, scope: &mut CheckScope) {
        use brush_parser::ast::{IoFileRedirectTarget, IoRedirect};
        match redirect {
            IoRedirect::File(_, _, target) => match target {
                IoFileRedirectTarget::Filename(word) | IoFileRedirectTarget::Duplicate(word) => {
                    self.check_word_expansions(&word.value, false, scope);
                }
                IoFileRedirectTarget::Fd(_) => {}
                IoFileRedirectTarget::ProcessSubstitution(_, subshell) => {
                    let mut sub_scope = scope.clone();
                    self.check_compound_list(&subshell.list, &mut sub_scope);
                    Self::merge_usage_facts(scope, &sub_scope);
                }
            },
            IoRedirect::HereDocument(_, here_doc) => {
                if here_doc.requires_expansion {
                    match brush_parser::word::parse_heredoc(&here_doc.doc.value, &parser_options())
                    {
                        Ok(pieces) => self.check_word_pieces(&pieces, true, scope),
                        Err(e) => self.refusals.push(format!("cannot parse heredoc: {e}")),
                    }
                }
            }
            IoRedirect::HereString(_, word) | IoRedirect::OutputAndError(word, _) => {
                self.check_word_expansions(&word.value, false, scope);
            }
        }
    }

    fn check_invocation(
        &mut self,
        cmd_word: &brush_parser::ast::Word,
        args: &[ArgItem<'_>],
        scope: &mut CheckScope,
        allow_functions: bool,
        builtins_only: bool,
    ) {
        match resolve_word(&cmd_word.value) {
            ResolvedWord::Dynamic => {
                self.refusals.push(format!(
                    "dynamic command word '{}' is not allowed",
                    cmd_word.value
                ));
            }
            ResolvedWord::EnvVar { name, quoted } => {
                if builtins_only {
                    self.refusals.push(format!(
                        "'{}' is not an allowed shell builtin",
                        cmd_word.value
                    ));
                } else if !self.allowed.env_vars.contains(&name) {
                    self.refusals.push(format!(
                        "dynamic command word '{}' is not allowed",
                        cmd_word.value
                    ));
                } else if scope.dir_changed {
                    self.refusals.push(format!(
                        "'${name}' cannot be invoked after changing directory"
                    ));
                } else if !quoted && scope.ifs_modified {
                    self.refusals.push(format!(
                        "unquoted '${name}' cannot be invoked after modifying IFS"
                    ));
                } else {
                    scope.used_cwd_tool = true;
                    if !quoted {
                        scope.used_unquoted_env_tool = true;
                    }
                }
            }
            ResolvedWord::Literal(name) => {
                if name.is_empty() {
                    self.refusals
                        .push("empty command word is not allowed".to_string());
                    return;
                }
                if REFUSED_BUILTINS.binary_search(&name.as_str()).is_ok() {
                    self.refusals
                        .push(format!("builtin '{name}' is not allowed"));
                    return;
                }
                if allow_functions && !builtins_only && scope.functions.contains_key(&name) {
                    let (summary, missing_callees) =
                        Self::resolve_function_summary(&name, &scope.functions);
                    for missing in missing_callees {
                        self.refusals.push(format!(
                            "function '{name}' calls '{missing}' which is no longer defined in this scope"
                        ));
                    }
                    if summary.uses_cwd_tool && scope.dir_changed {
                        self.refusals.push(format!(
                            "function '{name}' invokes a directory-dependent tool after changing directory"
                        ));
                    }
                    if summary.uses_unquoted_env_tool && scope.ifs_modified {
                        self.refusals.push(format!(
                            "function '{name}' invokes an unquoted env tool after modifying IFS"
                        ));
                    }
                    if !scope.defined_in_body.contains(&name) {
                        scope.called_outer_functions.insert(name.clone());
                    }
                    for callee in &summary.called_outer_functions {
                        if !scope.defined_in_body.contains(callee) {
                            scope.called_outer_functions.insert(callee.clone());
                        }
                    }
                    scope.dir_changed |= summary.changes_dir;
                    scope.used_cwd_tool |= summary.uses_cwd_tool;
                    scope.used_unquoted_env_tool |= summary.uses_unquoted_env_tool;
                    scope.ifs_modified |= summary.modifies_ifs;
                    for (redefined_name, redefined_summary) in &summary.redefined_functions {
                        if let Some(existing) = scope.functions.get_mut(redefined_name) {
                            existing.merge_from(redefined_summary);
                        }
                        scope
                            .redefined_functions
                            .entry(redefined_name.clone())
                            .and_modify(|existing| existing.merge_from(redefined_summary))
                            .or_insert_with(|| redefined_summary.clone());
                    }
                    if summary.clears_all_functions {
                        scope.functions.clear();
                        scope.clears_all_functions = true;
                    } else {
                        for removed in &summary.unset_functions {
                            scope.functions.remove(removed);
                            scope.unset_functions.insert(removed.clone());
                        }
                    }
                    return;
                }
                match name.as_str() {
                    "command" => {
                        self.check_command_wrapper(args, scope);
                        return;
                    }
                    "exec" => {
                        self.check_exec_wrapper(args, scope);
                        return;
                    }
                    "builtin" => {
                        self.check_builtin_wrapper(args, scope);
                        return;
                    }
                    _ => {}
                }
                if ALLOWED_BUILTINS.binary_search(&name.as_str()).is_ok() {
                    self.check_allowed_builtin_effects(&name, args, scope);
                    return;
                }
                if builtins_only {
                    self.refusals
                        .push(format!("'{name}' is not an allowed shell builtin"));
                    return;
                }
                if name == "arc" {
                    self.check_arc_invocation(args);
                    return;
                }
                if CORE_UTILITIES.binary_search(&name.as_str()).is_ok() {
                    return;
                }
                if name.contains('/') {
                    let normalised = crate::manifest::normalize_declared_path(&name);
                    if self.allowed.paths.contains(&normalised) {
                        if !name.starts_with('/') {
                            if scope.dir_changed {
                                self.refusals.push(format!(
                                    "relative declared tool '{name}' cannot be invoked after changing directory"
                                ));
                            } else {
                                scope.used_cwd_tool = true;
                            }
                        }
                        return;
                    }
                } else if self.allowed.names.contains(&name) {
                    return;
                }
                self.refusals
                    .push(format!("program '{name}' is not in the allowed set"));
            }
        }
    }

    fn check_command_wrapper(&mut self, args: &[ArgItem<'_>], scope: &mut CheckScope) {
        let mut idx = 0;
        let mut inspect_only = false;
        while idx < args.len() {
            let ArgItem::Word(word) = args[idx] else {
                break;
            };
            match resolve_word(&word.value) {
                ResolvedWord::Literal(s) if s == "--" => {
                    idx += 1;
                    break;
                }
                ResolvedWord::Literal(s) if s.starts_with('-') && s.len() > 1 => {
                    let mut valid = true;
                    for ch in s[1..].chars() {
                        match ch {
                            'p' => {}
                            'v' | 'V' => inspect_only = true,
                            _ => valid = false,
                        }
                    }
                    if !valid {
                        self.refusals.push(format!(
                            "unsupported flag '{s}' to 'command' is not allowed"
                        ));
                        return;
                    }
                    idx += 1;
                }
                ResolvedWord::Literal(_) => break,
                _ => {
                    self.refusals.push(format!(
                        "dynamic target '{}' to 'command' is not allowed",
                        word.value
                    ));
                    return;
                }
            }
        }
        if inspect_only {
            return;
        }
        let Some(target) = args.get(idx) else {
            return;
        };
        match target {
            ArgItem::Word(word) | ArgItem::Assignment(_, word) => {
                self.check_invocation(word, &args[idx + 1..], scope, false, false);
            }
            ArgItem::Dynamic => {
                self.refusals
                    .push("dynamic target to 'command' is not allowed".to_string());
            }
        }
    }

    fn check_exec_wrapper(&mut self, args: &[ArgItem<'_>], scope: &mut CheckScope) {
        let mut idx = 0;
        while idx < args.len() {
            let ArgItem::Word(word) = args[idx] else {
                break;
            };
            match resolve_word(&word.value) {
                ResolvedWord::Literal(s) if s == "--" => {
                    idx += 1;
                    break;
                }
                ResolvedWord::Literal(s) if s.starts_with('-') && s.len() > 1 => {
                    let chars: Vec<char> = s[1..].chars().collect();
                    let mut c = 0;
                    let mut takes_next = false;
                    while c < chars.len() {
                        match chars[c] {
                            'c' | 'l' => c += 1,
                            'a' => {
                                if c + 1 == chars.len() {
                                    takes_next = true;
                                }
                                break;
                            }
                            _ => {
                                self.refusals.push(format!(
                                    "unsupported flag '{s}' to 'exec' is not allowed"
                                ));
                                return;
                            }
                        }
                    }
                    idx += 1;
                    if takes_next {
                        idx += 1;
                    }
                }
                ResolvedWord::Literal(_) => break,
                _ => {
                    self.refusals.push(format!(
                        "dynamic target '{}' to 'exec' is not allowed",
                        word.value
                    ));
                    return;
                }
            }
        }
        let Some(target) = args.get(idx) else {
            return;
        };
        match target {
            ArgItem::Word(word) | ArgItem::Assignment(_, word) => {
                self.check_invocation(word, &args[idx + 1..], scope, false, false);
            }
            ArgItem::Dynamic => {
                self.refusals
                    .push("dynamic target to 'exec' is not allowed".to_string());
            }
        }
    }

    fn check_builtin_wrapper(&mut self, args: &[ArgItem<'_>], scope: &mut CheckScope) {
        let mut idx = 0;
        if let Some(ArgItem::Word(word)) = args.first()
            && matches!(resolve_word(&word.value), ResolvedWord::Literal(ref s) if s == "--")
        {
            idx = 1;
        }
        let Some(target) = args.get(idx) else {
            return;
        };
        match target {
            ArgItem::Word(word) | ArgItem::Assignment(_, word) => {
                self.check_invocation(word, &args[idx + 1..], scope, false, true);
            }
            ArgItem::Dynamic => {
                self.refusals
                    .push("dynamic target to 'builtin' is not allowed".to_string());
            }
        }
    }

    fn check_arc_invocation(&mut self, args: &[ArgItem<'_>]) {
        let mut idx = 0;
        while idx < args.len() {
            let ArgItem::Word(word) = args[idx] else {
                self.refusals
                    .push("only 'arc run' may be called from a manifest".to_string());
                return;
            };
            match resolve_word(&word.value) {
                ResolvedWord::Literal(s) if s == "--verbose" => idx += 1,
                ResolvedWord::Literal(s) if s == "--color" || s == "--author" => idx += 2,
                ResolvedWord::Literal(s)
                    if s.starts_with("--color=") || s.starts_with("--author=") =>
                {
                    idx += 1;
                }
                ResolvedWord::Literal(s) if s == "run" => return,
                ResolvedWord::Literal(s) => {
                    self.refusals.push(format!(
                        "'arc {s}' is not allowed (only 'arc run' may be called from a manifest)"
                    ));
                    return;
                }
                _ => {
                    self.refusals.push(format!(
                        "'arc {}' with dynamic subcommand is not allowed (only 'arc run' may be called from a manifest)",
                        word.value
                    ));
                    return;
                }
            }
        }
        self.refusals
            .push("bare 'arc' without 'run' is not allowed".to_string());
    }

    fn check_allowed_builtin_effects(
        &mut self,
        name: &str,
        args: &[ArgItem<'_>],
        scope: &mut CheckScope,
    ) {
        match name {
            "cd" | "pushd" | "popd" => {
                scope.dir_changed = true;
            }
            "export" | "declare" | "typeset" | "local" | "readonly" => {
                self.check_declaration_builtin(name, args, scope);
            }
            "unset" => self.check_unset_builtin(args, scope),
            "printf" => self.check_printf_builtin(args, scope),
            "read" => self.check_read_builtin(args, scope),
            "getopts" => self.check_getopts_builtin(args, scope),
            "let" => {
                for arg in args {
                    match arg {
                        ArgItem::Word(w) | ArgItem::Assignment(_, w) => {
                            let expr = match resolve_word(&w.value) {
                                ResolvedWord::Literal(s) => s,
                                _ => w.value.clone(),
                            };
                            self.check_arithmetic_expr(&expr, scope);
                        }
                        ArgItem::Dynamic => {}
                    }
                }
            }
            _ => {}
        }
    }

    fn check_declaration_builtin(
        &mut self,
        builtin: &str,
        args: &[ArgItem<'_>],
        scope: &mut CheckScope,
    ) {
        let can_nameref = matches!(builtin, "declare" | "typeset" | "local");
        let bare_shadows_local = matches!(builtin, "declare" | "typeset" | "local");
        let mut inspect_only = false;
        let mut after_double_dash = false;
        for arg in args {
            match arg {
                ArgItem::Assignment(assignment, _) => {
                    self.record_var_write(assignment.name.base_name(), scope, "assigning");
                }
                ArgItem::Word(word) => match resolve_word(&word.value) {
                    ResolvedWord::Literal(s) if !after_double_dash && s == "--" => {
                        after_double_dash = true;
                    }
                    ResolvedWord::Literal(s)
                        if !after_double_dash
                            && (s.starts_with('-') || s.starts_with('+'))
                            && s.len() > 1 =>
                    {
                        if can_nameref && s.starts_with('-') && s[1..].contains('n') {
                            self.refusals
                                .push(format!("nameref flag '{s}' on '{builtin}' is not allowed"));
                        }
                        if s.starts_with('-')
                            && s[1..].chars().any(|c| matches!(c, 'p' | 'f' | 'F'))
                        {
                            inspect_only = true;
                        }
                    }
                    ResolvedWord::Literal(s) => {
                        if let Some((lhs, _)) = s.split_once('=') {
                            let var = lhs.strip_suffix('+').unwrap_or(lhs);
                            let var = var.split('[').next().unwrap_or(var);
                            self.record_var_write(var, scope, "assigning");
                        } else if bare_shadows_local && !inspect_only {
                            self.record_var_write(&s, scope, "shadowing");
                        }
                    }
                    _ => {
                        self.refusals.push(format!(
                            "dynamic operand '{}' to '{builtin}' is not allowed",
                            word.value
                        ));
                    }
                },
                ArgItem::Dynamic => {
                    self.refusals.push(format!(
                        "dynamic operand '{}' to '{builtin}' is not allowed",
                        arg.raw_text()
                    ));
                }
            }
        }
    }

    fn check_unset_builtin(&mut self, args: &[ArgItem<'_>], scope: &mut CheckScope) {
        let mut saw_f = false;
        let mut saw_v = false;
        let mut after_double_dash = false;
        for arg in args {
            let ArgItem::Word(word) = arg else {
                self.refusals
                    .push("dynamic operand to 'unset' is not allowed".to_string());
                if !saw_v {
                    scope.functions.clear();
                    scope.clears_all_functions = true;
                }
                continue;
            };
            match resolve_word(&word.value) {
                ResolvedWord::Literal(s) if !after_double_dash && s == "--" => {
                    after_double_dash = true;
                }
                ResolvedWord::Literal(s)
                    if !after_double_dash && s.starts_with('-') && s.len() > 1 =>
                {
                    for ch in s[1..].chars() {
                        match ch {
                            'f' => saw_f = true,
                            'v' => saw_v = true,
                            _ => {}
                        }
                    }
                }
                ResolvedWord::Literal(name) => {
                    let only_functions = saw_f && !saw_v;
                    if !only_functions {
                        let base = name.split('[').next().unwrap_or(&name);
                        self.record_var_write(base, scope, "unsetting");
                    }
                    if !saw_v {
                        scope.functions.remove(&name);
                        scope.unset_functions.insert(name);
                    }
                }
                _ => {
                    let only_functions = saw_f && !saw_v;
                    if !only_functions {
                        self.refusals.push(format!(
                            "unsetting dynamic variable '{}' is not allowed",
                            word.value
                        ));
                    }
                    if !saw_v {
                        scope.functions.clear();
                        scope.clears_all_functions = true;
                    }
                }
            }
        }
    }

    fn check_printf_builtin(&mut self, args: &[ArgItem<'_>], scope: &mut CheckScope) {
        let mut idx = 0;
        while idx < args.len() {
            let ArgItem::Word(word) = args[idx] else {
                break;
            };
            match resolve_word(&word.value) {
                ResolvedWord::Literal(s) if s == "--" => break,
                ResolvedWord::Literal(s) if s == "-v" => {
                    match args.get(idx + 1) {
                        Some(ArgItem::Word(target)) => match resolve_word(&target.value) {
                            ResolvedWord::Literal(var) => {
                                let base = var.split('[').next().unwrap_or(&var);
                                self.record_var_write(base, scope, "assigning");
                            }
                            _ => {
                                self.refusals.push(format!(
                                    "assigning dynamic variable '{}' with 'printf -v' is not allowed",
                                    target.value
                                ));
                            }
                        },
                        Some(_) => {
                            self.refusals.push(
                                "assigning dynamic variable with 'printf -v' is not allowed"
                                    .to_string(),
                            );
                        }
                        None => {}
                    }
                    idx += 2;
                }
                ResolvedWord::Literal(s) if s.starts_with("-v") && s.len() > 2 => {
                    let var = &s[2..];
                    let base = var.split('[').next().unwrap_or(var);
                    self.record_var_write(base, scope, "assigning");
                    idx += 1;
                }
                _ => break,
            }
        }
    }

    fn check_read_builtin(&mut self, args: &[ArgItem<'_>], scope: &mut CheckScope) {
        let mut idx = 0;
        let mut saw_target = false;
        while idx < args.len() {
            let ArgItem::Word(word) = args[idx] else {
                saw_target = true;
                self.refusals
                    .push("assigning dynamic variable with 'read' is not allowed".to_string());
                idx += 1;
                continue;
            };
            match resolve_word(&word.value) {
                ResolvedWord::Literal(s) if s == "--" => {
                    idx += 1;
                    break;
                }
                ResolvedWord::Literal(s) if s.starts_with('-') && s.len() > 1 => {
                    let chars: Vec<char> = s[1..].chars().collect();
                    let mut c = 0;
                    let mut takes_next_value = false;
                    let mut takes_next_array = false;
                    while c < chars.len() {
                        match chars[c] {
                            'a' => {
                                saw_target = true;
                                if c + 1 < chars.len() {
                                    let var: String = chars[c + 1..].iter().collect();
                                    self.record_var_write(&var, scope, "assigning");
                                } else {
                                    takes_next_array = true;
                                }
                                break;
                            }
                            'd' | 'i' | 'n' | 'N' | 'p' | 't' | 'u' => {
                                if c + 1 == chars.len() {
                                    takes_next_value = true;
                                }
                                break;
                            }
                            _ => c += 1,
                        }
                    }
                    idx += 1;
                    if takes_next_array {
                        match args.get(idx) {
                            Some(ArgItem::Word(target)) => match resolve_word(&target.value) {
                                ResolvedWord::Literal(var) => {
                                    self.record_var_write(&var, scope, "assigning");
                                }
                                _ => {
                                    self.refusals.push(format!(
                                        "assigning dynamic variable '{}' with 'read -a' is not allowed",
                                        target.value
                                    ));
                                }
                            },
                            Some(_) => {
                                self.refusals.push(
                                    "assigning dynamic variable with 'read -a' is not allowed"
                                        .to_string(),
                                );
                            }
                            None => {}
                        }
                        idx += 1;
                    } else if takes_next_value {
                        idx += 1;
                    }
                }
                _ => break,
            }
        }
        for arg in &args[idx..] {
            saw_target = true;
            match arg {
                ArgItem::Word(word) => match resolve_word(&word.value) {
                    ResolvedWord::Literal(var) => {
                        self.record_var_write(&var, scope, "assigning");
                    }
                    _ => {
                        self.refusals.push(format!(
                            "assigning dynamic variable '{}' with 'read' is not allowed",
                            word.value
                        ));
                    }
                },
                _ => {
                    self.refusals
                        .push("assigning dynamic variable with 'read' is not allowed".to_string());
                }
            }
        }
        if !saw_target {
            self.record_var_write("REPLY", scope, "assigning");
        }
    }

    fn check_getopts_builtin(&mut self, args: &[ArgItem<'_>], scope: &mut CheckScope) {
        let mut idx = 0;
        if let Some(ArgItem::Word(word)) = args.first()
            && matches!(resolve_word(&word.value), ResolvedWord::Literal(ref s) if s == "--")
        {
            idx = 1;
        }
        let Some(target) = args.get(idx + 1) else {
            return;
        };
        match target {
            ArgItem::Word(word) => match resolve_word(&word.value) {
                ResolvedWord::Literal(var) => {
                    self.record_var_write(&var, scope, "assigning");
                }
                _ => {
                    self.refusals.push(format!(
                        "assigning dynamic variable '{}' with 'getopts' is not allowed",
                        word.value
                    ));
                }
            },
            _ => {
                self.refusals
                    .push("assigning dynamic variable with 'getopts' is not allowed".to_string());
            }
        }
    }

    fn check_word_expansions(
        &mut self,
        word: &str,
        in_double_quotes: bool,
        scope: &mut CheckScope,
    ) {
        let pieces = if in_double_quotes {
            brush_parser::word::parse_double_quoted_text(
                word,
                brush_parser::word::DoubleQuotedTextKind::WordInDoubleQuotes,
                &parser_options(),
            )
        } else {
            brush_parser::word::parse(word, &parser_options())
        };
        match pieces {
            Ok(pieces) => self.check_word_pieces(&pieces, in_double_quotes, scope),
            Err(e) => self
                .refusals
                .push(format!("cannot parse word '{word}': {e}")),
        }
    }

    fn check_word_pieces(
        &mut self,
        pieces: &[brush_parser::word::WordPieceWithSource],
        in_double_quotes: bool,
        scope: &mut CheckScope,
    ) {
        use brush_parser::word::{Parameter, ParameterExpr, WordPiece};
        for item in pieces {
            match &item.piece {
                WordPiece::Text(_)
                | WordPiece::SingleQuotedText(_)
                | WordPiece::AnsiCQuotedText(_)
                | WordPiece::TildeExpansion(_)
                | WordPiece::EscapeSequence(_) => {}
                WordPiece::DoubleQuotedSequence(inner)
                | WordPiece::GettextDoubleQuotedSequence(inner) => {
                    self.check_word_pieces(inner, true, scope);
                }
                WordPiece::CommandSubstitution(cmd)
                | WordPiece::BackquotedCommandSubstitution(cmd) => match parse_program(cmd) {
                    Ok(program) => {
                        let mut sub_scope = scope.clone();
                        self.check_program(&program, &mut sub_scope);
                        Self::merge_usage_facts(scope, &sub_scope);
                    }
                    Err(reason) => {
                        self.refusals.push(format!(
                            "cannot parse command substitution '{cmd}': {reason}"
                        ));
                    }
                },
                WordPiece::ArithmeticExpression(expr) => {
                    self.check_arithmetic_expr(&expr.value, scope);
                }
                WordPiece::ParameterExpansion(expr) => {
                    if let Some(Parameter::NamedWithIndex { index, .. }) = parameter_of_expr(expr) {
                        self.check_arithmetic_expr(index, scope);
                    }
                    match expr {
                        ParameterExpr::Parameter { .. }
                        | ParameterExpr::ParameterLength { .. }
                        | ParameterExpr::VariableNames { .. }
                        | ParameterExpr::MemberKeys { .. } => {}
                        ParameterExpr::Transform { parameter, op, .. } => {
                            if matches!(op, brush_parser::word::ParameterTransformOp::PromptExpand)
                            {
                                let name = parameter_name(parameter).unwrap_or("...");
                                self.refusals.push(format!(
                                    "prompt expansion '${{{name}@P}}' is not allowed"
                                ));
                            }
                        }
                        ParameterExpr::AssignDefaultValues {
                            parameter,
                            default_value,
                            ..
                        } => {
                            if let Some(name) = parameter_name(parameter) {
                                self.record_var_write(name, scope, "assigning");
                            }
                            if let Some(val) = default_value {
                                self.check_word_expansions(val, in_double_quotes, scope);
                            }
                        }
                        ParameterExpr::UseDefaultValues { default_value, .. } => {
                            if let Some(val) = default_value {
                                self.check_word_expansions(val, in_double_quotes, scope);
                            }
                        }
                        ParameterExpr::IndicateErrorIfNullOrUnset { error_message, .. } => {
                            if let Some(val) = error_message {
                                self.check_word_expansions(val, in_double_quotes, scope);
                            }
                        }
                        ParameterExpr::UseAlternativeValue {
                            alternative_value, ..
                        } => {
                            if let Some(val) = alternative_value {
                                self.check_word_expansions(val, in_double_quotes, scope);
                            }
                        }
                        ParameterExpr::RemoveSmallestSuffixPattern { pattern, .. }
                        | ParameterExpr::RemoveLargestSuffixPattern { pattern, .. }
                        | ParameterExpr::RemoveSmallestPrefixPattern { pattern, .. }
                        | ParameterExpr::RemoveLargestPrefixPattern { pattern, .. }
                        | ParameterExpr::UppercaseFirstChar { pattern, .. }
                        | ParameterExpr::UppercasePattern { pattern, .. }
                        | ParameterExpr::LowercaseFirstChar { pattern, .. }
                        | ParameterExpr::LowercasePattern { pattern, .. } => {
                            if let Some(pat) = pattern {
                                self.check_word_expansions(pat, false, scope);
                            }
                        }
                        ParameterExpr::Substring { offset, length, .. } => {
                            self.check_arithmetic_expr(&offset.value, scope);
                            if let Some(len) = length {
                                self.check_arithmetic_expr(&len.value, scope);
                            }
                        }
                        ParameterExpr::ReplaceSubstring {
                            pattern,
                            replacement,
                            ..
                        } => {
                            self.check_word_expansions(pattern, false, scope);
                            if let Some(rep) = replacement {
                                self.check_word_expansions(rep, false, scope);
                            }
                        }
                    }
                }
            }
        }
    }

    fn check_arithmetic_expr(&mut self, expr: &str, scope: &mut CheckScope) {
        if let Ok(pieces) = brush_parser::word::parse_double_quoted_text(
            expr,
            brush_parser::word::DoubleQuotedTextKind::WordInDoubleQuotes,
            &parser_options(),
        ) {
            self.check_word_pieces(&pieces, true, scope);
        }
        if let Ok(ast) = brush_parser::arithmetic::parse(expr) {
            self.check_arithmetic_ast(&ast, scope);
        } else {
            // If an arithmetic expression contains unexpanded `$...` so `arithmetic::parse`
            // declines it, refuse whole-identifier writes to a protected variable or IFS.
            if arithmetic_modifies_var(expr, "IFS") {
                scope.ifs_modified = true;
            }
            for protected in std::iter::once("PATH")
                .chain(PROMPT_VARS.iter().copied())
                .chain(self.allowed.env_vars.iter().map(String::as_str))
            {
                if arithmetic_modifies_var(expr, protected) {
                    self.refusals.push(format!(
                        "modifying '{protected}' in arithmetic expression '{expr}' is not allowed"
                    ));
                }
            }
        }
    }

    fn check_arithmetic_ast(
        &mut self,
        expr: &brush_parser::ast::ArithmeticExpr,
        scope: &mut CheckScope,
    ) {
        use brush_parser::ast::{ArithmeticExpr, ArithmeticTarget};
        match expr {
            ArithmeticExpr::Literal(_) => {}
            ArithmeticExpr::Reference(target) => {
                if let ArithmeticTarget::ArrayElement(_, idx) = target {
                    self.check_arithmetic_ast(idx, scope);
                }
            }
            ArithmeticExpr::UnaryOp(_, inner) => self.check_arithmetic_ast(inner, scope),
            ArithmeticExpr::BinaryOp(_, l, r) => {
                self.check_arithmetic_ast(l, scope);
                self.check_arithmetic_ast(r, scope);
            }
            ArithmeticExpr::Conditional(c, t, e) => {
                self.check_arithmetic_ast(c, scope);
                self.check_arithmetic_ast(t, scope);
                self.check_arithmetic_ast(e, scope);
            }
            ArithmeticExpr::Assignment(target, rhs)
            | ArithmeticExpr::BinaryAssignment(_, target, rhs) => {
                self.check_arithmetic_target_write(target, scope);
                self.check_arithmetic_ast(rhs, scope);
            }
            ArithmeticExpr::UnaryAssignment(_, target) => {
                self.check_arithmetic_target_write(target, scope);
            }
        }
    }

    fn check_arithmetic_target_write(
        &mut self,
        target: &brush_parser::ast::ArithmeticTarget,
        scope: &mut CheckScope,
    ) {
        match target {
            brush_parser::ast::ArithmeticTarget::Variable(name) => {
                self.record_var_write(name, scope, "assigning");
            }
            brush_parser::ast::ArithmeticTarget::ArrayElement(name, idx) => {
                self.record_var_write(name, scope, "assigning");
                self.check_arithmetic_ast(idx, scope);
            }
        }
    }
}

fn parameter_of_expr(
    expr: &brush_parser::word::ParameterExpr,
) -> Option<&brush_parser::word::Parameter> {
    use brush_parser::word::ParameterExpr;
    match expr {
        ParameterExpr::Parameter { parameter, .. }
        | ParameterExpr::UseDefaultValues { parameter, .. }
        | ParameterExpr::AssignDefaultValues { parameter, .. }
        | ParameterExpr::IndicateErrorIfNullOrUnset { parameter, .. }
        | ParameterExpr::UseAlternativeValue { parameter, .. }
        | ParameterExpr::ParameterLength { parameter, .. }
        | ParameterExpr::RemoveSmallestSuffixPattern { parameter, .. }
        | ParameterExpr::RemoveLargestSuffixPattern { parameter, .. }
        | ParameterExpr::RemoveSmallestPrefixPattern { parameter, .. }
        | ParameterExpr::RemoveLargestPrefixPattern { parameter, .. }
        | ParameterExpr::Substring { parameter, .. }
        | ParameterExpr::Transform { parameter, .. }
        | ParameterExpr::UppercaseFirstChar { parameter, .. }
        | ParameterExpr::UppercasePattern { parameter, .. }
        | ParameterExpr::LowercaseFirstChar { parameter, .. }
        | ParameterExpr::LowercasePattern { parameter, .. }
        | ParameterExpr::ReplaceSubstring { parameter, .. } => Some(parameter),
        ParameterExpr::VariableNames { .. } | ParameterExpr::MemberKeys { .. } => None,
    }
}

fn parameter_name(param: &brush_parser::word::Parameter) -> Option<&str> {
    match param {
        brush_parser::word::Parameter::Named(name)
        | brush_parser::word::Parameter::NamedWithIndex { name, .. }
        | brush_parser::word::Parameter::NamedWithAllIndices { name, .. } => Some(name.as_str()),
        brush_parser::word::Parameter::Positional(_)
        | brush_parser::word::Parameter::Special(_) => None,
    }
}

/// Whether raw arithmetic text `expr` contains a whole-identifier occurrence of `name`
/// targeted by an assignment or increment/decrement operator (`=`, `+=`, `-=`, etc.,
/// `++`, `--`), without false-positiving on comparisons (`==`, `>=`) or longer names
/// such as `MAX_PATH_LEN`.
fn arithmetic_modifies_var(expr: &str, name: &str) -> bool {
    let bytes = expr.as_bytes();
    let is_ident = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
    let mut start = 0;
    while let Some(rel) = expr[start..].find(name) {
        let idx = start + rel;
        let end = idx + name.len();
        start = idx + 1;

        let before_ok = idx == 0 || !is_ident(bytes[idx - 1]);
        let after_ok = end == bytes.len() || !is_ident(bytes[end]);
        if !before_ok || !after_ok {
            continue;
        }

        // Prefix `++` or `--` before the identifier (ignoring spaces).
        let before_trimmed = expr[..idx].trim_end();
        if before_trimmed.ends_with("++") || before_trimmed.ends_with("--") {
            return true;
        }

        // Optional `[...]` subscript after the identifier, then whitespace.
        let mut rest = expr[end..].trim_start();
        if rest.starts_with('[')
            && let Some(close) = rest.find(']')
        {
            rest = rest[close + 1..].trim_start();
        }
        if rest.starts_with("++") || rest.starts_with("--") {
            return true;
        }
        if rest.starts_with('=') && !rest.starts_with("==") {
            return true;
        }
        for op in ["+=", "-=", "*=", "/=", "%=", "<<=", ">>=", "&=", "^=", "|="] {
            if rest.starts_with(op) {
                return true;
            }
        }
    }
    false
}

/// Statically resolve a shell word into a plain literal string, a single direct environment
/// variable expansion (`$VAR` / `"$VAR"` / `${VAR}` / `"${VAR}"`), or dynamic/unresolvable.
fn resolve_word(raw: &str) -> ResolvedWord {
    use brush_parser::word::{Parameter, ParameterExpr, WordPiece};

    let Ok(pieces) = brush_parser::word::parse(raw, &parser_options()) else {
        return ResolvedWord::Dynamic;
    };
    if let [single] = pieces.as_slice() {
        match &single.piece {
            WordPiece::ParameterExpansion(ParameterExpr::Parameter {
                parameter: Parameter::Named(name),
                indirect: false,
            }) => {
                return ResolvedWord::EnvVar {
                    name: name.clone(),
                    quoted: false,
                };
            }
            WordPiece::DoubleQuotedSequence(inner) => {
                if let [inner_single] = inner.as_slice()
                    && let WordPiece::ParameterExpansion(ParameterExpr::Parameter {
                        parameter: Parameter::Named(name),
                        indirect: false,
                    }) = &inner_single.piece
                {
                    return ResolvedWord::EnvVar {
                        name: name.clone(),
                        quoted: true,
                    };
                }
            }
            _ => {}
        }
    }

    let mut out = String::new();
    if resolve_literal_pieces(&pieces, &mut out) {
        ResolvedWord::Literal(out)
    } else {
        ResolvedWord::Dynamic
    }
}

fn resolve_literal_pieces(
    pieces: &[brush_parser::word::WordPieceWithSource],
    out: &mut String,
) -> bool {
    use brush_parser::word::WordPiece;
    for item in pieces {
        match &item.piece {
            WordPiece::Text(s) | WordPiece::SingleQuotedText(s) => out.push_str(s),
            WordPiece::EscapeSequence(s) => {
                out.push_str(s.strip_prefix('\\').unwrap_or(s));
            }
            WordPiece::DoubleQuotedSequence(inner) => {
                if !resolve_literal_pieces(inner, out) {
                    return false;
                }
            }
            _ => return false,
        }
    }
    true
}

/// The arc executable to start `arc shell` from: the one running now. Under `cargo test`
/// the running executable is a test harness, so a unit test reaches the `arc` binary
/// Cargo builds beside it.
pub(crate) fn arc_executable() -> PathBuf {
    let running = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("arc"));
    if cfg!(test) {
        // target/<profile>/deps/arcform-<hash> -> target/<profile>/arc
        if let Some(profile) = running.parent().and_then(|deps| deps.parent()) {
            return profile.join(format!("arc{}", std::env::consts::EXE_SUFFIX));
        }
    }
    running
}

/// A process that runs `line` on arc's shell, for the caller to give its environment,
/// directory and pipes, as it would have given `sh -c <line>`.
/// Marks `PATH` and prompt variables read-only inside the shell before running `line`.
#[cfg(test)]
pub(crate) fn command(line: &str) -> Command {
    command_with_readonly(line, std::iter::empty::<&str>())
}

/// Like [`command`], additionally marking `extra_readonly` (for example a step's declared
/// `tool: { env: ... }` variables or `ARC_TOOL`) read-only inside brush before running `line`.
pub(crate) fn command_with_readonly<I, S>(line: &str, extra_readonly: I) -> Command
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut command = Command::new(arc_executable());
    command.arg(SUBCOMMAND);
    command.arg("--readonly-var").arg("PATH");
    for var in PROMPT_VARS {
        command.arg("--readonly-var").arg(var);
    }
    for var in extra_readonly {
        let name = var.as_ref().trim();
        if !name.is_empty() {
            command.arg("--readonly-var").arg(name);
        }
    }
    command.arg("-c").arg(line);
    command
}

/// Run `line` on brush in this process and return its exit status: the body of
/// `arc shell -c <line>`. No profile or rc file is read, so the machine's shell
/// configuration does not reach the line. When `readonly_vars` is non-empty (passed by
/// `arc run` / `arc test`, never by standalone `arc shell -c`), each named variable is
/// marked read-only in the shell before `line` executes so runtime indirection such as
/// arithmetic dereference (`x='PATH=5'; ((x))`) cannot overwrite protected variables.
///
/// A background job that only runs programs (`nohup cmd >log &`) is left running once
/// they start, as `sh -c` leaves it. Brush runs any other background job, such as the group
/// `{ sleep 1; touch x; } &`, as a task inside this process, so exiting at once would drop
/// it unrun: the line waits for it.
///
/// A step's timeout asks this process to stop with SIGTERM. Brush never replaces itself
/// with the line's program, as `sh` often does, and runs parts of a line (a command
/// substitution, a subshell, a compound pipeline stage) on threads that dropping the shell
/// does not reach. So every program brush starts is recorded as it starts, and on SIGTERM
/// each one still running is killed, and this process exits 143 at once, as a shell killed
/// by SIGTERM does. Ctrl-C (SIGINT) ends it too, exiting 130, so no later program of the
/// line starts; the programs, which the terminal sent Ctrl-C as well, have two seconds to
/// finish their own cleanup before any still running is killed.
#[cfg(feature = "cli")]
pub(crate) fn run(line: &str, readonly_vars: &[String]) -> i32 {
    use brush_builtins::{BuiltinSet, ShellBuilderExt};

    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(e) => {
            eprintln!("arc shell: could not start: {e}");
            return 1;
        }
    };
    let code = runtime.block_on(async move {
        let shell = brush_core::Shell::builder_with_extensions::<Extensions>()
            .default_builtins(BuiltinSet::BashMode)
            .profile(brush_core::ProfileLoadBehavior::Skip)
            .rc(brush_core::RcLoadBehavior::Skip)
            .shell_name("arc shell".to_string())
            .shell_product_display_str(format!("brush {BRUSH_VERSION}, built into arc"))
            .build()
            .await;
        let mut shell = match shell {
            Ok(shell) => shell,
            Err(e) => {
                eprintln!("arc shell: could not start: {e}");
                return 1;
            }
        };
        for name in readonly_vars {
            if let Some((_, var)) = shell.env_mut().get_mut(name) {
                var.set_readonly();
            } else {
                let mut var = brush_core::ShellVariable::new(brush_core::ShellValue::Unset(
                    brush_core::variables::ShellValueUnsetType::Untyped,
                ));
                var.set_readonly();
                let _ = shell.env_mut().add(
                    name.clone(),
                    var,
                    brush_core::env::EnvironmentScope::Global,
                );
            }
        }
        #[cfg(unix)]
        {
            use tokio::signal::unix::{SignalKind, signal};
            let mut terminate = match signal(SignalKind::terminate()) {
                Ok(terminate) => terminate,
                Err(e) => {
                    eprintln!("arc shell: could not start: {e}");
                    return 1;
                }
            };
            // brush listens for Ctrl-C while it waits for a program, which stops SIGINT
            // ending this process, so the line would go on to its next program. A process
            // started with SIGINT ignored (in the background of a shell) keeps ignoring it.
            let mut interrupt = if started::ignores_interrupt() {
                None
            } else {
                match signal(SignalKind::interrupt()) {
                    Ok(interrupt) => Some(interrupt),
                    Err(e) => {
                        eprintln!("arc shell: could not start: {e}");
                        return 1;
                    }
                }
            };
            let interrupted = async {
                match interrupt.as_mut() {
                    Some(interrupt) => interrupt.recv().await,
                    None => std::future::pending().await,
                }
            };
            // Exit at once on either signal: dropping the runtime would wait for the
            // threads brush runs parts of a line on.
            tokio::select! {
                result = run_and_wait(&mut shell, line) => exit_status(result),
                _ = terminate.recv() => {
                    started::kill_running(std::time::Duration::ZERO);
                    std::process::exit(128 + libc::SIGTERM)
                }
                _ = interrupted => {
                    // The terminal sent Ctrl-C to the line's programs too: give them time
                    // to finish their own cleanup, as `sh` waits for its program to.
                    started::kill_running(INTERRUPT_GRACE);
                    std::process::exit(128 + libc::SIGINT)
                }
            }
        }
        #[cfg(not(unix))]
        exit_status(run_and_wait(&mut shell, line).await)
    });
    drop(runtime);
    code
}

/// How long the programs a line runs have, after Ctrl-C, to finish their own cleanup.
#[cfg(all(feature = "cli", unix))]
const INTERRUPT_GRACE: std::time::Duration = std::time::Duration::from_secs(2);

/// The shell's extensions: brush's own, but for a launcher that records each program it
/// starts, where a timeout can stop them.
#[cfg(all(feature = "cli", unix))]
type Extensions = brush_core::extensions::ShellExtensionsImpl<
    brush_core::extensions::DefaultErrorFormatter,
    started::Launcher,
    brush_core::extensions::DefaultTaskSpawner,
>;
#[cfg(all(feature = "cli", not(unix)))]
type Extensions = brush_core::extensions::DefaultShellExtensions;

/// Elsewhere no program is recorded, and every background job is waited for.
#[cfg(all(feature = "cli", not(unix)))]
mod started {
    pub(super) fn count() -> usize {
        0
    }
}

/// The programs `arc shell` has started, so a timeout can stop them.
#[cfg(all(feature = "cli", unix))]
mod started {
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, Ordering};

    use brush_core::extensions::{DefaultProcessLauncher, ProcessLauncher};
    use brush_core::processes::{ChildProcess, LaunchRequest};

    static STARTED: Mutex<Vec<libc::pid_t>> = Mutex::new(Vec::new());
    static IGNORES_INTERRUPT: AtomicBool = AtomicBool::new(false);

    /// brush's own launcher, recording the process ID of each program it starts.
    #[derive(Clone, Default)]
    pub(super) struct Launcher;

    impl ProcessLauncher for Launcher {
        fn spawn(&self, request: LaunchRequest) -> Result<ChildProcess, std::io::Error> {
            // Held while the program starts, so it is either started and recorded before
            // `kill_running` looks, or not started at all.
            let mut started = STARTED
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let child = if IGNORES_INTERRUPT.load(Ordering::Relaxed) {
                // brush's wait for a program replaces an inherited ignore of Ctrl-C with
                // a handler, which a program does not inherit; ignore it again while the
                // program starts, so it inherits the ignore as under `sh`. The lock keeps
                // any other program from starting meanwhile.
                // SAFETY: each `sigaction` reads and writes only live locals.
                unsafe {
                    let mut ignore: libc::sigaction = std::mem::zeroed();
                    ignore.sa_sigaction = libc::SIG_IGN;
                    let mut handler: libc::sigaction = std::mem::zeroed();
                    libc::sigaction(libc::SIGINT, &ignore, &mut handler);
                    let child = DefaultProcessLauncher.spawn(request);
                    libc::sigaction(libc::SIGINT, &handler, std::ptr::null_mut());
                    child?
                }
            } else {
                DefaultProcessLauncher.spawn(request)?
            };
            if let Some(pid) = child.pid() {
                started.push(pid);
            }
            Ok(child)
        }

        fn exec(&self, request: LaunchRequest) -> std::io::Error {
            if !IGNORES_INTERRUPT.load(Ordering::Relaxed) {
                return DefaultProcessLauncher.exec(request);
            }
            // As in `spawn`: the program replacing this process inherits the ignore, and
            // the lock keeps a `spawn` elsewhere from restoring the handler meanwhile.
            let _started = STARTED
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            // SAFETY: each `sigaction` reads and writes only live locals.
            unsafe {
                let mut ignore: libc::sigaction = std::mem::zeroed();
                ignore.sa_sigaction = libc::SIG_IGN;
                let mut handler: libc::sigaction = std::mem::zeroed();
                libc::sigaction(libc::SIGINT, &ignore, &mut handler);
                let error = DefaultProcessLauncher.exec(request);
                libc::sigaction(libc::SIGINT, &handler, std::ptr::null_mut());
                error
            }
        }
    }

    /// How many programs have been started.
    pub(super) fn count() -> usize {
        STARTED
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .len()
    }

    /// Whether this process was started with SIGINT ignored, so the programs it starts
    /// ignore it too. Read once, before any handler replaces the ignore.
    pub(super) fn ignores_interrupt() -> bool {
        // SAFETY: a null new action only reads the current one into `old`, a live local.
        let ignored = unsafe {
            let mut old: libc::sigaction = std::mem::zeroed();
            libc::sigaction(libc::SIGINT, std::ptr::null(), &mut old) == 0
                && old.sa_sigaction == libc::SIG_IGN
        };
        IGNORES_INTERRUPT.store(ignored, Ordering::Relaxed);
        ignored
    }

    /// Kill each recorded program that is still a running child of this process, once
    /// `grace` has passed or as soon as none is left running. One that has exited is reaped
    /// instead, and an ID that is no longer this process's child (it was reaped, and may
    /// since name another process) is left alone. The record stays locked afterwards, so
    /// no program starts between this and the process's exit.
    pub(super) fn kill_running(grace: std::time::Duration) {
        let started = STARTED
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let deadline = std::time::Instant::now() + grace;
        let mut running: Vec<libc::pid_t> = started.clone();
        loop {
            running.retain(|&pid| {
                let mut status = 0;
                // SAFETY: `waitpid` writes only to `status`, a live local.
                unsafe { libc::waitpid(pid, &mut status, libc::WNOHANG) == 0 }
            });
            if running.is_empty() || std::time::Instant::now() >= deadline {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        for &pid in &running {
            // SAFETY: `kill` takes no pointers.
            unsafe { libc::kill(pid, libc::SIGKILL) };
        }
        std::mem::forget(started);
    }
}

/// Run `line`, then finish the jobs it left in the background. The line's own result
/// stands, whatever the jobs exit with.
///
/// A job that only runs programs (`cmd &`, `nohup cmd >log &`, `a | b &`) is left running
/// once its programs have started, as `sh -c` leaves it. Any other job (a group, a list, a
/// function, a timed pipeline such as `time cmd &`) runs inside this process, so it is
/// waited for, or it would be dropped unrun.
#[cfg(feature = "cli")]
async fn run_and_wait(
    shell: &mut brush_core::Shell<Extensions>,
    line: &str,
) -> std::result::Result<brush_core::ExecutionResult, brush_core::Error> {
    let result = shell.run_dash_c_command(line.to_string()).await;
    let jobs = std::mem::take(&mut shell.jobs_mut().jobs);
    let (mut finish, leave): (Vec<_>, Vec<_>) = jobs
        .into_iter()
        .partition(|job| !runs_programs_alone(shell, &job.command_line));
    if !leave.is_empty() {
        programs_started().await;
    }
    for job in &mut finish {
        let _ = job.wait().await;
    }
    result
}

/// Whether a background job's command line only runs programs: one untimed pipeline (or
/// one command) whose every stage is a simple command naming, in plain characters, neither a
/// function nor a builtin. Under `sh` such a job is the programs themselves.
#[cfg(feature = "cli")]
fn runs_programs_alone(shell: &brush_core::Shell<Extensions>, job: &str) -> bool {
    use brush_parser::ast::Command;
    // A substitution runs on a thread of brush's own before the program starts, where
    // `programs_started` cannot see it finish; such a job is waited for.
    if !cfg!(unix) || ["$(", "`", "<(", ">("].iter().any(|s| job.contains(s)) {
        return false;
    }
    let Ok(program) = brush_parser::Parser::new(job.as_bytes(), &parser_options()).parse_program()
    else {
        return false;
    };
    let [complete] = program.complete_commands.as_slice() else {
        return false;
    };
    let [item] = complete.0.as_slice() else {
        return false;
    };
    let pipeline = &item.0.first;
    item.0.additional.is_empty()
        && pipeline.timed.is_none()
        && !pipeline.seq.is_empty()
        && pipeline.seq.iter().all(|stage| {
            let Command::Simple(simple) = stage else {
                return false;
            };
            simple.word_or_name.as_ref().is_some_and(|name| {
                let name = name.value.as_str();
                !name.is_empty()
                    && name
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || "-_./+:@".contains(c))
                    && shell.funcs().get(name).is_none()
                    && shell.builtins().get(name).is_none()
            })
        })
}

/// Let each background job run until it waits on the programs it started. Brush runs a
/// job as a task on this thread, so a line that ends at once has not yet started it; a
/// job's task starts its programs and then waits, so the count of programs started stops
/// rising once every job has reached its programs.
#[cfg(feature = "cli")]
async fn programs_started() {
    let mut before = started::count();
    for _ in 0..1000 {
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }
        let now = started::count();
        if now == before {
            return;
        }
        before = now;
    }
}

/// The exit status of a finished line.
#[cfg(feature = "cli")]
fn exit_status(result: std::result::Result<brush_core::ExecutionResult, brush_core::Error>) -> i32 {
    match result {
        Ok(result) => i32::from(u8::from(result.exit_code)),
        Err(e) => {
            eprintln!("arc shell: {e}");
            // bash exits 2 on a line it cannot parse; brush reports other failures as
            // errors too, and 1 is the general failure.
            if matches!(e.kind(), brush_core::ErrorKind::ParseError(..)) {
                2
            } else {
                1
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_line_brush_reads_parses_and_one_it_cannot_is_refused_with_its_reason() {
        for line in [
            "echo hi | tr a-z A-Z",
            "mkdir -p data\nprintf 'a,b\\n' > data/x.csv",
            "[[ -n \"$X\" ]] && echo set",
            "for f in *.csv; do wc -l \"$f\"; done",
            "awk -F, 'NR > 1 { print $1 }' port=\"$ARC_PARAM_PORT\" \\\n  data/t.csv > out.csv",
        ] {
            assert_eq!(parse(line), Ok(()), "{line}");
        }
        for line in [
            "echo 'unterminated",
            "if true; then echo x",
            "echo $(",
            "| wc -l",
        ] {
            let refusal = parse(line).expect_err(line);
            assert!(!refusal.is_empty(), "{line}");
        }
    }

    #[test]
    fn the_pinned_brush_is_the_one_cargo_resolved() {
        let lock = include_str!("../Cargo.lock");
        let entry = format!("name = \"brush-core\"\nversion = \"{BRUSH_VERSION}\"");
        assert!(lock.contains(&entry), "Cargo.lock has no {entry}");
        let manifest = include_str!("../Cargo.toml");
        assert!(
            manifest.contains(&format!("brush-core = {{ version = \"={BRUSH_VERSION}\"")),
            "Cargo.toml does not pin brush-core to ={BRUSH_VERSION}"
        );
    }

    #[cfg(feature = "cli")]
    #[test]
    fn a_line_runs_on_arcs_shell_with_its_exit_status_and_pipes() {
        let out = command("echo out; echo err >&2; exit 3").output().unwrap();
        assert_eq!(out.status.code(), Some(3));
        assert_eq!(String::from_utf8_lossy(&out.stdout), "out\n");
        assert_eq!(String::from_utf8_lossy(&out.stderr), "err\n");
        // Bash syntax a POSIX sh does not have runs the same on every machine.
        let out = command("x=abc; [[ $x == a* ]] && echo ${x^^}")
            .output()
            .unwrap();
        assert_eq!(String::from_utf8_lossy(&out.stdout), "ABC\n");
        let out = command("no-such-program-anywhere").output().unwrap();
        assert_eq!(out.status.code(), Some(127));
        let out = command("echo 'unterminated").output().unwrap();
        assert_eq!(out.status.code(), Some(2));
    }

    // Brush runs a backgrounded group inside its own process: the line waits for it, so
    // its work is done when the line is, and the line's own status stands.
    #[cfg(feature = "cli")]
    #[test]
    fn a_line_waits_for_its_background_groups_and_keeps_its_own_status() {
        let dir = tempfile::tempdir().unwrap();
        let out = command("{ sleep 0.2; touch a; } & true && touch b & echo done; exit 3")
            .current_dir(dir.path())
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(3));
        assert_eq!(String::from_utf8_lossy(&out.stdout), "done\n");
        assert!(dir.path().join("a").exists() && dir.path().join("b").exists());
    }

    // Ctrl-C ends the line as it ends `sh -c`: the program running has time for its own
    // cleanup, and no later program of the line starts.
    #[cfg(all(feature = "cli", unix))]
    #[test]
    fn an_interrupt_lets_the_program_clean_up_and_ends_the_line() {
        use std::os::unix::process::CommandExt;
        let dir = tempfile::tempdir().unwrap();
        let mut child = command(
            "sh -c 'trap \"sleep 0.5; touch cleaned; exit 130\" INT; touch started; sleep 3 & wait'; touch after",
        )
        .current_dir(dir.path())
        .process_group(0)
        .spawn()
        .unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !dir.path().join("started").exists() {
            assert!(
                std::time::Instant::now() < deadline,
                "the line never started"
            );
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        std::thread::sleep(std::time::Duration::from_millis(200));
        // As a terminal sends Ctrl-C: to the whole process group.
        let interrupted = std::time::Instant::now();
        // SAFETY: `kill` takes no pointers.
        unsafe { libc::kill(-(child.id() as libc::pid_t), libc::SIGINT) };
        let status = child.wait().unwrap();
        assert_eq!(status.code(), Some(128 + libc::SIGINT));
        assert!(interrupted.elapsed() < std::time::Duration::from_secs(2));
        assert!(
            dir.path().join("cleaned").exists(),
            "the program's cleanup was cut off"
        );
        assert!(!dir.path().join("after").exists());
    }

    // A line started with Ctrl-C ignored, as in the background of a script, keeps
    // ignoring it, and so does every program it starts or `exec`s, as under `sh`.
    #[cfg(all(feature = "cli", unix))]
    #[test]
    fn a_line_started_with_an_interrupt_ignored_keeps_ignoring_it() {
        use std::os::unix::process::CommandExt;
        for (name, line) in [
            ("spawned", "touch started; sleep 0.3; sleep 1 && touch done"),
            (
                "execed",
                "touch started; sleep 0.3; exec sh -c 'sleep 1; touch done'",
            ),
        ] {
            let dir = tempfile::tempdir().unwrap();
            // Ignore SIGINT in a small `sh` wrapper before `exec`ing brush so
            // `Command::spawn` stays on `posix_spawn` instead of `fork()`ing the
            // full unit-test process (which can hit Linux ENOMEM after DuckDB tests).
            // On macOS, SIP strips `DYLD_*` variables when launching `/bin/sh`
            // (including `DYLD_FALLBACK_LIBRARY_PATH`, which Cargo populates from
            // `cargo:rustc-link-search`), so forward both library-path variables
            // through non-DYLD helpers and restore them right before `exec` so
            // `arc` linked against `@rpath/libduckdb.dylib` still loads.
            let inner = command(line);
            let mut cmd = Command::new("sh");
            cmd.arg("-c")
                .arg(
                    "trap '' INT; \
                     if [ -n \"${ARC_TEST_DYLD_LIBRARY_PATH+x}\" ]; then \
                         export DYLD_LIBRARY_PATH=\"$ARC_TEST_DYLD_LIBRARY_PATH\"; \
                         unset ARC_TEST_DYLD_LIBRARY_PATH; \
                     fi; \
                     if [ -n \"${ARC_TEST_DYLD_FALLBACK_LIBRARY_PATH+x}\" ]; then \
                         export DYLD_FALLBACK_LIBRARY_PATH=\"$ARC_TEST_DYLD_FALLBACK_LIBRARY_PATH\"; \
                         unset ARC_TEST_DYLD_FALLBACK_LIBRARY_PATH; \
                     fi; \
                     exec \"$@\"",
                )
                .arg("sh")
                .arg(inner.get_program())
                .args(inner.get_args())
                .current_dir(dir.path())
                .process_group(0);
            let mut forwarded_dyld = std::env::var_os("DYLD_LIBRARY_PATH");
            let mut forwarded_fallback = std::env::var_os("DYLD_FALLBACK_LIBRARY_PATH");
            for (k, v) in inner.get_envs() {
                if k == "DYLD_LIBRARY_PATH" {
                    forwarded_dyld = v.map(|val| val.to_os_string());
                } else if k == "DYLD_FALLBACK_LIBRARY_PATH" {
                    forwarded_fallback = v.map(|val| val.to_os_string());
                }
                match v {
                    Some(v) => {
                        cmd.env(k, v);
                    }
                    None => {
                        cmd.env_remove(k);
                    }
                }
            }
            for (helper, val) in [
                ("ARC_TEST_DYLD_LIBRARY_PATH", forwarded_dyld),
                ("ARC_TEST_DYLD_FALLBACK_LIBRARY_PATH", forwarded_fallback),
            ] {
                if let Some(v) = val {
                    cmd.env(helper, v);
                } else {
                    cmd.env_remove(helper);
                }
            }
            let mut child = cmd.spawn().unwrap();
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            while !dir.path().join("started").exists() {
                if let Some(status) = child.try_wait().unwrap() {
                    panic!("{name}: exited before starting ({status})");
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "{name}: never started"
                );
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            // During the second program, after brush has waited for the first.
            std::thread::sleep(std::time::Duration::from_millis(700));
            // SAFETY: `kill` takes no pointers.
            unsafe { libc::kill(-(child.id() as libc::pid_t), libc::SIGINT) };
            let status = child.wait().unwrap();
            assert_eq!(status.code(), Some(0), "{name}");
            assert!(dir.path().join("done").exists(), "{name}");
        }
    }

    // A background job that only runs programs is left running, as `sh -c` leaves it: a
    // line that detaches a long-running program does not wait for it to end.
    #[cfg(feature = "cli")]
    #[test]
    fn a_background_program_on_its_own_outlives_the_line() {
        let dir = tempfile::tempdir().unwrap();
        let started = std::time::Instant::now();
        let out = command("nohup sh -c 'sleep 3; touch late' >/dev/null 2>&1 & echo done")
            .current_dir(dir.path())
            .output()
            .unwrap();
        assert!(started.elapsed() < std::time::Duration::from_millis(2500));
        assert_eq!(out.status.code(), Some(0));
        assert_eq!(String::from_utf8_lossy(&out.stdout), "done\n");
        assert!(!dir.path().join("late").exists());
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !dir.path().join("late").exists() {
            assert!(
                std::time::Instant::now() < deadline,
                "the program never ran"
            );
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
    }

    #[cfg(feature = "cli")]
    #[test]
    fn builtin_lists_match_brush_bash_mode() {
        use std::collections::BTreeSet;

        for (label, list) in [
            ("ALLOWED_BUILTINS", ALLOWED_BUILTINS),
            ("WRAPPER_BUILTINS", WRAPPER_BUILTINS),
            ("REFUSED_BUILTINS", REFUSED_BUILTINS),
            ("CORE_UTILITIES", CORE_UTILITIES),
        ] {
            assert!(
                list.windows(2).all(|w| w[0] < w[1]),
                "{label} must be strictly sorted with no duplicates"
            );
        }

        let allowed: BTreeSet<&str> = ALLOWED_BUILTINS.iter().copied().collect();
        let wrappers: BTreeSet<&str> = WRAPPER_BUILTINS.iter().copied().collect();
        let refused: BTreeSet<&str> = REFUSED_BUILTINS.iter().copied().collect();
        assert!(allowed.is_disjoint(&wrappers));
        assert!(allowed.is_disjoint(&refused));
        assert!(wrappers.is_disjoint(&refused));

        let mut union: BTreeSet<String> = BTreeSet::new();
        union.extend(
            allowed
                .iter()
                .chain(wrappers.iter())
                .chain(refused.iter())
                .map(|s| (*s).to_string()),
        );

        let brush: BTreeSet<String> = brush_builtins::default_builtins::<
            brush_core::extensions::DefaultShellExtensions,
        >(brush_builtins::BuiltinSet::BashMode)
        .into_keys()
        .collect();

        #[cfg(unix)]
        assert_eq!(
            union, brush,
            "builtin lists in src/shell.rs drifted from brush_builtins::BuiltinSet::BashMode"
        );
        #[cfg(not(unix))]
        {
            let missing: Vec<_> = brush.difference(&union).collect();
            assert!(
                missing.is_empty(),
                "unclassified brush builtins: {missing:?}"
            );
        }
    }

    #[test]
    fn core_utilities_and_allowed_builtins_pass() {
        let core = AllowedPrograms::core();
        for line in [
            "mkdir -p data && cp a b && mv b c && rm -f c && touch d && ln -s d e && cat d | head -n 1 | tail -n 1",
            "echo $(basename /a/b/c) $(dirname /a/b/c)",
            "printf 'a,b\\n' > data/x.csv",
            "test -f data/x.csv && [ -s data/x.csv ] && [[ -n \"$X\" ]] && echo ok",
            "for f in a b; do echo \"$f\"; done",
            "i=0; while (( i < 2 )); do i=$((i + 1)); done",
            "if true; then echo yes; elif false; then echo no; else echo other; fi",
            "case \"$X\" in a) echo a;; *) echo b;; esac",
            "x=1 y=2",
            "> empty.txt",
            "arc run",
            "arc --verbose --color=never --author bot run --dir sub",
            "arc --color never --author bot run",
        ] {
            assert_eq!(check_allowed(line, &core), Ok(()), "{line}");
        }
    }

    #[test]
    fn disallowed_programs_and_refused_builtins_are_refused() {
        let core = AllowedPrograms::core();
        for (line, expected_needle) in [
            ("curl https://example.com", "curl"),
            ("python3 -c 'print(1)'", "python3"),
            ("awk '{print $1}' a.csv", "awk"),
            ("sh -c 'echo hi'", "sh"),
            ("bash -c 'echo hi'", "bash"),
            ("env echo hi", "env"),
            ("nohup echo hi &", "nohup"),
            ("echo a | xargs rm", "xargs"),
            ("timeout 5 echo hi", "timeout"),
            ("eval 'echo hi'", "eval"),
            ("source script.sh", "source"),
            (". script.sh", "."),
            ("trap 'echo bye' EXIT", "trap"),
            ("alias echo=curl", "alias"),
            ("hash -p /usr/bin/curl mkdir", "hash"),
            ("enable -n echo", "enable"),
            ("fc -s", "fc"),
            ("complete -C curl echo", "complete"),
            ("compgen -C curl", "compgen"),
            ("compopt -o default", "compopt"),
            ("bind -x '\"\\C-x\":curl'", "bind"),
            ("mapfile -t lines < f", "mapfile"),
            ("readarray -t lines < f", "readarray"),
            ("arc shell -c 'curl https://example.com'", "arc shell"),
            ("arc --verbose shell -c 'curl x'", "arc shell"),
            ("arc --author a shell -c 'curl x'", "arc shell"),
            ("arc \"$sub\" -c 'curl x'", "arc"),
            ("arc test", "arc test"),
            ("arc", "arc"),
            ("x='$(curl https://example.com)'; echo \"${x@P}\"", "@P"),
            ("PS4='$(curl https://x) '; set -x; :", "PS4"),
            ("PS0='$(curl https://x)'", "PS0"),
            ("PS1='$(curl https://x)'", "PS1"),
            ("PS2='$(curl https://x)'", "PS2"),
            ("BRUSH_PS_ALT='$(curl https://x)'", "BRUSH_PS_ALT"),
            ("export PS4='$(curl https://x)'", "PS4"),
        ] {
            let errs =
                check_allowed(line, &core).expect_err(&format!("expected refusal for: {line}"));
            assert!(
                errs.iter().any(|e| e.contains(expected_needle)),
                "expected refusal naming {expected_needle:?} for {line:?}, got {errs:?}"
            );
        }

        // Multiple violations in one line are all reported together.
        let errs = check_allowed("curl https://x | jq . | python3 -c 1", &core)
            .expect_err("expected multiple refusals");
        assert_eq!(errs.len(), 3, "{errs:?}");
    }

    #[test]
    fn tool_preconditions_allow_declared_name_path_env_and_arc_tool() {
        use crate::precondition::ToolConfig;

        let by_name = AllowedPrograms::from_tools(&[ToolConfig {
            name: Some("faketool".into()),
            contents: true,
            ..Default::default()
        }]);
        assert_eq!(check_allowed("faketool --flag", &by_name), Ok(()));
        assert!(check_allowed("./faketool --flag", &by_name).is_err());
        assert!(check_allowed("/tmp/faketool --flag", &by_name).is_err());

        let by_rel_path = AllowedPrograms::from_tools(&[ToolConfig {
            path: Some("bin/faketool".into()),
            contents: true,
            ..Default::default()
        }]);
        assert_eq!(check_allowed("bin/faketool arg", &by_rel_path), Ok(()));
        assert_eq!(check_allowed("./bin/faketool arg", &by_rel_path), Ok(()));
        assert_eq!(check_allowed("bin//faketool arg", &by_rel_path), Ok(()));
        assert_eq!(
            check_allowed("(cd sub); ./bin/faketool arg", &by_rel_path),
            Ok(())
        );
        assert!(check_allowed("faketool arg", &by_rel_path).is_err());
        assert!(check_allowed("cd sub && ./bin/faketool arg", &by_rel_path).is_err());
        assert!(check_allowed("f() { cd sub; }; f; ./bin/faketool arg", &by_rel_path).is_err());
        assert!(check_allowed("f() { ./bin/faketool arg; }; cd sub; f", &by_rel_path).is_err());

        let by_abs_path = AllowedPrograms::from_tools(&[ToolConfig {
            path: Some("/usr/local/bin/faketool".into()),
            contents: true,
            ..Default::default()
        }]);
        assert_eq!(
            check_allowed("cd sub && /usr/local/bin/faketool arg", &by_abs_path),
            Ok(())
        );

        let by_dot_path = AllowedPrograms::from_tools(&[ToolConfig {
            path: Some("./faketool".into()),
            contents: true,
            ..Default::default()
        }]);
        assert_eq!(check_allowed("./faketool arg", &by_dot_path), Ok(()));
        assert!(check_allowed("faketool arg", &by_dot_path).is_err());

        let by_env = AllowedPrograms::from_tools(&[ToolConfig {
            env: Some("MY_TOOL".into()),
            contents: true,
            ..Default::default()
        }]);
        for ok in [
            "$MY_TOOL arg",
            "\"$MY_TOOL\" arg",
            "${MY_TOOL} arg",
            "\"${MY_TOOL}\" arg",
            "IFS=/; f() { \"$MY_TOOL\" arg; }; f",
            "echo IFS=,; $MY_TOOL arg",
            "printf '%s\\n' MY_TOOL=x",
            "echo \"$MY_TOOL\"",
            "export MY_TOOL",
        ] {
            assert_eq!(check_allowed(ok, &by_env), Ok(()), "{ok}");
        }
        for bad in [
            "cd sub && \"$MY_TOOL\" arg",
            "MY_TOOL=curl; \"$MY_TOOL\" https://x",
            "export MY_TOOL=curl; \"$MY_TOOL\" x",
            "unset MY_TOOL; \"$MY_TOOL\" x",
            "IFS=/; $MY_TOOL arg",
            "IFS=/; f() { $MY_TOOL arg; }; f",
            "f() { \"$MY_TOOL\" arg & }; cd sub; f",
            "f() { $MY_TOOL arg & }; IFS=/; f",
            "f() { ( \"$MY_TOOL\" arg ); }; cd sub; f",
            "(( IFS = $n )); $MY_TOOL arg",
            "\"$MY_TOOL/extra\" arg",
            "${!MY_TOOL} arg",
            "$OTHER arg",
        ] {
            assert!(
                check_allowed(bad, &by_env).is_err(),
                "expected refusal for: {bad}"
            );
        }

        let arc_tool = AllowedPrograms::with_arc_tool();
        assert_eq!(check_allowed("\"$ARC_TOOL\" --version", &arc_tool), Ok(()));
        assert_eq!(check_allowed("${ARC_TOOL} --version", &arc_tool), Ok(()));
        assert!(check_allowed("cd sub && \"$ARC_TOOL\" --version", &arc_tool).is_err());
        assert!(check_allowed("ARC_TOOL=python3; \"$ARC_TOOL\" -c 1", &arc_tool).is_err());
        assert!(check_allowed("faketool --version", &arc_tool).is_err());
    }

    #[test]
    fn wrapper_builtins_unwrap_their_targets() {
        let core = AllowedPrograms::core();
        for ok in [
            "command -v curl",
            "command -V curl",
            "command -pv curl",
            "command -vp curl",
            "command mkdir -p d",
            "command -- mkdir -p d",
            "command -p mkdir -p d",
            "command",
            "exec >log 2>&1",
            "exec mkdir -p d",
            "exec -a fake mkdir -p d",
            "exec -- mkdir -p d",
            "builtin echo hi",
            "builtin",
            "command builtin echo hi",
        ] {
            assert_eq!(check_allowed(ok, &core), Ok(()), "{ok}");
        }
        for bad in [
            "command curl https://x",
            "command -p curl https://x",
            "command command curl https://x",
            "command builtin eval 'curl x'",
            "command \"$flag\" echo hi",
            "exec -a fake curl https://x",
            "exec -- curl https://x",
            "exec \"$flag\" echo hi",
            "builtin eval 'curl x'",
            "builtin mkdir d",
            "builtin \"$b\" hi",
            "command arc shell -c 'curl x'",
            "exec arc shell -c 'curl x'",
        ] {
            assert!(
                check_allowed(bad, &core).is_err(),
                "expected refusal for: {bad}"
            );
        }
    }

    #[test]
    fn nested_substitutions_and_heredocs_are_checked() {
        let core = AllowedPrograms::core();
        for bad in [
            "echo $(curl https://x)",
            "echo `curl https://x`",
            "echo \"$(curl https://x)\"",
            "cat <(curl https://x)",
            "echo hi > >(curl https://x)",
            "echo ${x:-$(curl https://x)}",
            "echo ${x/$(curl https://x)/z}",
            "echo ${a[$(curl https://x)]}",
            "a[$(curl https://x)]=1",
            "echo $(( $(curl https://x) + 1 ))",
            "(( $(curl https://x) ))",
            "for (( i=$(curl https://x); i<1; i++ )); do :; done",
            "echo hi > \"$(curl https://x)\"",
            "cat <<< \"$(curl https://x)\"",
            "cat <<EOF\n$(curl https://x)\nEOF",
            "[[ -n \"$(curl https://x)\" ]]",
            "case $(curl https://x) in *) :;; esac",
            "coproc curl https://x",
        ] {
            assert!(
                check_allowed(bad, &core).is_err(),
                "expected refusal for: {bad}"
            );
        }
        for ok in [
            "echo '$(curl https://x)'",
            "cat <<'EOF'\n$(curl https://x)\nEOF",
            "cat <<EOF\n$(echo ok)\nEOF",
        ] {
            assert_eq!(check_allowed(ok, &core), Ok(()), "{ok}");
        }
    }

    #[test]
    fn path_reassignment_is_refused() {
        let core = AllowedPrograms::core();
        for bad in [
            "PATH=./bin mkdir x",
            "PATH=./bin",
            "PATH+=:/tmp",
            "export PATH=/tmp",
            "declare -x PATH=/tmp",
            "declare -n p=PATH; p=/tmp",
            "local -n p=PATH",
            "typeset -n p=PATH",
            "typeset PATH=/tmp",
            "local PATH=/tmp",
            "readonly PATH=/tmp",
            "f() { local PATH; mkdir x; }; f",
            "f() { declare PATH; mkdir x; }; f",
            "f() { typeset PATH; mkdir x; }; f",
            "unset PATH; mkdir x",
            "unset -v PATH",
            "unset \"$v\"",
            "printf -v PATH '%s' /tmp",
            "printf -v \"$v\" x",
            "read PATH",
            "read -r -a PATH",
            "read \"$v\"",
            "getopts a: PATH",
            "getopts a: \"$v\"",
            "for PATH in a b; do :; done",
            "echo ${PATH:=/tmp}",
            "echo ${PATH=/tmp}",
            "let PATH=1",
            "(( PATH=1 ))",
            "(( PATH = $n ))",
            "(( PATH[0] = $n ))",
            "(( ++PATH + $n ))",
            "(( --PATH + $n ))",
            "(( PATH++ + $n ))",
            "(( PATH-- + $n ))",
            "(( PATH += $n ))",
            "echo $(( PATH=1 ))",
            "builtin export PATH=/tmp",
        ] {
            assert!(
                check_allowed(bad, &core).is_err(),
                "expected refusal for: {bad}"
            );
        }
        for ok in [
            "export PATH",
            "declare -p PATH",
            "typeset -p PS1",
            "echo PATH=x",
            "echo PATH=$PATH > env.txt",
            "(( $n >= MAX_PATH_LEN ))",
            "(( $n >= MY_PATH ))",
            "(( $n >= PATH_MAX ))",
            "(( $n == PATH ))",
            "unset FOO",
            "unset -f myfunc",
            "printf -v out '%s' \"$PATH\"",
            "read -r line",
            "getopts a: opt",
            "MY_PATH=/tmp echo \"$PATH\"",
            "(( x = 1 + 2 ))",
            "let x=1",
        ] {
            assert_eq!(check_allowed(ok, &core), Ok(()), "{ok}");
        }
    }

    #[test]
    fn local_shell_functions_follow_scope_and_definition_order() {
        let core = AllowedPrograms::core();
        for ok in [
            "f() { echo hi; }; f",
            "f() { if [ \"$1\" -gt 0 ]; then f 0; fi; }; f 1",
            "f() { echo ok; }; ( f )",
            "x=hi; echo \"${x@Q}\" \"${x@E}\" \"${x@U}\"",
            "curl() { echo ok; }; ( unset -f curl ); curl",
            "f() { :; }; if true; then :; fi; f",
            "f() { :; }; true && f",
            "f() { :; } && f",
            "g() { helper() { echo ok; }; helper; }; g",
        ] {
            assert_eq!(check_allowed(ok, &core), Ok(()), "{ok}");
        }
        for bad in [
            "f() { curl https://x; }; f",
            "curl https://x; curl() { echo ok; }",
            "if false; then curl() { echo ok; }; fi; curl https://x",
            "false && curl() { :; }; curl https://x",
            "true || curl() { :; }; curl https://x",
            "( f() { echo ok; }; f ); f",
            "f() { echo ok; }; unset -f f; f",
            "f() { echo ok; }; command f",
            "curl() { echo ok; }; if true; then unset -f curl; fi; curl https://x",
            "curl() { echo ok; }; if false; then :; else unset -f curl; fi; curl https://x",
            "curl() { echo ok; }; case a in a) unset -f curl;; esac; curl https://x",
            "curl() { echo ok; }; for i in 1 2; do curl; unset -f curl; done",
            "curl() { echo ok; }; while curl; do unset -f curl; done",
            "g() { unset -f curl; }; curl() { echo; }; g; curl https://x",
            "g() { if true; then unset -f curl; fi; }; curl() { echo; }; g; curl https://x",
            "g() { unset -f \"$1\"; }; curl() { echo; }; g curl; curl https://x",
            "f() { :; }; if true; then f() { unset -f curl; }; fi; curl() { :; }; f; curl https://x",
            "f() { :; }; curl() { :; }; for i in 1 2 3; do curl; f; f() { unset -f curl; }; done",
            "h() { :; }; g() { h; }; h() { unset -f curl; }; curl() { :; }; g; curl https://x",
            "f() { :; }; g() { f() { unset -f curl; }; }; curl() { :; }; g; f; curl https://x",
            "curl() { :; }; g() { curl https://x; }; unset -f curl; g",
            "curl() { :; }; g() { curl https://x & }; unset -f curl; g",
            "curl() { :; }; g() { ( curl https://x ); }; unset -f curl; g",
            "curl() { :; }; g() { echo $(curl https://x); }; unset -f curl; g",
            "curl() { :; } & wait; curl https://x",
            "{ curl() { :; }; } & wait; curl https://x",
        ] {
            assert!(
                check_allowed(bad, &core).is_err(),
                "expected refusal for: {bad}"
            );
        }
    }

    #[test]
    fn dynamic_and_obfuscated_command_words_are_refused() {
        let core = AllowedPrograms::core();
        for bad in [
            "$cmd arg",
            "foo$bar",
            "$(echo mkdir) d",
            "$'mkdir' d",
            "{echo,curl} hi",
            "\"\"",
        ] {
            assert!(
                check_allowed(bad, &core).is_err(),
                "expected refusal for: {bad}"
            );
        }
        for ok in ["\"mkdir\" d", "'echo' hi", "\\echo hi"] {
            assert_eq!(check_allowed(ok, &core), Ok(()), "{ok}");
        }
    }

    #[test]
    fn check_step_commands_reports_undeclared_program_and_unclosed_quote_and_allows_core() {
        let parse_step = |yaml: &str| {
            let manifest = crate::manifest::Manifest::from_yaml_str(yaml).unwrap();
            manifest.top_level_steps()[0].clone()
        };

        let core_step = parse_step(
            "name: t\nsteps:\n  - name: prep\n    command: \"mkdir -p out && printf 'ok\\n' > out/a.txt && cp out/a.txt out/b.txt\"\n",
        );
        assert!(check_step_commands(&core_step).is_empty());

        let undeclared = parse_step(
            "name: t\nsteps:\n  - name: fetch\n    command: \"curl https://example.com\"\n",
        );
        let faults = check_step_commands(&undeclared);
        assert_eq!(faults.len(), 1, "{faults:?}");
        assert_eq!(faults[0].place, "step 'fetch', command");
        assert!(
            faults[0].reason.contains("curl"),
            "expected curl in reason: {:?}",
            faults[0]
        );
        assert_eq!(
            faults[0].to_string(),
            format!("{}: {}", faults[0].place, faults[0].reason)
        );

        let unclosed =
            parse_step("name: t\nsteps:\n  - name: broken\n    command: \"echo 'unterminated\"\n");
        let faults = check_step_commands(&unclosed);
        assert_eq!(faults.len(), 1, "{faults:?}");
        assert_eq!(faults[0].place, "step 'broken', command");
        assert!(
            faults[0].reason.starts_with("cannot parse command line:"),
            "expected parse fault: {:?}",
            faults[0]
        );
    }

    #[test]
    fn check_step_commands_honours_tool_preconditions_and_checks_precondition_slots() {
        let manifest = crate::manifest::Manifest::from_yaml_str(
            r#"name: t
steps:
  - name: ok_tools
    command: "faketool --go && bin/localtool && \"$CUSTOM_BIN\" --ok"
    preconditions:
      - command: "faketool --check"
      - tool:
          name: faketool
          version: "\"$ARC_TOOL\" --version"
      - tool:
          path: ./bin/localtool
          contents: true
      - tool:
          env: CUSTOM_BIN
          contents: true
  - name: bad_slots
    command: "alpha && curl https://example.com"
    preconditions:
      - command: "python3 -c 1"
      - tool:
          name: alpha
          version: "alpha --version"
"#,
        )
        .unwrap();

        let steps = manifest.top_level_steps();
        assert!(check_step_commands(&steps[0]).is_empty());

        let faults = check_step_commands(&steps[1]);
        let places: Vec<&str> = faults.iter().map(|f| f.place.as_str()).collect();
        assert_eq!(
            places,
            vec![
                "step 'bad_slots', command",
                "step 'bad_slots', precondition command",
                "step 'bad_slots', tool version",
            ],
            "{faults:?}"
        );
        assert!(faults[0].reason.contains("curl"), "{:?}", faults[0]);
        assert!(faults[1].reason.contains("python3"), "{:?}", faults[1]);
        assert!(faults[2].reason.contains("alpha"), "{:?}", faults[2]);
    }

    #[test]
    fn check_step_commands_recurses_into_block_steps() {
        let manifest = crate::manifest::Manifest::from_yaml_str(
            r#"name: t
steps:
  - name: loop_block
    only_if: "SELECT true"
    steps:
      - name: inner_ok
        command: "echo fine"
      - name: inner_bad
        command: "curl https://example.com"
"#,
        )
        .unwrap();
        let faults = check_step_commands(&manifest.top_level_steps()[0]);
        assert_eq!(faults.len(), 1, "{faults:?}");
        assert_eq!(faults[0].place, "step 'inner_bad', command");
        assert!(faults[0].reason.contains("curl"), "{:?}", faults[0]);
    }
}
