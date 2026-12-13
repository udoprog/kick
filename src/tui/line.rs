//! Lines made up of styled text, and cleaning up what other programs print.

use std::fmt::Write as _;
use std::io::Write as _;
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
    Hint,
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
            Style::Hint => "\x1b[1;34m",
        }
    }
}

/// What is done to what a command prints.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Output {
    /// Only what can't affect the terminal is kept, of which not too much.
    Short,
    /// Like `Short`, but however much there is.
    Whole,
    /// It is left as it is.
    Raw,
}

/// How lines are written.
#[derive(Clone, Copy, Debug)]
pub(super) struct Format {
    pub(super) colored: bool,
    pub(super) output: Output,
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

    /// Write the line and end it.
    pub(super) fn render(&self, format: Format, out: &mut Vec<u8>) {
        for (style, text) in &self.spans {
            let code = if format.colored { style.code() } else { "" };

            if code.is_empty() || text.trim().is_empty() {
                out.extend_from_slice(text.as_bytes());
            } else {
                _ = write!(out, "{code}{text}\x1b[0m");
            }
        }

        let Some(output) = &self.output else {
            trim_end(out);
            out.push(b'\n');
            return;
        };

        if format.output == Output::Raw {
            out.extend_from_slice(output);
        } else {
            let max = (format.output == Output::Short).then_some(MAX_OUTPUT_CHARS);
            let output = clean_output(output, format.colored, max);
            out.extend_from_slice(output.as_bytes());

            if output.is_empty() {
                trim_end(out);
            }

            if output.contains('\x1b') {
                out.extend_from_slice(b"\x1b[0m");
            }
        }

        out.push(b'\n');
    }
}

fn trim_end(out: &mut Vec<u8>) {
    let end = out.iter().rposition(|&b| b != b' ');
    out.truncate(end.map_or(0, |end| end.saturating_add(1)));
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
/// It is cut off after `max` characters.
pub(super) fn clean_output(line: &[u8], colored: bool, max: Option<usize>) -> String {
    let text = String::from_utf8_lossy(line);
    let text = text.trim_end_matches(['\r', '\n']);
    // NB: Progress bars overwrite their line, so only the last state is shown.
    let text = text.rsplit('\r').next().unwrap_or(text);

    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    let mut count = 0usize;

    while let Some(c) = chars.next() {
        // What follows an escape also exists as a single character.
        let sequence = match c {
            '\x1b' => chars.next_if(|c| ('0'..='~').contains(c)).or(Some('\x1b')),
            '\u{9b}' => Some('['),
            '\u{90}' | '\u{98}' | '\u{9d}' | '\u{9e}' | '\u{9f}' => Some(']'),
            _ => None,
        };

        match sequence {
            Some('[') => {
                let mut params = String::new();

                while let Some(c) = chars.next_if(|c| (' '..='?').contains(c)) {
                    params.push(c);
                }

                let end = chars.next_if(|c| ('@'..='~').contains(c));

                // NB: With anything else in it, it is something other than a
                // color.
                let is_color =
                    end == Some('m') && params.chars().all(|c| matches!(c, '0'..='9' | ';' | ':'));

                if colored && is_color {
                    _ = write!(out, "\x1b[{params}m");
                }

                continue;
            }
            // Text for the terminal itself, such as a title or a link.
            Some(']' | 'P' | 'X' | '^' | '_') => {
                // NB: An escape ends it, whatever that is the start of.
                while let Some(c) = chars.next_if(|&c| c != '\x1b') {
                    if matches!(c, '\x07' | '\u{9c}') {
                        break;
                    }
                }

                continue;
            }
            // Such as `ESC ( B`, which picks a character set.
            Some('\x1b') => {
                while chars.next_if(|c| (' '..='/').contains(c)).is_some() {}
                chars.next_if(|c| ('0'..='~').contains(c));
                continue;
            }
            Some(_) => continue,
            None => {}
        }

        if c.is_control() && c != '\t' {
            continue;
        }

        if max == Some(count) {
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
