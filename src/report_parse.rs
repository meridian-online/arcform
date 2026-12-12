//! Parser and dependency extraction for Protocol-bound Markdown reports.
//!
//! A Protocol's report is a Markdown document (`report.md`, or the path in
//! `arcform.yaml`'s `report:` field) containing optional YAML frontmatter,
//! inline value bindings (`{{ measures.<step>.<col> }}`, `{{ tables.<table>... }}`,
//! `{{ run.<field> }}`), standalone inline table directives (`{{ table(...) }}`),
//! inline chart embeds (`![alt](charts/<name>.yaml)`), and nested narrative
//! guards (`<!-- guard: c1, c2 --> ... <!-- /guard -->`).
//!
//! Code spans and fenced code blocks protect their contents as literal Markdown.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use crate::chart_check::{CHARTS_DIR, DASHBOARDS_DIR, PANELS_DIR};
use crate::error::{Error, Result};
use crate::manifest::{Manifest, normalise_report_path, report_resolves_inside};
use crate::protocol_files::stays_inside_by_name;

/// Default filename for a Protocol's bound report when `arcform.yaml` omits `report:`.
pub const DEFAULT_REPORT_FILENAME: &str = "report.md";

/// Discover the Protocol's bound report path relative to `dir`.
///
/// Reads `Manifest::load(dir)`, resolves `manifest.report` (or [`DEFAULT_REPORT_FILENAME`]
/// when omitted), validates lexical and symlink containment inside `dir`, and checks
/// whether the file exists:
///
/// - When `report:` is omitted and `report.md` does not exist, returns `Ok(None)`.
/// - When `report:` is set and the target is missing or not a file, returns `Err`.
/// - Otherwise returns `Ok(Some(normalised_relative_path))`.
pub fn report_path(dir: &Path) -> Result<Option<PathBuf>> {
    let manifest = Manifest::load(dir)?;
    let (raw, explicit) = match manifest.report.as_deref() {
        Some(path) => (path, true),
        None => (DEFAULT_REPORT_FILENAME, false),
    };
    let rel = normalise_report_path(raw)?;
    if !report_resolves_inside(dir, &rel)? {
        return Err(Error::ManifestValidation(format!(
            "report: '{raw}' resolves outside the Protocol's folder"
        )));
    }
    let full = dir.join(&rel);
    if full.is_file() {
        return Ok(Some(rel));
    }
    if explicit {
        let source = if full.exists() {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("configured report '{raw}' is not a regular file"),
            )
        } else {
            std::io::Error::new(
                std::io::ErrorKind::NotFound,
                format!("configured report '{raw}' does not exist"),
            )
        };
        return Err(Error::FileRead { path: full, source });
    }
    Ok(None)
}

/// Optional YAML frontmatter at the top of a bound report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReportFrontmatter {
    pub title: Option<String>,
    pub subtitle: Option<String>,
    pub provenance: bool,
    pub unknown_keys: Vec<String>,
}

/// What a `{{ ... }}` value binding reads from the Protocol run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ValueRef {
    Measure {
        step: String,
        column: String,
    },
    TableIndex {
        table: String,
        index: isize,
        column: String,
    },
    TableSingle {
        table: String,
        column: String,
    },
    TableLookup {
        table: String,
        key_column: String,
        key_value: LookupLiteral,
        column: String,
    },
    RunField(RunField),
}

/// A typed key literal inside `tables.<table>[<key_column>=<literal>].<column>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LookupLiteral {
    Str(String),
    Int(i64),
    Bool(bool),
}

/// Metadata fields exposed under `run.*`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunField {
    Id,
    FinishedDate,
    FinishedAt,
    Outcome,
}

/// Formatting modifiers accepted after `|` in a `{{ ... }}` value binding.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ValueFormat {
    Fixed {
        commas: bool,
        plus: bool,
        decimals: u8,
    },
    Percent {
        plus: bool,
        decimals: u8,
    },
    PercentagePoints {
        plus: bool,
        decimals: u8,
    },
    Int,
    Date,
    Iso,
    Year,
}

/// A parsed inline `{{ ... }}` value binding with source coordinates (1-based).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValueBinding {
    pub reference: ValueRef,
    pub format: Option<ValueFormat>,
    pub default: Option<String>,
    pub line: usize,
    pub col: usize,
}

/// A standalone `{{ table("<table>", cols="...", limit=N) }}` directive.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TableDirective {
    pub table: String,
    pub cols: Option<Vec<String>>,
    pub limit: usize,
    pub line: usize,
}

/// An inline `![alt](path.yaml)` chart or dashboard embed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChartEmbed {
    pub path: String,
    pub alt: String,
    pub line: usize,
}

/// One node in the parsed bound-report AST.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReportNode {
    Markdown(String),
    Value(ValueBinding),
    Table(TableDirective),
    Chart(ChartEmbed),
    Guard {
        checks: Vec<String>,
        line: usize,
        children: Vec<ReportNode>,
    },
}

/// Complete parsed representation of a bound report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedReport {
    pub frontmatter: ReportFrontmatter,
    pub nodes: Vec<ReportNode>,
}

/// All Protocol assets referenced by a parsed report.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ReportDependencies {
    pub tables: BTreeSet<String>,
    pub measures: BTreeSet<(String, String)>,
    pub checks: BTreeSet<String>,
    pub charts: BTreeSet<String>,
}

/// Parse a Protocol-bound Markdown report into frontmatter and AST nodes.
pub fn parse_report(markdown: &str) -> Result<ParsedReport> {
    let (frontmatter, body, start_line) = parse_frontmatter(markdown)?;
    let nodes = parse_body(body, start_line)?;
    Ok(ParsedReport { frontmatter, nodes })
}

/// Collect all tables, measures, checks and charts referenced anywhere in `parsed`.
pub fn report_dependencies(parsed: &ParsedReport) -> ReportDependencies {
    let mut deps = ReportDependencies::default();
    collect_dependencies(&parsed.nodes, &mut deps);
    deps
}

