//! Stream-aware terminal output formatting, colour gating, and structured diagnostics.
//!
//! All user-facing styling in `arc` flows through this module so colour is suppressed
//! whenever the target stream is not a terminal or `NO_COLOR` is set, while preserving
//! colour on interactive terminals and when explicitly forced.

use std::ffi::OsStr;
use std::fmt;
use std::io::{IsTerminal, Write};
use std::sync::atomic::{AtomicU8, Ordering};
use std::time::Duration;

use owo_colors::{AnsiColors, OwoColorize};

/// Width of the right-aligned verb column used on step and progress lines.
pub(crate) const VERB_WIDTH: usize = 11;

/// Whether command output should include ANSI colour escapes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum ColorChoice {
    /// Emit colour only when the target stream is a terminal and no environment variable
    /// disables it.
    #[default]
    Auto,
    /// Always emit colour escapes regardless of terminal detection or environment.
    Always,
    /// Never emit colour escapes.
    Never,
}

impl ColorChoice {
    const fn to_u8(self) -> u8 {
        match self {
            Self::Auto => 0,
            Self::Always => 1,
            Self::Never => 2,
        }
    }

    const fn from_u8(value: u8) -> Self {
        match value {
            1 => Self::Always,
            2 => Self::Never,
            _ => Self::Auto,
        }
    }
}

static COLOR_CHOICE: AtomicU8 = AtomicU8::new(0);

/// Configure the process-wide colour choice (called once from `cli_main`).
pub(crate) fn set_color_choice(choice: ColorChoice) {
    COLOR_CHOICE.store(choice.to_u8(), Ordering::Relaxed);
}

/// Read the process-wide colour choice.
pub(crate) fn color_choice() -> ColorChoice {
    ColorChoice::from_u8(COLOR_CHOICE.load(Ordering::Relaxed))
}

/// Which standard stream is being written to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Stream {
    Stdout,
    Stderr,
}

/// Return whether ANSI colour codes should be emitted for `stream`.
pub(crate) fn colors_enabled(stream: Stream) -> bool {
    let is_tty = match stream {
        Stream::Stdout => std::io::stdout().is_terminal(),
        Stream::Stderr => std::io::stderr().is_terminal(),
    };
    let no_color = std::env::var_os("NO_COLOR");
    let clicolor_force = std::env::var_os("CLICOLOR_FORCE");
    let force_color = std::env::var_os("FORCE_COLOR");
    let clicolor = std::env::var_os("CLICOLOR");
    let term = std::env::var_os("TERM");
    resolve_color(
        color_choice(),
        is_tty,
        no_color.as_deref(),
        clicolor_force.as_deref(),
        force_color.as_deref(),
        clicolor.as_deref(),
        term.as_deref(),
    )
}

/// Pure colour-resolution decision, separated from process state for unit testing.
///
/// Precedence follows the `no-color.org` and CLI colour conventions:
/// 1. Explicit `--color always` / `--color never`
/// 2. Non-empty `NO_COLOR` disables colour
/// 3. Non-empty, non-`"0"` `CLICOLOR_FORCE` or `FORCE_COLOR` enables colour
/// 4. `CLICOLOR=0` or `TERM=dumb` disables colour
/// 5. Otherwise `is_tty`
pub(crate) fn resolve_color(
    choice: ColorChoice,
    is_tty: bool,
    no_color: Option<&OsStr>,
    clicolor_force: Option<&OsStr>,
    force_color: Option<&OsStr>,
    clicolor: Option<&OsStr>,
    term: Option<&OsStr>,
) -> bool {
    match choice {
        ColorChoice::Always => return true,
        ColorChoice::Never => return false,
        ColorChoice::Auto => {}
    }
    if no_color.is_some_and(|v| !v.is_empty()) {
        return false;
    }
    let force_on = |v: Option<&OsStr>| v.is_some_and(|s| !s.is_empty() && s != "0");
    if force_on(clicolor_force) || force_on(force_color) {
        return true;
    }
    if clicolor.is_some_and(|v| v == "0") {
        return false;
    }
    if term.is_some_and(|v| v == "dumb") {
        return false;
    }
    is_tty
}

