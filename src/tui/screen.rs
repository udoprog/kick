//! The terminal, or whatever stderr is, which everything is written to.

use std::io::Write;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use prodash::render::line;

use super::display::{CommandEvent, Display, Node, push_command};
use super::line::{Format, Line, Output};

/// Most lines shown for what a display has running.
const MAX_ACTIVE_LINES: usize = 8;

/// What a step is on is drawn no more often than this. The latest is drawn with
/// the next tick, or whatever else is drawn before that.
const REDRAW_INTERVAL: Duration = Duration::from_millis(50);

/// How progress is shown.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Mode {
    /// Not at all, which is the case until configured, such as in tests.
    Off,
    /// Only the lines which are left behind.
    Lines,
    /// What is running is drawn below the lines which are left behind.
    Live,
}

pub(super) struct Settings {
    pub(super) mode: Mode,
    pub(super) colored: bool,
    /// Whether what is written to stdout is colored.
    pub(super) stdout_colored: bool,
    pub(super) stdout_is_terminal: bool,
    pub(super) verbose: u8,
    /// The columns and rows of the terminal, which are detected if not set.
    pub(super) size: Option<(u16, u16)>,
    /// The time, which stands still if it is set.
    pub(super) now: Option<Instant>,
}

impl Settings {
    fn now(&self) -> Instant {
        self.now.unwrap_or_else(Instant::now)
    }
}

pub(super) struct Screen {
    inner: Mutex<Inner>,
}

struct Inner {
    settings: Settings,
    out: Box<dyn Write + Send>,
    stdout: Box<dyn Write + Send>,
    /// Whether the lines which are left behind go to stdout.
    lines_to_stdout: bool,
    displays: Vec<Display>,
    next_id: u64,
    /// How many lines are drawn for what is running.
    drawn: usize,
    /// How many are writing straight to the terminal, during which nothing is
    /// drawn.
    suspended: usize,
    tick: usize,
    last_drawn: Option<Instant>,
}