fn collect_dependencies(nodes: &[ReportNode], deps: &mut ReportDependencies) {
    for node in nodes {
        match node {
            ReportNode::Markdown(_) => {}
            ReportNode::Value(binding) => match &binding.reference {
                ValueRef::Measure { step, column } => {
                    deps.measures.insert((step.clone(), column.clone()));
                }
                ValueRef::TableIndex { table, .. }
                | ValueRef::TableSingle { table, .. }
                | ValueRef::TableLookup { table, .. } => {
                    deps.tables.insert(table.clone());
                }
                ValueRef::RunField(_) => {}
            },
            ReportNode::Table(directive) => {
                deps.tables.insert(directive.table.clone());
            }
            ReportNode::Chart(embed) => {
                deps.charts.insert(embed.path.clone());
            }
            ReportNode::Guard {
                checks, children, ..
            } => {
                for check in checks {
                    deps.checks.insert(check.clone());
                }
                collect_dependencies(children, deps);
            }
        }
    }
}

// ---------------------------------------------------------------- frontmatter

fn default_frontmatter() -> ReportFrontmatter {
    ReportFrontmatter {
        title: None,
        subtitle: None,
        provenance: true,
        unknown_keys: Vec::new(),
    }
}

fn parse_frontmatter(markdown: &str) -> Result<(ReportFrontmatter, &str, usize)> {
    let open_len = if markdown.starts_with("---\n") {
        4
    } else if markdown.starts_with("---\r\n") {
        5
    } else {
        return Ok((default_frontmatter(), markdown, 1));
    };

    let after_open = &markdown[open_len..];
    let mut pos = 0usize;
    let mut line_num = 2usize;

    while pos < after_open.len() {
        let rest = &after_open[pos..];
        let (raw_line, step) = match rest.find('\n') {
            Some(nl) => (&rest[..nl], nl + 1),
            None => (rest, rest.len()),
        };
        let line_no_cr = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        if line_no_cr.trim_end_matches([' ', '\t']) == "---" {
            let yaml_str = &after_open[..pos];
            let fm = parse_frontmatter_yaml(yaml_str)?;
            let body = &after_open[pos + step..];
            return Ok((fm, body, line_num + 1));
        }
        pos += step;
        line_num += 1;
    }

    Err(Error::ReportParse {
        line: 1,
        detail: "unclosed YAML frontmatter (expected closing `---`)".to_string(),
    })
}

fn parse_frontmatter_yaml(yaml_str: &str) -> Result<ReportFrontmatter> {
    let value: serde_yaml::Value = serde_yaml::from_str(yaml_str).map_err(|e| {
        let line = 2 + e
            .location()
            .map(|loc| loc.line().saturating_sub(1))
            .unwrap_or(0);
        Error::ReportParse {
            line,
            detail: format!("invalid YAML frontmatter: {e}"),
        }
    })?;

    if value.is_null() {
        return Ok(default_frontmatter());
    }

    let serde_yaml::Value::Mapping(map) = value else {
        return Err(Error::ReportParse {
            line: 1,
            detail: "YAML frontmatter must be a mapping".to_string(),
        });
    };

    let mut fm = default_frontmatter();
    for (k, v) in map {
        let Some(key) = k.as_str() else {
            return Err(Error::ReportParse {
                line: 1,
                detail: "YAML frontmatter keys must be strings".to_string(),
            });
        };
        match key {
            "title" => fm.title = parse_optional_fm_string(key, v)?,
            "subtitle" => fm.subtitle = parse_optional_fm_string(key, v)?,
            "provenance" => {
                fm.provenance = v.as_bool().ok_or_else(|| Error::ReportParse {
                    line: 1,
                    detail: "frontmatter `provenance` must be a boolean".to_string(),
                })?;
            }
            other => fm.unknown_keys.push(other.to_string()),
        }
    }
    Ok(fm)
}

fn parse_optional_fm_string(key: &str, v: serde_yaml::Value) -> Result<Option<String>> {
    match v {
        serde_yaml::Value::Null => Ok(None),
        serde_yaml::Value::String(s) => Ok(Some(s)),
        _ => Err(Error::ReportParse {
            line: 1,
            detail: format!("frontmatter `{key}` must be a string"),
        }),
    }
}

// --------------------------------------------------------------- body scanner

struct GuardFrame {
    checks: Vec<String>,
    line: usize,
    children: Vec<ReportNode>,
}

fn current_nodes<'a>(
    root: &'a mut Vec<ReportNode>,
    stack: &'a mut [GuardFrame],
) -> &'a mut Vec<ReportNode> {
    stack.last_mut().map_or(root, |frame| &mut frame.children)
}

fn push_markdown(target: &mut Vec<ReportNode>, text: &str) {
    if text.is_empty() {
        return;
    }
    if let Some(ReportNode::Markdown(prev)) = target.last_mut() {
        prev.push_str(text);
    } else {
        target.push(ReportNode::Markdown(text.to_string()));
    }
}

fn line_slice(text: &str, pos: usize) -> (&str, &str, usize) {
    let rest = &text[pos..];
    let step = rest.find('\n').map_or(rest.len(), |nl| nl + 1);
    let raw = &rest[..step];
    let no_nl = raw.strip_suffix('\n').unwrap_or(raw);
    let no_cr = no_nl.strip_suffix('\r').unwrap_or(no_nl);
    (raw, no_cr, pos + step)
}

fn opening_fence(line_no_cr: &str) -> Option<(u8, usize)> {
    let spaces = line_no_cr.bytes().take_while(|&b| b == b' ').count();
    if spaces > 3 {
        return None;
    }
    let after = &line_no_cr[spaces..];
    let first = *after.as_bytes().first()?;
    if first != b'`' && first != b'~' {
        return None;
    }
    let len = after.bytes().take_while(|&b| b == first).count();
    if len < 3 {
        return None;
    }
    let info = &after[len..];
    if first == b'`' && info.contains('`') {
        return None;
    }
    Some((first, len))
}

fn is_closing_fence(line_no_cr: &str, fence_byte: u8, min_len: usize) -> bool {
    let spaces = line_no_cr.bytes().take_while(|&b| b == b' ').count();
    if spaces > 3 {
        return false;
    }
    let after = &line_no_cr[spaces..];
    let len = after.bytes().take_while(|&b| b == fence_byte).count();
    len >= min_len && after[len..].bytes().all(|b| b == b' ' || b == b'\t')
}

fn is_blank_line(line_no_cr: &str) -> bool {
    line_no_cr.bytes().all(|b| b == b' ' || b == b'\t')
}