/// Stream-specific colour styling helper. When `color` is false every method returns
/// the unstyled text with zero ANSI escapes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Style {
    color: bool,
}

impl Style {
    pub(crate) fn stdout() -> Self {
        Self {
            color: colors_enabled(Stream::Stdout),
        }
    }

    pub(crate) fn stderr() -> Self {
        Self {
            color: colors_enabled(Stream::Stderr),
        }
    }

    #[cfg(test)]
    pub(crate) const fn plain() -> Self {
        Self { color: false }
    }

    #[cfg(test)]
    pub(crate) const fn colored() -> Self {
        Self { color: true }
    }

    pub(crate) fn bold(self, text: impl fmt::Display) -> String {
        if self.color {
            format!("{}", text.bold())
        } else {
            text.to_string()
        }
    }

    pub(crate) fn dimmed(self, text: impl fmt::Display) -> String {
        if self.color {
            format!("{}", text.dimmed())
        } else {
            text.to_string()
        }
    }

    pub(crate) fn green(self, text: impl fmt::Display) -> String {
        if self.color {
            format!("{}", text.green())
        } else {
            text.to_string()
        }
    }

    pub(crate) fn green_bold(self, text: impl fmt::Display) -> String {
        if self.color {
            format!("{}", text.green().bold())
        } else {
            text.to_string()
        }
    }

    pub(crate) fn red_bold(self, text: impl fmt::Display) -> String {
        if self.color {
            format!("{}", text.red().bold())
        } else {
            text.to_string()
        }
    }

    pub(crate) fn yellow_bold(self, text: impl fmt::Display) -> String {
        if self.color {
            format!("{}", text.yellow().bold())
        } else {
            text.to_string()
        }
    }

    pub(crate) fn cyan_bold(self, text: impl fmt::Display) -> String {
        if self.color {
            format!("{}", text.cyan().bold())
        } else {
            text.to_string()
        }
    }

    pub(crate) fn color_bold(self, text: impl fmt::Display, color: AnsiColors) -> String {
        if self.color {
            format!("{}", text.color(color).bold())
        } else {
            text.to_string()
        }
    }
}

/// Visual tone for a right-aligned verb on a progress or completion line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum VerbTone {
    /// Completed step or action (bold green).
    Done,
    /// Work in progress, such as starting a download (bold cyan).
    Running,
    /// Unchanged or skipped work (dimmed).
    Skipped,
    /// Completed with warnings or retrying (bold yellow).
    Warn,
    /// Failed step, check, or verification (bold red).
    Fail,
}

/// Right-align `verb` to [`VERB_WIDTH`] before applying colour so ANSI escapes never shift
/// the noun column.
pub(crate) fn format_verb(style: Style, tone: VerbTone, verb: &str) -> String {
    let pad = VERB_WIDTH.saturating_sub(verb.len());
    let styled = match tone {
        VerbTone::Done => style.green_bold(verb),
        VerbTone::Running => style.cyan_bold(verb),
        VerbTone::Skipped => style.dimmed(verb),
        VerbTone::Warn => style.yellow_bold(verb),
        VerbTone::Fail => style.red_bold(verb),
    };
    format!("{}{styled}", " ".repeat(pad))
}

/// Format a progress or completion line with a right-aligned verb, bold subject,
/// optional detail clause, and optional elapsed time.
pub(crate) fn format_verb_line(
    style: Style,
    tone: VerbTone,
    verb: &str,
    subject: &str,
    detail: Option<&str>,
    elapsed: Option<Duration>,
) -> String {
    let mut line = format!("{} {}", format_verb(style, tone, verb), style.bold(subject));
    if let Some(detail) = detail
        && !detail.is_empty()
    {
        line.push(' ');
        line.push_str(detail);
    }
    if let Some(dur) = elapsed {
        line.push(' ');
        line.push_str(&style.dimmed(format!("in {}", format_duration(dur))));
    }
    line
}

