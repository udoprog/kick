//! Lines made up of styled text, and cleaning up what other programs print.

use std::fmt::Write;
use std::time::Duration;

use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

/// Longer lines printed by a command are cut off, such as a whole JSON document.
const MAX_OUTPUT_CHARS: usize = 2000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Style {
    Plain,
    Bold,
    Dim,
    /// The repo something belongs to.
    Repo,
    Active,
    Success,
    Failure,
}

impl Style {
    fn code(self) -> &'static str {
        match self {
            Style::Plain => "",
            Style::Bold => "\x1b[1m",
            Style::Dim => "\x1b[90m",
            Style::Repo => "\x1b[36m",
            Style::Active => "\x1b[1;36m",
            Style::Success => "\x1b[1;32m",
            Style::Failure => "\x1b[1;31m",
        }
    }
}

#[derive(Clone, Debug, Default)]
pub(super) struct Line {
    spans: Vec<(Style, String)>,
    /// What a command printed, which comes last and has colors of its own.
    output: Option<Vec<u8>>,
}

impl Line {
    /// Add text, in which anything that would move the cursor is replaced.
    pub(super) fn push(&mut self, style: Style, text: impl AsRef<str>) -> &mut Self {
        let text = text
            .as_ref()
            .chars()
            .map(|c| if c.is_control() { ' ' } else { c })
            .collect::<String>();

        if !text.is_empty() {
            self.spans.push((style, text));
        }

        self
    }

    /// Add text, keeping its line breaks.
    pub(super) fn push_command(&mut self, text: &str) -> &mut Self {
        self.spans.push((Style::Bold, text.to_owned()));
        self
    }

    pub(super) fn append(&mut self, line: Line) -> &mut Self {
        self.spans.extend(line.spans);
        self
    }

    pub(super) fn push_output(&mut self, output: &[u8]) -> &mut Self {
        self.output = Some(output.to_owned());
        self
    }

    /// Add spaces until the text is `width` wide.
    pub(super) fn pad_to(&mut self, width: usize) -> &mut Self {
        let missing = width.saturating_sub(self.width());

        if missing > 0 {
            self.spans.push((Style::Plain, " ".repeat(missing)));
        }

        self
    }

    pub(super) fn width(&self) -> usize {
        self.spans.iter().map(|(_, text)| text.width()).sum()
    }

    /// Cut the line off so that it fits in `max` columns.
    pub(super) fn truncate(&mut self, max: usize) {
        if self.width() <= max {
            return;
        }

        let mut left = max.saturating_sub(1);
        let mut spans = Vec::new();

        for (style, text) in self.spans.drain(..) {
            let width = text.width();

            if width <= left {
                left = left.saturating_sub(width);
                spans.push((style, text));
                continue;
            }

            spans.push((style, take_width(text.chars(), left)));
            break;
        }

        if max > 0 {
            spans.push((Style::Dim, "…".to_owned()));
        }

        self.spans = spans;
    }

    pub(super) fn render(&self, colored: bool, out: &mut String) {
        for (style, text) in &self.spans {
            let code = if colored { style.code() } else { "" };

            if code.is_empty() || text.trim().is_empty() {
                out.push_str(text);
            } else {
                _ = write!(out, "{code}{text}\x1b[0m");
            }
        }

        if let Some(output) = &self.output {
            let output = clean_output(output, colored);
            out.push_str(&output);

            if output.is_empty() {
                out.truncate(out.trim_end_matches(' ').len());
            }

            if output.contains('\x1b') {
                out.push_str("\x1b[0m");
            }
        } else {
            out.truncate(out.trim_end_matches(' ').len());
        }
    }
}

fn take_width(chars: impl Iterator<Item = char>, max: usize) -> String {
    let mut left = max;

    chars
        .take_while(|c| match left.checked_sub(c.width().unwrap_or(0)) {
            Some(rest) => {
                left = rest;
                true
            }
            None => false,
        })
        .collect()
}

/// Shorten a path to its end, which is what tells repos apart.
pub(super) fn shorten_start(text: &str, max: usize) -> String {
    if text.width() <= max {
        return text.to_owned();
    }

    let end = take_width(text.chars().rev(), max.saturating_sub(1));
    let mut out = String::from("…");
    out.extend(end.chars().rev());
    out
}

/// Clean up a line printed by a command, so that it can't affect anything but
/// itself. Of its escape sequences only colors are kept, if `colored` is set.
pub(super) fn clean_output(line: &[u8], colored: bool) -> String {
    let text = String::from_utf8_lossy(line);
    let text = text.trim_end_matches(['\r', '\n']);
    // NB: Progress bars overwrite their line, so only the last state is shown.
    let text = text.rsplit('\r').next().unwrap_or(text);

    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    let mut count = 0usize;

    while let Some(c) = chars.next() {
        if c == '\x1b' {
            match chars.next() {
                Some('[') => {
                    let mut params = String::new();

                    for c in chars.by_ref() {
                        params.push(c);

                        if ('@'..='~').contains(&c) {
                            break;
                        }
                    }

                    if colored && params.ends_with('m') {
                        out.push_str("\x1b[");
                        out.push_str(&params);
                    }
                }
                Some(']' | 'P' | 'X' | '^' | '_') => {
                    while let Some(c) = chars.next() {
                        if c == '\x07' || c == '\u{9c}' {
                            break;
                        }

                        if c == '\x1b' {
                            chars.next_if_eq(&'\\');
                            break;
                        }
                    }
                }
                _ => {}
            }

            continue;
        }

        if c.is_control() && c != '\t' {
            continue;
        }

        if count == MAX_OUTPUT_CHARS {
            _ = write!(out, "… ({} bytes)", line.len());
            break;
        }

        out.push(c);
        count = count.saturating_add(1);
    }

    out
}

pub(super) fn format_duration(d: Duration) -> String {
    let total = d.as_secs();

    match total {
        0..60 => format!("{total}.{}s", d.subsec_millis() / 100),
        60..3600 => format!("{}m{:02}s", total / 60, total % 60),
        _ => format!("{}h{:02}m", total / 3600, total / 60 % 60),
    }
}

/// Format a number of bytes like [`set_byte_progress`] does, such as `12.3 MB`.
///
/// [`set_byte_progress`]: super::set_byte_progress
pub(crate) fn format_bytes(bytes: u64) -> String {
    const UNITS: &[&str] = &["kB", "MB", "GB", "TB"];

    if bytes < 1000 {
        return format!("{bytes} B");
    }

    let mut value = bytes as f64 / 1000.0;
    let mut unit = "kB";

    for next in UNITS.iter().skip(1) {
        if value < 999.95 {
            break;
        }

        value /= 1000.0;
        unit = next;
    }

    format!("{value:.1} {unit}")
}