fn is_atx_heading(line_no_cr: &str) -> bool {
    let spaces = line_no_cr.bytes().take_while(|&b| b == b' ').count();
    if spaces > 3 {
        return false;
    }
    let after = &line_no_cr[spaces..];
    let hashes = after.bytes().take_while(|&b| b == b'#').count();
    (1..=6).contains(&hashes)
        && after.as_bytes()[hashes..]
            .first()
            .is_none_or(|b| *b == b' ' || *b == b'\t')
}

/// Byte width of the UTF-8 character starting at byte offset `i`.
fn char_step(s: &str, i: usize) -> usize {
    if s.as_bytes()[i] < 0x80 {
        1
    } else {
        s[i..].chars().next().map_or(1, char::len_utf8)
    }
}

/// If `s` at `i` is inside a quoted literal or opens one, return the next byte
/// offset after advancing `quote` state; otherwise return `None`.
fn step_quoted(s: &str, i: usize, quote: &mut Option<u8>) -> Option<usize> {
    let bytes = s.as_bytes();
    let b = bytes[i];
    if let Some(q) = *quote {
        if b == b'\\' && i + 1 < bytes.len() {
            return Some(i + if bytes[i + 1] < 0x80 { 2 } else { 1 });
        }
        if b == q {
            *quote = None;
        }
        return Some(i + char_step(s, i));
    }
    if b == b'"' || b == b'\'' {
        *quote = Some(b);
        return Some(i + 1);
    }
    None
}

fn is_thematic_break(line_no_cr: &str) -> bool {
    let spaces = line_no_cr.bytes().take_while(|&b| b == b' ').count();
    if spaces > 3 {
        return false;
    }
    let mut marker: Option<u8> = None;
    let mut count = 0usize;
    for b in line_no_cr[spaces..].bytes() {
        if b == b' ' || b == b'\t' {
            continue;
        }
        if b != b'*' && b != b'-' && b != b'_' {
            return false;
        }
        match marker {
            None => marker = Some(b),
            Some(m) if m != b => return false,
            Some(_) => {}
        }
        count += 1;
    }
    count >= 3
}

enum GuardTag {
    Open(Vec<String>),
    Close,
}

fn looks_like_guard_inner(inner: &str) -> bool {
    inner == "guard"
        || inner.starts_with("guard:")
        || inner == "/guard"
        || (inner.starts_with("/guard")
            && inner["/guard".len()..]
                .chars()
                .next()
                .is_some_and(char::is_whitespace))
}

fn parse_guard_inner(inner: &str, line: usize) -> Result<Option<GuardTag>> {
    if !looks_like_guard_inner(inner) {
        return Ok(None);
    }
    if inner == "/guard" {
        return Ok(Some(GuardTag::Close));
    }
    if inner.starts_with("/guard") {
        return Err(Error::ReportParse {
            line,
            detail: "closing guard comment must be `<!-- /guard -->`".to_string(),
        });
    }
    let Some(raw_checks) = inner.strip_prefix("guard:") else {
        return Err(Error::ReportParse {
            line,
            detail: "guard comment must list checks after `guard:` (for example `<!-- guard: check_name -->`)"
                .to_string(),
        });
    };
    let trimmed = raw_checks.trim();
    if trimmed.is_empty() {
        return Err(Error::ReportParse {
            line,
            detail: "guard comment must name at least one check".to_string(),
        });
    }
    let mut checks = Vec::new();
    for part in trimmed.split(',') {
        let name = part.trim();
        if name.is_empty() {
            return Err(Error::ReportParse {
                line,
                detail: "guard comment contains an empty check name".to_string(),
            });
        }
        if name.chars().any(char::is_whitespace) || name.contains(':') {
            return Err(Error::ReportParse {
                line,
                detail: format!(
                    "invalid check name `{name}` in guard (separate check names with commas)"
                ),
            });
        }
        checks.push(name.to_string());
    }
    Ok(Some(GuardTag::Open(checks)))
}

/// If `body[pos..]` starts with a line-standalone guard comment (only horizontal
/// whitespace before `<!--` and only horizontal whitespace after `-->` to EOL/EOF),
/// return `(tag, end_offset, lines_consumed)`.
fn try_standalone_guard_line(
    body: &str,
    pos: usize,
    line_num: usize,
) -> Result<Option<(GuardTag, usize, usize)>> {
    let (_, line_no_cr, _) = line_slice(body, pos);
    let trimmed = line_no_cr.trim();
    if !trimmed.starts_with("<!--") {
        return Ok(None);
    }
    let comment_start = pos + line_no_cr.find("<!--").expect("checked starts_with");
    let Some(rel_close) = body[comment_start + 4..].find("-->") else {
        if body[comment_start + 4..].trim_start().starts_with("guard")
            || body[comment_start + 4..].trim_start().starts_with("/guard")
        {
            return Err(Error::ReportParse {
                line: line_num,
                detail: "unclosed guard comment (expected `-->`)".to_string(),
            });
        }
        return Ok(None);
    };
    let inner = body[comment_start + 4..comment_start + 4 + rel_close].trim();
    let close_end = comment_start + 4 + rel_close + 3;
    let (_, tail_no_cr, after_line_end) = line_slice(body, close_end);
    if !tail_no_cr.bytes().all(|b| b == b' ' || b == b'\t') {
        return Ok(None);
    }
    let Some(tag) = parse_guard_inner(inner, line_num)? else {
        return Ok(None);
    };
    let lines_consumed = body[pos..after_line_end]
        .bytes()
        .filter(|&b| b == b'\n')
        .count();
    Ok(Some((tag, after_line_end, lines_consumed)))
}

fn apply_guard_tag(
    tag: GuardTag,
    line: usize,
    root: &mut Vec<ReportNode>,
    stack: &mut Vec<GuardFrame>,
) -> Result<()> {
    match tag {
        GuardTag::Open(checks) => {
            stack.push(GuardFrame {
                checks,
                line,
                children: Vec::new(),
            });
        }
        GuardTag::Close => {
            let Some(frame) = stack.pop() else {
                return Err(Error::ReportParse {
                    line,
                    detail: "unmatched `<!-- /guard -->` (no open guard)".to_string(),
                });
            };
            let node = ReportNode::Guard {
                checks: frame.checks,
                line: frame.line,
                children: frame.children,
            };
            current_nodes(root, stack).push(node);
        }
    }
    Ok(())
}