/// Format a flush-left closing summary line: `<Verb> <count>[ (<extra>)] in <elapsed>`.
pub(crate) fn format_summary_line(
    style: Style,
    verb: &str,
    count_text: &str,
    extra: Option<&str>,
    elapsed: Duration,
) -> String {
    let mut line = format!("{} {}", style.dimmed(verb), style.bold(count_text));
    if let Some(extra) = extra
        && !extra.is_empty()
    {
        line.push(' ');
        line.push_str(&style.dimmed(format!("({extra})")));
    }
    line.push(' ');
    line.push_str(&style.dimmed(format!("in {}", format_duration(elapsed))));
    line
}

/// Format a `+` change-list line: ` + [kind ]<name>[ (<detail>)]`.
pub(crate) fn format_plus_line(
    style: Style,
    kind: &str,
    name: &str,
    detail: Option<&str>,
) -> String {
    let mut line = if kind.is_empty() {
        format!(" {} {}", style.green("+"), style.bold(name))
    } else {
        format!(
            " {} {} {}",
            style.green("+"),
            style.dimmed(kind),
            style.bold(name)
        )
    };
    if let Some(detail) = detail
        && !detail.is_empty()
    {
        line.push(' ');
        line.push_str(&style.dimmed(format!("({detail})")));
    }
    line
}

/// Format a duration cleanly across sub-millisecond, millisecond, second, and minute scales.
pub(crate) fn format_duration(duration: Duration) -> String {
    let secs = duration.as_secs();
    let ms = duration.subsec_millis();

    if secs >= 60 {
        format!("{}m {:02}s", secs / 60, secs % 60)
    } else if secs > 0 {
        format!("{}.{:02}s", secs, duration.subsec_nanos() / 10_000_000)
    } else if ms > 0 {
        format!("{ms}ms")
    } else {
        format!("0.{:02}ms", duration.subsec_nanos() / 10_000)
    }
}

/// Format an integer count with thousands separators (`1234` -> `"1,234"`).
pub(crate) fn format_count(n: u64) -> String {
    let digits = n.to_string();
    let len = digits.len();
    if len <= 3 {
        return digits;
    }
    let mut out = String::with_capacity(len + (len - 1) / 3);
    for (i, ch) in digits.chars().enumerate() {
        if i > 0 && (len - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

/// Format a byte count into human-readable IEC units (`B`, `KiB`, `MiB`, `GiB`, `TiB`).
pub(crate) fn format_bytes(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    const TIB: f64 = 1024.0 * 1024.0 * 1024.0 * 1024.0;
    let b = bytes as f64;
    if b >= TIB {
        format!("{:.1} TiB", b / TIB)
    } else if b >= GIB {
        format!("{:.1} GiB", b / GIB)
    } else if b >= MIB {
        format!("{:.1} MiB", b / MIB)
    } else if b >= KIB {
        format!("{:.1} KiB", b / KIB)
    } else {
        format!("{bytes} B")
    }
}

/// Structured terminal diagnostic with a primary message, indented cause chain, and
/// actionable hints.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Diagnostic {
    pub(crate) message: String,
    pub(crate) causes: Vec<String>,
    pub(crate) hints: Vec<String>,
}

impl Diagnostic {
    pub(crate) fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            causes: Vec::new(),
            hints: Vec::new(),
        }
    }

    pub(crate) fn with_cause(mut self, cause: impl Into<String>) -> Self {
        let c = cause.into();
        if !c.trim().is_empty() {
            self.causes.push(c);
        }
        self
    }

    pub(crate) fn with_causes(mut self, causes: impl IntoIterator<Item = String>) -> Self {
        for c in causes {
            if !c.trim().is_empty() {
                self.causes.push(c);
            }
        }
        self
    }

    pub(crate) fn with_hint(mut self, hint: impl Into<String>) -> Self {
        let h = hint.into();
        if !h.trim().is_empty() {
            self.hints.push(h);
        }
        self
    }

    /// Replace any sensitive secret values in `message`, `causes`, and `hints` with the
    /// central redaction placeholder.
    pub(crate) fn scrub(&mut self, scrubber: &crate::secrets::SecretScrubber) {
        if scrubber.is_empty() {
            return;
        }
        self.message = scrubber.scrub(&self.message);
        for cause in &mut self.causes {
            *cause = scrubber.scrub(cause);
        }
        for hint in &mut self.hints {
            *hint = scrubber.scrub(hint);
        }
    }
}