impl Screen {
    pub(super) fn new(
        settings: Settings,
        out: impl Write + Send + 'static,
        stdout: impl Write + Send + 'static,
    ) -> Arc<Self> {
        Arc::new(Self {
            inner: Mutex::new(Inner {
                settings,
                out: Box::new(out),
                stdout: Box::new(stdout),
                lines_to_stdout: false,
                displays: Vec::new(),
                next_id: 1,
                drawn: 0,
                suspended: 0,
                tick: 0,
                last_drawn: None,
            }),
        })
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(super) fn configure(&self, settings: Settings) {
        self.lock().settings = settings;
    }

    pub(super) fn lines_to_stdout(&self) {
        self.lock().lines_to_stdout = true;
    }

    pub(super) fn mode(&self) -> Mode {
        self.lock().settings.mode
    }

    pub(super) fn verbose(&self) -> u8 {
        self.lock().settings.verbose
    }

    pub(super) fn now(&self) -> Instant {
        self.lock().settings.now()
    }

    /// Whether the time passes, so that what is running has to be drawn anew
    /// every so often.
    pub(super) fn is_ticking(&self) -> bool {
        let inner = self.lock();
        inner.settings.mode == Mode::Live && inner.settings.now.is_none()
    }

    /// Whether anything is being drawn.
    pub(super) fn is_active(&self) -> bool {
        let inner = self.lock();
        inner.settings.mode == Mode::Live && !inner.displays.is_empty()
    }

    pub(super) fn open(&self, label: String, total: usize) -> u64 {
        let mut inner = self.lock();
        let id = inner.next_id;
        inner.next_id = inner.next_id.wrapping_add(1);
        let now = inner.settings.now();
        inner.displays.push(Display::new(id, label, total, now));
        inner.print(&[]);
        id
    }

    pub(super) fn close(&self, id: u64) {
        let mut inner = self.lock();
        inner.displays.retain(|d| d.id != id);
        inner.print(&[]);
    }

    /// Change what is shown.
    pub(super) fn update<T>(&self, id: u64, f: impl FnOnce(&mut Display) -> T) -> Option<T> {
        let mut inner = self.lock();
        let result = inner.display(id).map(f);
        inner.print(&[]);
        result
    }

    /// Change a task or step, which can be done at any rate.
    pub(super) fn update_node(&self, id: u64, node: u64, f: impl FnOnce(&mut Node)) {
        let mut inner = self.lock();

        if let Some(node) = inner.display(id).and_then(|d| d.get_mut(node)) {
            f(node);
        }

        let now = inner.settings.now();

        if inner
            .last_drawn
            .is_none_or(|last| now.saturating_duration_since(last) >= REDRAW_INTERVAL)
        {
            inner.print(&[]);
        }
    }

    /// Change what is shown, leaving the returned lines behind.
    pub(super) fn finish(&self, id: u64, f: impl FnOnce(&mut Display, Mode) -> Vec<Line>) {
        let mut inner = self.lock();
        let mode = inner.settings.mode;
        let lines = inner.display(id).map(|d| f(d, mode)).unwrap_or_default();
        inner.print(&lines);
    }

    /// Show what a command is up to, which belongs to a task or step if `node`
    /// is set.
    pub(super) fn command(
        &self,
        node: Option<(u64, u64)>,
        host: Option<&str>,
        events: &[CommandEvent<'_>],
    ) {
        let mut inner = self.lock();

        let start = node
            .and_then(|(id, node)| Some(inner.display(id)?.command_line(node)))
            .unwrap_or_default();

        let lines = events
            .iter()
            .map(|event| match *event {
                CommandEvent::Output(output) => {
                    let mut line = Line::default();
                    line.push_output(output);
                    line
                }
                _ => {
                    let mut line = start.clone();
                    push_command(&mut line, host, event);
                    line
                }
            })
            .collect::<Vec<_>>();

        inner.print(&lines);
    }

    pub(super) fn tick(&self) {
        let mut inner = self.lock();
        inner.tick = inner.tick.wrapping_add(1);
        inner.print(&[]);
    }

    /// Write as is, above anything which is drawn.
    pub(super) fn write(&self, stdout: &[u8], stderr: &[u8]) {
        let mut inner = self.lock();
        inner.erase();

        if !stdout.is_empty() {
            _ = inner.stdout.write_all(stdout);
            _ = inner.stdout.flush();
        }

        _ = inner.out.write_all(stderr);
        inner.print(&[]);
        _ = inner.out.flush();
    }

    /// Draw nothing until resumed as many times as suspended.
    pub(super) fn suspend(&self) {
        let mut inner = self.lock();
        inner.erase();
        inner.suspended = inner.suspended.saturating_add(1);
    }

    pub(super) fn resume(&self) {
        let mut inner = self.lock();
        inner.suspended = inner.suspended.saturating_sub(1);
        inner.print(&[]);
    }
}

impl Inner {
    fn display(&mut self, id: u64) -> Option<&mut Display> {
        self.displays.iter_mut().find(|d| d.id == id)
    }

    fn push_erase(&mut self, out: &mut Vec<u8>) {
        if self.drawn > 0 {
            _ = write!(out, "\x1b[{}A\r\x1b[J", self.drawn);
            self.drawn = 0;
        }
    }

    fn erase(&mut self) {
        let mut out = Vec::new();
        self.push_erase(&mut out);

        if !out.is_empty() {
            _ = self.out.write_all(&out);
            _ = self.out.flush();
        }
    }

    /// Leave lines behind and draw what is running anew.
    fn print(&mut self, lines: &[Line]) {
        let draw = self.settings.mode == Mode::Live && self.suspended == 0;

        if lines.is_empty() && !draw {
            return;
        }

        let format = Format {
            colored: self.settings.colored,
            output: Output::Short,
        };

        let mut out = Vec::new();

        if self.lines_to_stdout && !lines.is_empty() {
            // NB: This is the result of the command, so whatever reads it gets
            // all there is, and a terminal all that it can take.
            let format = Format {
                colored: self.settings.stdout_colored,
                output: if self.settings.stdout_is_terminal {
                    Output::Whole
                } else {
                    Output::Raw
                },
            };

            let mut stdout = Vec::new();

            for line in lines {
                line.render(format, &mut stdout);
            }

            // NB: Both can be the same terminal, so what is drawn has to be
            // gone before anything is written above it.
            self.erase();
            _ = self.stdout.write_all(&stdout);
            _ = self.stdout.flush();
        } else {
            self.push_erase(&mut out);

            for line in lines {
                line.render(format, &mut out);
            }
        }

        if draw {
            let (columns, rows) = self.settings.size.unwrap_or_else(terminal_size);
            // NB: The last column is left empty, since some terminals wrap
            // once it is written to.
            let width = usize::from(columns).saturating_sub(1).max(1);
            let max = MAX_ACTIVE_LINES.min(usize::from(rows).saturating_sub(3));
            let now = self.settings.now();
            self.last_drawn = Some(now);

            for display in &self.displays {
                for line in display.render(now, self.tick, width, max) {
                    line.render(format, &mut out);
                    self.drawn = self.drawn.saturating_add(1);
                }
            }
        }

        if !out.is_empty() {
            _ = self.out.write_all(&out);
            _ = self.out.flush();
        }
    }
}

fn terminal_size() -> (u16, u16) {
    line::Options::default()
        .auto_configure(line::StreamKind::Stderr)
        .terminal_dimensions
}

/// Splits what a command prints into lines, showing them as they are completed.
pub(super) struct Lines {
    partial: Vec<u8>,
}

impl Lines {
    pub(super) fn new() -> Self {
        Self {
            partial: Vec::new(),
        }
    }

    pub(super) fn push(&mut self, bytes: &[u8], show: impl FnOnce(&[CommandEvent<'_>])) {
        self.partial.extend_from_slice(bytes);

        let Some(end) = self.partial.iter().rposition(|&b| b == b'\n') else {
            return;
        };

        let rest = self.partial.split_off(end.saturating_add(1));
        let complete = std::mem::replace(&mut self.partial, rest);
        let complete = complete.strip_suffix(b"\n").unwrap_or(&complete);

        let events = complete
            .split(|&b| b == b'\n')
            .map(CommandEvent::Output)
            .collect::<Vec<_>>();

        show(&events);
    }

    /// Show the last line if it was not ended.
    pub(super) fn finish(&mut self, show: impl FnOnce(&[CommandEvent<'_>])) {
        let partial = std::mem::take(&mut self.partial);

        if !partial.is_empty() {
            show(&[CommandEvent::Output(&partial)]);
        }
    }
}