fn parse_body(body: &str, start_line: usize) -> Result<Vec<ReportNode>> {
    let mut root = Vec::new();
    let mut stack: Vec<GuardFrame> = Vec::new();
    let mut pos = 0usize;
    let mut line_num = start_line;

    while pos < body.len() {
        let (line_raw, line_no_cr, next_pos) = line_slice(body, pos);

        // 1. Fenced code block (``` or ~~~).
        if let Some((fence_byte, fence_len)) = opening_fence(line_no_cr) {
            let block_start = pos;
            pos = next_pos;
            line_num += usize::from(line_raw.ends_with('\n'));
            while pos < body.len() {
                let (inner_raw, inner_no_cr, inner_next) = line_slice(body, pos);
                pos = inner_next;
                line_num += usize::from(inner_raw.ends_with('\n'));
                if is_closing_fence(inner_no_cr, fence_byte, fence_len) {
                    break;
                }
            }
            push_markdown(
                current_nodes(&mut root, &mut stack),
                &body[block_start..pos],
            );
            continue;
        }

        // 2. Blank line.
        if is_blank_line(line_no_cr) {
            push_markdown(current_nodes(&mut root, &mut stack), line_raw);
            pos = next_pos;
            line_num += usize::from(line_raw.ends_with('\n'));
            continue;
        }

        // 3. Standalone guard line (may span lines up to closing `-->`).
        if let Some((tag, end_pos, lines_consumed)) =
            try_standalone_guard_line(body, pos, line_num)?
        {
            apply_guard_tag(tag, line_num, &mut root, &mut stack)?;
            pos = end_pos;
            line_num += lines_consumed;
            continue;
        }

        // 4. ATX heading or thematic break (single line).
        if is_atx_heading(line_no_cr) {
            scan_inline(line_raw, line_num, &mut root, &mut stack)?;
            pos = next_pos;
            line_num += usize::from(line_raw.ends_with('\n'));
            continue;
        }
        if is_thematic_break(line_no_cr) {
            push_markdown(current_nodes(&mut root, &mut stack), line_raw);
            pos = next_pos;
            line_num += usize::from(line_raw.ends_with('\n'));
            continue;
        }

        // 5. Paragraph: contiguous lines until blank line or block boundary.
        let para_start = pos;
        let para_start_line = line_num;
        pos = next_pos;
        line_num += usize::from(line_raw.ends_with('\n'));

        while pos < body.len() {
            let (l_raw, l_no_cr, l_next) = line_slice(body, pos);
            if is_blank_line(l_no_cr)
                || opening_fence(l_no_cr).is_some()
                || is_atx_heading(l_no_cr)
                || is_thematic_break(l_no_cr)
                || try_standalone_guard_line(body, pos, line_num)?.is_some()
            {
                break;
            }
            pos = l_next;
            line_num += usize::from(l_raw.ends_with('\n'));
        }

        let para = &body[para_start..pos];
        if let Some(directive) = try_parse_standalone_table(para, para_start_line)? {
            current_nodes(&mut root, &mut stack).push(ReportNode::Table(directive));
        } else {
            scan_inline(para, para_start_line, &mut root, &mut stack)?;
        }
    }

    if let Some(unclosed) = stack.last() {
        return Err(Error::ReportParse {
            line: unclosed.line,
            detail: format!(
                "unclosed guard `{}` (expected `<!-- /guard -->`)",
                unclosed.checks.join(", ")
            ),
        });
    }

    Ok(root)
}

fn advance_lines(text: &str, from: usize, to: usize, line: &mut usize, line_start: &mut usize) {
    for (idx, b) in text[from..to].bytes().enumerate() {
        if b == b'\n' {
            *line += 1;
            *line_start = from + idx + 1;
        }
    }
}

fn find_closing_braces(text: &str, open_start: usize, open_line: usize) -> Result<usize> {
    let mut k = open_start + 2;
    let mut quote: Option<u8> = None;
    while k < text.len() {
        if let Some(next) = step_quoted(text, k, &mut quote) {
            k = next;
        } else if text[k..].starts_with("}}") {
            return Ok(k);
        } else if text[k..].starts_with("{{") {
            return Err(Error::ReportParse {
                line: open_line,
                detail: "unclosed `{{` binding (encountered nested `{{` before `}}`)".to_string(),
            });
        } else {
            k += char_step(text, k);
        }
    }
    Err(Error::ReportParse {
        line: open_line,
        detail: "unclosed `{{` binding (expected `}}`)".to_string(),
    })
}

fn is_table_call(inner: &str) -> bool {
    inner
        .strip_prefix("table")
        .is_some_and(|rest| rest.trim_start().starts_with('('))
}

fn try_parse_standalone_table(para: &str, start_line: usize) -> Result<Option<TableDirective>> {
    let trimmed_start = para.trim_start();
    if !trimmed_start.starts_with("{{") {
        return Ok(None);
    }
    let leading_bytes = para.len() - trimmed_start.len();
    let leading_lines = para[..leading_bytes]
        .bytes()
        .filter(|&b| b == b'\n')
        .count();
    let trimmed = trimmed_start.trim_end();
    if !trimmed.ends_with("}}") {
        return Ok(None);
    }
    let open_line = start_line + leading_lines;
    let Ok(close_pos) = find_closing_braces(trimmed, 0, open_line) else {
        return Ok(None);
    };
    if close_pos + 2 != trimmed.len() {
        return Ok(None);
    }
    let inner = trimmed[2..close_pos].trim();
    if !is_table_call(inner) {
        return Ok(None);
    }
    parse_table_directive(inner, open_line).map(Some)
}

fn match_code_span(text: &str, start: usize) -> (usize, Option<usize>) {
    let bytes = text.as_bytes();
    let mut tick_end = start;
    while tick_end < bytes.len() && bytes[tick_end] == b'`' {
        tick_end += 1;
    }
    let tick_len = tick_end - start;
    let mut k = tick_end;
    while k < bytes.len() {
        if bytes[k] == b'`' {
            let run_start = k;
            while k < bytes.len() && bytes[k] == b'`' {
                k += 1;
            }
            if k - run_start == tick_len {
                return (tick_len, Some(k));
            }
        } else if bytes[k] >= 0x80 {
            k += text[k..].chars().next().map_or(1, char::len_utf8);
        } else {
            k += 1;
        }
    }
    (tick_len, None)
}