/// Render a structured diagnostic (`error:` / `warning:`, indented `  cause:` chain, and
/// blank-line-separated `hint:` blocks) to `out` using `style`.
pub(crate) fn write_diagnostic(
    out: &mut impl Write,
    style: Style,
    level: &str,
    color: AnsiColors,
    diag: &Diagnostic,
) -> std::io::Result<()> {
    let level_prefix = format!("{}{}", style.color_bold(level, color), style.bold(":"));
    let main_indent = " ".repeat(level.len() + 2);
    write_labeled_block(out, &level_prefix, &main_indent, &diag.message)?;

    let cause_prefix = format!("  {}{}", style.color_bold("cause", color), style.bold(":"));
    // "  cause: " is 9 columns wide.
    let cause_indent = "         ";
    for cause in &diag.causes {
        write_labeled_block(out, &cause_prefix, cause_indent, cause)?;
    }

    let hint_prefix = format!("{}{}", style.cyan_bold("hint"), style.bold(":"));
    // "hint: " is 6 columns wide.
    let hint_indent = "      ";
    for hint in &diag.hints {
        writeln!(out)?;
        write_labeled_block(out, &hint_prefix, hint_indent, hint)?;
    }

    Ok(())
}

fn write_labeled_block(
    out: &mut impl Write,
    prefix: &str,
    continuation_indent: &str,
    text: &str,
) -> std::io::Result<()> {
    let mut lines = text.lines();
    if let Some(first) = lines.next() {
        writeln!(out, "{prefix} {first}")?;
        for line in lines {
            if line.trim().is_empty() {
                writeln!(out)?;
            } else {
                writeln!(out, "{continuation_indent}{line}")?;
            }
        }
    } else {
        writeln!(out, "{prefix}")?;
    }
    Ok(())
}

/// Print a single-line or multi-line warning to stderr with stream-aware styling.
pub(crate) fn eprintln_warning(message: impl fmt::Display) {
    let style = Style::stderr();
    let diag = Diagnostic::new(message.to_string());
    let mut stderr = std::io::stderr().lock();
    let _ = write_diagnostic(&mut stderr, style, "warning", AnsiColors::Yellow, &diag);
}

/// Print a warning to stderr after scrubbing any sensitive values held by `scrubber`.
pub(crate) fn eprintln_warning_scrubbed(
    message: impl fmt::Display,
    scrubber: &crate::secrets::SecretScrubber,
) {
    let style = Style::stderr();
    let mut diag = Diagnostic::new(message.to_string());
    diag.scrub(scrubber);
    let mut stderr = std::io::stderr().lock();
    let _ = write_diagnostic(&mut stderr, style, "warning", AnsiColors::Yellow, &diag);
}

/// Print a plain error message to stderr after scrubbing any sensitive values in `scrubber`.
pub(crate) fn eprintln_error_msg_scrubbed(
    message: impl fmt::Display,
    scrubber: &crate::secrets::SecretScrubber,
) {
    let style = Style::stderr();
    let mut diag = Diagnostic::new(message.to_string());
    diag.scrub(scrubber);
    let mut stderr = std::io::stderr().lock();
    let _ = write_diagnostic(&mut stderr, style, "error", AnsiColors::Red, &diag);
}