fn scan_inline(
    text: &str,
    start_line: usize,
    root: &mut Vec<ReportNode>,
    stack: &mut Vec<GuardFrame>,
) -> Result<()> {
    let bytes = text.as_bytes();
    let mut i = 0usize;
    let mut md_start = 0usize;
    let mut line = start_line;
    let mut line_start = 0usize;

    while i < bytes.len() {
        let b = bytes[i];
        if b == b'\n' {
            line += 1;
            i += 1;
            line_start = i;
            continue;
        }

        // CommonMark backslash escape of ASCII punctuation.
        if b == b'\\' && i + 1 < bytes.len() && bytes[i + 1].is_ascii_punctuation() {
            i += 2;
            continue;
        }

        // Inline code span.
        if b == b'`' {
            let (tick_len, matched) = match_code_span(text, i);
            if let Some(end) = matched {
                advance_lines(text, i, end, &mut line, &mut line_start);
                i = end;
            } else {
                i += tick_len;
            }
            continue;
        }

        // HTML comment (inline guard or regular comment).
        if text[i..].starts_with("<!--") {
            if let Some(rel_close) = text[i + 4..].find("-->") {
                let inner = text[i + 4..i + 4 + rel_close].trim();
                let end = i + 4 + rel_close + 3;
                if let Some(tag) = parse_guard_inner(inner, line)? {
                    push_markdown(current_nodes(root, stack), &text[md_start..i]);
                    apply_guard_tag(tag, line, root, stack)?;
                    advance_lines(text, i, end, &mut line, &mut line_start);
                    i = end;
                    md_start = end;
                } else {
                    advance_lines(text, i, end, &mut line, &mut line_start);
                    i = end;
                }
                continue;
            } else if text[i + 4..].trim_start().starts_with("guard:")
                || text[i + 4..].trim_start().starts_with("/guard")
            {
                return Err(Error::ReportParse {
                    line,
                    detail: "unclosed guard comment (expected `-->`)".to_string(),
                });
            }
        }

        // Inline binding `{{ ... }}`.
        if text[i..].starts_with("{{") {
            let col = text[line_start..i].chars().count() + 1;
            let close = find_closing_braces(text, i, line)?;
            let inner = text[i + 2..close].trim();
            if is_table_call(inner) {
                return Err(Error::ReportParse {
                    line,
                    detail: "`table(...)` directive must appear as a standalone paragraph"
                        .to_string(),
                });
            }
            let binding = parse_value_binding(inner, line, col)?;
            push_markdown(current_nodes(root, stack), &text[md_start..i]);
            current_nodes(root, stack).push(ReportNode::Value(binding));
            let end = close + 2;
            advance_lines(text, i, end, &mut line, &mut line_start);
            i = end;
            md_start = end;
            continue;
        }

        // Inline image `![alt](dest)`.
        if text[i..].starts_with("![")
            && let Some((alt, path, end)) = scan_image_embed(text, i)
        {
            if path.ends_with(".yaml") {
                validate_chart_path(&path, line)?;
                push_markdown(current_nodes(root, stack), &text[md_start..i]);
                current_nodes(root, stack).push(ReportNode::Chart(ChartEmbed { path, alt, line }));
                advance_lines(text, i, end, &mut line, &mut line_start);
                i = end;
                md_start = end;
            } else {
                advance_lines(text, i, end, &mut line, &mut line_start);
                i = end;
            }
            continue;
        }

        if b >= 0x80 {
            i += text[i..].chars().next().map_or(1, char::len_utf8);
        } else {
            i += 1;
        }
    }

    push_markdown(current_nodes(root, stack), &text[md_start..]);
    Ok(())
}

// ----------------------------------------------------------- image / chart

fn scan_image_embed(text: &str, start: usize) -> Option<(String, String, usize)> {
    let bytes = text.as_bytes();
    let mut k = start + 2;
    let mut bracket_depth = 1usize;
    let mut alt_end = None;

    while k < bytes.len() {
        let b = bytes[k];
        if b == b'\\' && k + 1 < bytes.len() && bytes[k + 1].is_ascii_punctuation() {
            k += 2;
        } else if b == b'`' {
            let (tick_len, matched) = match_code_span(text, k);
            k = matched.unwrap_or(k + tick_len);
        } else if b == b'[' {
            bracket_depth += 1;
            k += 1;
        } else if b == b']' {
            bracket_depth -= 1;
            if bracket_depth == 0 {
                alt_end = Some(k);
                break;
            }
            k += 1;
        } else if b >= 0x80 {
            k += text[k..].chars().next().map_or(1, char::len_utf8);
        } else {
            k += 1;
        }
    }

    let alt_end = alt_end?;
    if bytes.get(alt_end + 1) != Some(&b'(') {
        return None;
    }

    let mut d = alt_end + 2;
    let mut paren_depth = 1usize;
    let mut quote: Option<u8> = None;
    let mut dest_end = None;

    while d < bytes.len() {
        let b = bytes[d];
        if let Some(q) = quote {
            if b == b'\\' && d + 1 < bytes.len() && bytes[d + 1] < 0x80 {
                d += 2;
            } else {
                if b == q {
                    quote = None;
                }
                d += if b >= 0x80 {
                    text[d..].chars().next().map_or(1, char::len_utf8)
                } else {
                    1
                };
            }
        } else {
            match b {
                b'\\' if d + 1 < bytes.len() && bytes[d + 1].is_ascii_punctuation() => d += 2,
                b'"' | b'\'' => {
                    quote = Some(b);
                    d += 1;
                }
                b'(' => {
                    paren_depth += 1;
                    d += 1;
                }
                b')' => {
                    paren_depth -= 1;
                    if paren_depth == 0 {
                        dest_end = Some(d);
                        break;
                    }
                    d += 1;
                }
                b if b >= 0x80 => d += text[d..].chars().next().map_or(1, char::len_utf8),
                _ => d += 1,
            }
        }
    }

    let dest_end = dest_end?;
    let alt = text[start + 2..alt_end].to_string();
    let dest_raw = text[alt_end + 2..dest_end].trim();
    let path = extract_image_destination(dest_raw);
    Some((alt, path, dest_end + 1))
}

fn extract_image_destination(dest_raw: &str) -> String {
    if let Some(inner) = dest_raw.strip_prefix('<')
        && let Some(end) = inner.find('>')
    {
        return inner[..end].to_string();
    }
    if let Some(ws_idx) = dest_raw.find(char::is_whitespace) {
        let after = dest_raw[ws_idx..].trim();
        if (after.starts_with('"') && after.ends_with('"') && after.len() >= 2)
            || (after.starts_with('\'') && after.ends_with('\'') && after.len() >= 2)
        {
            return dest_raw[..ws_idx].to_string();
        }
    }
    dest_raw.to_string()
}

fn validate_chart_path(path: &str, line: usize) -> Result<()> {
    let invalid = |why: &str| {
        Err(Error::ReportParse {
            line,
            detail: format!(
                "invalid chart embed path `{path}`: {why} (expected relative path under {CHARTS_DIR}/, {DASHBOARDS_DIR}/, or {PANELS_DIR}/)"
            ),
        })
    };

    if path.is_empty() || path.contains('\\') || path.contains('\0') {
        return invalid("contains invalid path characters");
    }
    if path.chars().any(char::is_whitespace) {
        return invalid("contains whitespace");
    }
    if !stays_inside_by_name(Path::new(path))
        || path
            .split('/')
            .any(|seg| seg.is_empty() || seg == "." || seg == "..")
    {
        return invalid("must stay inside the Protocol folder with no `..` or empty segments");
    }
    let allowed_prefix = path.starts_with(&format!("{CHARTS_DIR}/"))
        || path.starts_with(&format!("{DASHBOARDS_DIR}/"))
        || path.starts_with(&format!("{PANELS_DIR}/"));
    if !allowed_prefix {
        return invalid("must start with charts/, dashboards/, or panels/");
    }
    if path.ends_with("/.yaml") {
        return invalid("filename stem cannot be empty");
    }
    Ok(())
}

// ------------------------------------------------------------- table(...)

fn parse_table_directive(inner: &str, line: usize) -> Result<TableDirective> {
    let after_kw = inner
        .strip_prefix("table")
        .expect("checked is_table_call")
        .trim_start();
    let Some(after_open) = after_kw.strip_prefix('(') else {
        return Err(Error::ReportParse {
            line,
            detail: "expected `(` after `table`".to_string(),
        });
    };
    let Some(args_raw) = after_open.strip_suffix(')') else {
        return Err(Error::ReportParse {
            line,
            detail: "unexpected tokens after `table(...)`".to_string(),
        });
    };
    let args = split_top_level_args(args_raw).map_err(|detail| Error::ReportParse {
        line,
        detail: detail.to_string(),
    })?;
    if args.is_empty() || (args.len() == 1 && args[0].is_empty()) {
        return Err(Error::ReportParse {
            line,
            detail: "`table(...)` requires a quoted table name".to_string(),
        });
    }
    if args.iter().any(|a| a.is_empty()) {
        return Err(Error::ReportParse {
            line,
            detail: "empty argument in `table(...)`".to_string(),
        });
    }

    let table = parse_quoted_string(args[0], line)?;
    if table.trim().is_empty() || table.chars().any(char::is_whitespace) {
        return Err(Error::ReportParse {
            line,
            detail: format!("invalid table name `{table}` in `table(...)`"),
        });
    }

    let mut cols: Option<Vec<String>> = None;
    let mut limit: Option<usize> = None;

    for arg in &args[1..] {
        let Some((key, val)) = split_top_level_eq(arg) else {
            return Err(Error::ReportParse {
                line,
                detail: format!(
                    "invalid argument `{arg}` in `table(...)` (expected `cols=\"...\"` or `limit=N`)"
                ),
            });
        };
        let key = key.trim();
        let val = val.trim();
        match key {
            "cols" => {
                if cols.is_some() {
                    return Err(Error::ReportParse {
                        line,
                        detail: "duplicate `cols` argument in `table(...)`".to_string(),
                    });
                }
                let raw_cols = parse_quoted_string(val, line)?;
                let mut parsed_cols = Vec::new();
                for col in raw_cols.split(',') {
                    let col = col.trim();
                    if col.is_empty() {
                        return Err(Error::ReportParse {
                            line,
                            detail: "`cols` in `table(...)` cannot contain empty column names"
                                .to_string(),
                        });
                    }
                    parsed_cols.push(col.to_string());
                }
                cols = Some(parsed_cols);
            }
            "limit" => {
                if limit.is_some() {
                    return Err(Error::ReportParse {
                        line,
                        detail: "duplicate `limit` argument in `table(...)`".to_string(),
                    });
                }
                let n: usize = val.parse().map_err(|_| Error::ReportParse {
                    line,
                    detail: format!(
                        "invalid `limit={val}` in `table(...)` (expected positive integer)"
                    ),
                })?;
                if n == 0 {
                    return Err(Error::ReportParse {
                        line,
                        detail: "`limit` in `table(...)` must be at least 1".to_string(),
                    });
                }
                limit = Some(n);
            }
            other => {
                return Err(Error::ReportParse {
                    line,
                    detail: format!("unknown argument `{other}` in `table(...)`"),
                });
            }
        }
    }

    Ok(TableDirective {
        table,
        cols,
        limit: limit.unwrap_or(50),
        line,
    })
}

fn split_top_level_args(s: &str) -> std::result::Result<Vec<&str>, &'static str> {
    let mut parts = Vec::new();
    let mut start = 0usize;
    let mut i = 0usize;
    let mut quote: Option<u8> = None;

    while i < s.len() {
        if let Some(next) = step_quoted(s, i, &mut quote) {
            i = next;
        } else if s.as_bytes()[i] == b',' {
            parts.push(s[start..i].trim());
            i += 1;
            start = i;
        } else {
            i += char_step(s, i);
        }
    }
    if quote.is_some() {
        return Err("unterminated string literal in `table(...)`");
    }
    parts.push(s[start..].trim());
    Ok(parts)
}

// ------------------------------------------------------------ value bindings