/// Print a structured [`crate::error::Error`] diagnostic (`error:`, indented `cause:`
/// lines, and `hint:` where known) to stderr with stream-aware styling.
pub(crate) fn eprintln_error(err: &crate::error::Error) {
    let style = Style::stderr();
    let diag = err.diagnostic();
    let mut stderr = std::io::stderr().lock();
    let _ = write_diagnostic(&mut stderr, style, "error", AnsiColors::Red, &diag);
}

/// Print a structured [`crate::error::Error`] diagnostic to stderr after scrubbing any
/// sensitive values held by `scrubber`.
pub(crate) fn eprintln_error_scrubbed(
    err: &crate::error::Error,
    scrubber: &crate::secrets::SecretScrubber,
) {
    let style = Style::stderr();
    let mut diag = err.diagnostic();
    diag.scrub(scrubber);
    let mut stderr = std::io::stderr().lock();
    let _ = write_diagnostic(&mut stderr, style, "error", AnsiColors::Red, &diag);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_color_honours_explicit_choice_over_environment() {
        assert!(resolve_color(
            ColorChoice::Always,
            false,
            Some(OsStr::new("1")),
            None,
            None,
            Some(OsStr::new("0")),
            Some(OsStr::new("dumb")),
        ));
        assert!(!resolve_color(
            ColorChoice::Never,
            true,
            None,
            Some(OsStr::new("1")),
            Some(OsStr::new("1")),
            None,
            None,
        ));
    }

    #[test]
    fn resolve_color_auto_respects_no_color_and_tty() {
        // Non-empty NO_COLOR disables colour even on a TTY or with CLICOLOR_FORCE.
        assert!(!resolve_color(
            ColorChoice::Auto,
            true,
            Some(OsStr::new("1")),
            Some(OsStr::new("1")),
            None,
            None,
            None,
        ));
        // Empty NO_COLOR is ignored per no-color.org.
        assert!(resolve_color(
            ColorChoice::Auto,
            true,
            Some(OsStr::new("")),
            None,
            None,
            None,
            None,
        ));
        // Non-TTY defaults to plain text.
        assert!(!resolve_color(
            ColorChoice::Auto,
            false,
            None,
            None,
            None,
            None,
            None,
        ));
        // TTY defaults to colour.
        assert!(resolve_color(
            ColorChoice::Auto,
            true,
            None,
            None,
            None,
            None,
            None,
        ));
        // CLICOLOR_FORCE / FORCE_COLOR enables colour on non-TTY.
        assert!(resolve_color(
            ColorChoice::Auto,
            false,
            None,
            Some(OsStr::new("1")),
            None,
            None,
            None,
        ));
        assert!(resolve_color(
            ColorChoice::Auto,
            false,
            None,
            None,
            Some(OsStr::new("1")),
            None,
            None,
        ));
        // CLICOLOR_FORCE=0 does not force colour on non-TTY.
        assert!(!resolve_color(
            ColorChoice::Auto,
            false,
            None,
            Some(OsStr::new("0")),
            None,
            None,
            None,
        ));
        // CLICOLOR=0 and TERM=dumb disable colour on TTY.
        assert!(!resolve_color(
            ColorChoice::Auto,
            true,
            None,
            None,
            None,
            Some(OsStr::new("0")),
            None,
        ));
        assert!(!resolve_color(
            ColorChoice::Auto,
            true,
            None,
            None,
            None,
            None,
            Some(OsStr::new("dumb")),
        ));
    }

    #[test]
    fn format_duration_covers_all_scales() {
        assert_eq!(format_duration(Duration::from_nanos(0)), "0.00ms");
        assert_eq!(format_duration(Duration::from_micros(450)), "0.45ms");
        assert_eq!(format_duration(Duration::from_millis(6)), "6ms");
        assert_eq!(format_duration(Duration::from_millis(999)), "999ms");
        assert_eq!(format_duration(Duration::from_millis(1234)), "1.23s");
        assert_eq!(format_duration(Duration::from_secs(65)), "1m 05s");
        assert_eq!(format_duration(Duration::from_secs(125)), "2m 05s");
    }

    #[test]
    fn format_count_groups_thousands() {
        assert_eq!(format_count(0), "0");
        assert_eq!(format_count(42), "42");
        assert_eq!(format_count(999), "999");
        assert_eq!(format_count(1_000), "1,000");
        assert_eq!(format_count(12_345), "12,345");
        assert_eq!(format_count(1_234_567), "1,234,567");
    }

    #[test]
    fn format_bytes_renders_iec_units() {
        assert_eq!(format_bytes(0), "0 B");
        assert_eq!(format_bytes(512), "512 B");
        assert_eq!(format_bytes(1024), "1.0 KiB");
        assert_eq!(format_bytes(1536), "1.5 KiB");
        assert_eq!(format_bytes(1024 * 1024), "1.0 MiB");
    }

    #[test]
    fn format_verb_right_aligns_identically_with_and_without_colour() {
        let plain_ran = format_verb_line(
            Style::plain(),
            VerbTone::Done,
            "Ran",
            "load",
            Some("-> a (100 rows)"),
            Some(Duration::from_millis(12)),
        );
        assert_eq!(plain_ran, "        Ran load -> a (100 rows) in 12ms");
        assert!(!plain_ran.contains('\u{1b}'));

        let plain_skip = format_verb_line(
            Style::plain(),
            VerbTone::Skipped,
            "Skipped",
            "export",
            Some("(hash_clean)"),
            None,
        );
        assert_eq!(plain_skip, "    Skipped export (hash_clean)");

        // Nouns start at the exact same visible column (VERB_WIDTH + 1 = 12).
        assert_eq!(plain_ran.find("load"), Some(VERB_WIDTH + 1));
        assert_eq!(plain_skip.find("export"), Some(VERB_WIDTH + 1));

        // Coloured output strips back to the exact same plain text.
        let colored_ran = format_verb_line(
            Style::colored(),
            VerbTone::Done,
            "Ran",
            "load",
            Some("-> a (100 rows)"),
            Some(Duration::from_millis(12)),
        );
        assert!(colored_ran.contains('\u{1b}'));
        assert_eq!(crate::runner::strip_ansi(&colored_ran), plain_ran);
    }

    #[test]
    fn summary_and_plus_lines_render_cleanly() {
        let summary = format_summary_line(
            Style::plain(),
            "Finished",
            "3 steps",
            Some("1 skipped"),
            Duration::from_millis(48),
        );
        assert_eq!(summary, "Finished 3 steps (1 skipped) in 48ms");

        let plus = format_plus_line(Style::plain(), "table", "orders", Some("1,200 rows"));
        assert_eq!(plus, " + table orders (1,200 rows)");
    }

    #[test]
    fn write_diagnostic_renders_causes_and_hints_with_indentation() {
        let diag = Diagnostic::new("step 'transform' failed (exit code 1)")
            .with_cause("Binder Error: column \"foo\" not found\nLINE 2: SELECT foo FROM a;")
            .with_hint("Check the column names in models/transform.sql.");

        let mut plain = Vec::new();
        write_diagnostic(&mut plain, Style::plain(), "error", AnsiColors::Red, &diag).unwrap();
        let plain = String::from_utf8(plain).unwrap();
        assert_eq!(
            plain,
            "error: step 'transform' failed (exit code 1)\n\
             \x20\x20cause: Binder Error: column \"foo\" not found\n\
             \x20\x20\x20\x20\x20\x20\x20\x20\x20LINE 2: SELECT foo FROM a;\n\
             \n\
             hint: Check the column names in models/transform.sql.\n"
        );
        assert!(!plain.contains('\u{1b}'));

        let mut colored = Vec::new();
        write_diagnostic(
            &mut colored,
            Style::colored(),
            "error",
            AnsiColors::Red,
            &diag,
        )
        .unwrap();
        let colored = String::from_utf8(colored).unwrap();
        assert!(colored.contains('\u{1b}'));
        assert_eq!(crate::runner::strip_ansi(&colored), plain);
    }
}