fn parse_value_binding(inner: &str, line: usize, col: usize) -> Result<ValueBinding> {
    if inner.is_empty() {
        return Err(Error::ReportParse {
            line,
            detail: "empty binding `{{ }}`".to_string(),
        });
    }
    let parts = split_top_level_pipes(inner).map_err(|detail| Error::ReportParse {
        line,
        detail: detail.to_string(),
    })?;
    let reference = parse_value_ref(parts[0], line)?;
    let mut format: Option<ValueFormat> = None;
    let mut default: Option<String> = None;

    for pipe in &parts[1..] {
        if pipe.is_empty() {
            return Err(Error::ReportParse {
                line,
                detail: "empty modifier after `|` in binding".to_string(),
            });
        }
        if is_default_pipe(pipe) {
            if default.is_some() {
                return Err(Error::ReportParse {
                    line,
                    detail: "duplicate `default(...)` modifier in binding".to_string(),
                });
            }
            default = Some(parse_default_pipe(pipe, line)?);
        } else {
            if format.is_some() {
                return Err(Error::ReportParse {
                    line,
                    detail: "duplicate format modifier in binding".to_string(),
                });
            }
            format = Some(parse_value_format(pipe, line)?);
        }
    }

    Ok(ValueBinding {
        reference,
        format,
        default,
        line,
        col,
    })
}

fn split_top_level_pipes(s: &str) -> std::result::Result<Vec<&str>, &'static str> {
    let mut parts = Vec::new();
    let mut start = 0usize;
    let mut i = 0usize;
    let mut bracket_depth = 0usize;
    let mut paren_depth = 0usize;
    let mut quote: Option<u8> = None;

    while i < s.len() {
        if let Some(next) = step_quoted(s, i, &mut quote) {
            i = next;
            continue;
        }
        match s.as_bytes()[i] {
            b'[' => {
                bracket_depth += 1;
                i += 1;
            }
            b']' => {
                if bracket_depth == 0 {
                    return Err("unmatched `]` in binding");
                }
                bracket_depth -= 1;
                i += 1;
            }
            b'(' => {
                paren_depth += 1;
                i += 1;
            }
            b')' => {
                if paren_depth == 0 {
                    return Err("unmatched `)` in binding");
                }
                paren_depth -= 1;
                i += 1;
            }
            b'|' if bracket_depth == 0 && paren_depth == 0 => {
                parts.push(s[start..i].trim());
                i += 1;
                start = i;
            }
            _ => i += char_step(s, i),
        }
    }
    if quote.is_some() {
        return Err("unterminated string literal in binding");
    }
    if bracket_depth != 0 {
        return Err("unclosed `[` in binding");
    }
    if paren_depth != 0 {
        return Err("unclosed `(` in binding");
    }
    parts.push(s[start..].trim());
    Ok(parts)
}

fn is_default_pipe(s: &str) -> bool {
    s.strip_prefix("default")
        .is_some_and(|rest| rest.trim_start().starts_with('('))
}

fn parse_default_pipe(s: &str, line: usize) -> Result<String> {
    let after = s
        .strip_prefix("default")
        .expect("checked is_default_pipe")
        .trim_start();
    let Some(inside) = after.strip_prefix('(').and_then(|r| r.strip_suffix(')')) else {
        return Err(Error::ReportParse {
            line,
            detail: format!("malformed default modifier `{s}` (expected `default(\"...\")`)"),
        });
    };
    parse_quoted_string(inside.trim(), line)
}

fn parse_value_format(s: &str, line: usize) -> Result<ValueFormat> {
    match s {
        "int" => return Ok(ValueFormat::Int),
        "date" => return Ok(ValueFormat::Date),
        "iso" => return Ok(ValueFormat::Iso),
        "year" => return Ok(ValueFormat::Year),
        _ => {}
    }

    if let Some(body) = s.strip_suffix("pp") {
        let (plus, decimals) = parse_plus_decimals(body, s, line)?;
        return Ok(ValueFormat::PercentagePoints { plus, decimals });
    }

    if let Some(body) = s.strip_suffix('%') {
        let (plus, decimals) = parse_plus_decimals(body, s, line)?;
        return Ok(ValueFormat::Percent { plus, decimals });
    }

    if let Some(body) = s.strip_suffix('f') {
        let (plus, rest) = match body.strip_prefix('+') {
            Some(r) => (true, r),
            None => (false, body),
        };
        let (commas, rest) = match rest.strip_prefix(',') {
            Some(r) => (true, r),
            None => (false, rest),
        };
        let decimals = parse_dot_decimals(rest, s, line)?;
        return Ok(ValueFormat::Fixed {
            commas,
            plus,
            decimals,
        });
    }

    Err(Error::ReportParse {
        line,
        detail: format!("unknown format modifier `{s}`"),
    })
}

fn parse_plus_decimals(body: &str, full: &str, line: usize) -> Result<(bool, u8)> {
    let (plus, rest) = match body.strip_prefix('+') {
        Some(r) => (true, r),
        None => (false, body),
    };
    let decimals = parse_dot_decimals(rest, full, line)?;
    Ok((plus, decimals))
}

fn parse_dot_decimals(rest: &str, full: &str, line: usize) -> Result<u8> {
    let digits = rest.strip_prefix('.').ok_or_else(|| Error::ReportParse {
        line,
        detail: format!("invalid format modifier `{full}`"),
    })?;
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return Err(Error::ReportParse {
            line,
            detail: format!("invalid precision in format modifier `{full}`"),
        });
    }
    digits.parse::<u8>().map_err(|_| Error::ReportParse {
        line,
        detail: format!("precision too large in format modifier `{full}`"),
    })
}

fn parse_value_ref(s: &str, line: usize) -> Result<ValueRef> {
    if let Some(rest) = s.strip_prefix("run.") {
        return match rest {
            "id" => Ok(ValueRef::RunField(RunField::Id)),
            "finished_date" => Ok(ValueRef::RunField(RunField::FinishedDate)),
            "finished_at" => Ok(ValueRef::RunField(RunField::FinishedAt)),
            "outcome" => Ok(ValueRef::RunField(RunField::Outcome)),
            _ => Err(Error::ReportParse {
                line,
                detail: format!(
                    "unknown run field `run.{rest}` (expected id, finished_date, finished_at, or outcome)"
                ),
            }),
        };
    }

    if let Some(rest) = s.strip_prefix("measures.") {
        let Some((step, column)) = rest.split_once('.') else {
            return Err(Error::ReportParse {
                line,
                detail: format!(
                    "invalid measure reference `{s}` (expected `measures.<step>.<col>`)"
                ),
            });
        };
        if !is_valid_ident(step) || !is_valid_ident(column) {
            return Err(Error::ReportParse {
                line,
                detail: format!("invalid identifier in measure reference `{s}`"),
            });
        }
        return Ok(ValueRef::Measure {
            step: step.to_string(),
            column: column.to_string(),
        });
    }

    if let Some(rest) = s.strip_prefix("tables.") {
        let Some(sep) = rest.find(['.', '[']) else {
            return Err(Error::ReportParse {
                line,
                detail: format!(
                    "invalid table reference `{s}` (expected `tables.<table>.<col>` or `tables.<table>[<sel>].<col>`)"
                ),
            });
        };
        let table = &rest[..sep];
        if !is_valid_ident(table) {
            return Err(Error::ReportParse {
                line,
                detail: format!("invalid table name `{table}` in `{s}`"),
            });
        }
        if rest.as_bytes()[sep] == b'.' {
            let column = &rest[sep + 1..];
            if !is_valid_ident(column) {
                return Err(Error::ReportParse {
                    line,
                    detail: format!("invalid column name `{column}` in `{s}`"),
                });
            }
            return Ok(ValueRef::TableSingle {
                table: table.to_string(),
                column: column.to_string(),
            });
        }

        // Selector `[...]` followed by `.col`.
        let close_bracket = find_closing_bracket(rest, sep).ok_or_else(|| Error::ReportParse {
            line,
            detail: format!("unclosed `[` in table reference `{s}`"),
        })?;
        let after_bracket = &rest[close_bracket + 1..];
        let Some(column) = after_bracket.strip_prefix('.') else {
            return Err(Error::ReportParse {
                line,
                detail: format!("expected `.<column>` after `]` in `{s}`"),
            });
        };
        if !is_valid_ident(column) {
            return Err(Error::ReportParse {
                line,
                detail: format!("invalid column name `{column}` in `{s}`"),
            });
        }

        let selector = rest[sep + 1..close_bracket].trim();
        if selector.is_empty() {
            return Err(Error::ReportParse {
                line,
                detail: format!("empty selector `[]` in `{s}`"),
            });
        }

        if let Some((key_raw, val_raw)) = split_top_level_eq(selector) {
            let key_column = key_raw.trim();
            if !is_valid_ident(key_column) {
                return Err(Error::ReportParse {
                    line,
                    detail: format!("invalid key column `{key_column}` in `{s}`"),
                });
            }
            let key_value = parse_lookup_literal(val_raw.trim(), line)?;
            return Ok(ValueRef::TableLookup {
                table: table.to_string(),
                key_column: key_column.to_string(),
                key_value,
                column: column.to_string(),
            });
        }

        let index: isize = selector.parse().map_err(|_| Error::ReportParse {
            line,
            detail: format!("invalid row index `{selector}` in `{s}`"),
        })?;
        return Ok(ValueRef::TableIndex {
            table: table.to_string(),
            index,
            column: column.to_string(),
        });
    }

    Err(Error::ReportParse {
        line,
        detail: format!(
            "unknown binding reference `{s}` (expected `measures.<step>.<col>`, `tables.<table>...`, or `run.<field>`)"
        ),
    })
}

fn is_valid_ident(s: &str) -> bool {
    !s.is_empty()
        && !s.starts_with('-')
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

fn find_closing_bracket(s: &str, open_idx: usize) -> Option<usize> {
    let mut k = open_idx + 1;
    let mut quote: Option<u8> = None;
    while k < s.len() {
        if let Some(next) = step_quoted(s, k, &mut quote) {
            k = next;
        } else if s.as_bytes()[k] == b']' {
            return Some(k);
        } else {
            k += char_step(s, k);
        }
    }
    None
}

fn split_top_level_eq(s: &str) -> Option<(&str, &str)> {
    let mut i = 0usize;
    let mut quote: Option<u8> = None;
    while i < s.len() {
        if let Some(next) = step_quoted(s, i, &mut quote) {
            i = next;
        } else if s.as_bytes()[i] == b'=' {
            return Some((&s[..i], &s[i + 1..]));
        } else {
            i += char_step(s, i);
        }
    }
    None
}

fn parse_lookup_literal(s: &str, line: usize) -> Result<LookupLiteral> {
    if s == "true" {
        return Ok(LookupLiteral::Bool(true));
    }
    if s == "false" {
        return Ok(LookupLiteral::Bool(false));
    }
    if s.starts_with('"') || s.starts_with('\'') {
        return parse_quoted_string(s, line).map(LookupLiteral::Str);
    }
    if let Ok(n) = s.parse::<i64>() {
        return Ok(LookupLiteral::Int(n));
    }
    Err(Error::ReportParse {
        line,
        detail: format!(
            "invalid lookup value `{s}` (expected quoted string, integer, `true`, or `false`)"
        ),
    })
}

fn parse_quoted_string(s: &str, line: usize) -> Result<String> {
    let bytes = s.as_bytes();
    let Some(&quote) = bytes.first() else {
        return Err(Error::ReportParse {
            line,
            detail: "expected quoted string".to_string(),
        });
    };
    if quote != b'"' && quote != b'\'' {
        return Err(Error::ReportParse {
            line,
            detail: format!("expected quoted string, got `{s}`"),
        });
    }
    let mut out = String::new();
    let mut i = 1usize;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'\\' {
            if i + 1 >= bytes.len() {
                return Err(Error::ReportParse {
                    line,
                    detail: format!("unterminated escape in string `{s}`"),
                });
            }
            let next = bytes[i + 1];
            match next {
                b'\\' | b'"' | b'\'' => {
                    out.push(next as char);
                    i += 2;
                }
                _ if next < 0x80 => {
                    out.push('\\');
                    out.push(next as char);
                    i += 2;
                }
                _ => {
                    out.push('\\');
                    i += 1;
                }
            }
            continue;
        }
        if b == quote {
            if i + 1 != bytes.len() {
                return Err(Error::ReportParse {
                    line,
                    detail: format!("unexpected trailing characters after string `{s}`"),
                });
            }
            return Ok(out);
        }
        let ch = s[i..].chars().next().expect("non-empty UTF-8 slice");
        out.push(ch);
        i += ch.len_utf8();
    }
    Err(Error::ReportParse {
        line,
        detail: format!("unterminated string literal `{s}`"),
    })
}
