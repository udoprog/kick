//! The terminal, or whatever stderr is, which everything is written to.

use std::io::{self, Write};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use prodash::render::line;

use super::display::{CommandEvent, Display, Node, push_command};
use super::line::Line;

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
    pub(super) verbose: u8,
    /// The columns and rows of the terminal, which are detected if not set.
    pub(super) size: Option<(u16, u16)>,
}

pub(super) struct Screen {
    inner: Mutex<Inner>,
}

struct Inner {
    settings: Settings,
    out: Box<dyn Write + Send>,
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
    pub(super) fn new(settings: Settings, out: impl Write + Send + 'static) -> Arc<Self> {
        Arc::new(Self {
            inner: Mutex::new(Inner {
                settings,
                out: Box::new(out),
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

    pub(super) fn mode(&self) -> Mode {
        self.lock().settings.mode
    }

    pub(super) fn verbose(&self) -> u8 {
        self.lock().settings.verbose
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
        inner
            .displays
            .push(Display::new(id, label, total, Instant::now()));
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

        if inner
            .last_drawn
            .is_none_or(|last| last.elapsed() >= REDRAW_INTERVAL)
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
            .map(|event| {
                let mut line = start.clone();
                push_command(&mut line, host, event);
                line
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
            let mut out = io::stdout().lock();
            _ = out.write_all(stdout);
            _ = out.flush();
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

    fn push_erase(&mut self, out: &mut String) {
        if self.drawn > 0 {
            out.push_str(&format!("\x1b[{}A\r\x1b[J", self.drawn));
            self.drawn = 0;
        }
    }

    fn erase(&mut self) {
        let mut out = String::new();
        self.push_erase(&mut out);

        if !out.is_empty() {
            _ = self.out.write_all(out.as_bytes());
            _ = self.out.flush();
        }
    }

    /// Leave lines behind and draw what is running anew.
    fn print(&mut self, lines: &[Line]) {
        let draw = self.settings.mode == Mode::Live && self.suspended == 0;

        if lines.is_empty() && !draw {
            return;
        }

        let colored = self.settings.colored;
        let mut out = String::new();
        self.push_erase(&mut out);

        for line in lines {
            line.render(colored, &mut out);
            out.push('\n');
        }

        if draw {
            let (columns, rows) = self.settings.size.unwrap_or_else(terminal_size);
            // NB: The last column is left empty, since some terminals wrap
            // once it is written to.
            let width = usize::from(columns).saturating_sub(1).max(1);
            let max = MAX_ACTIVE_LINES.min(usize::from(rows).saturating_sub(3));
            let now = Instant::now();
            self.last_drawn = Some(now);

            for display in &self.displays {
                for line in display.render(now, self.tick, width, max) {
                    line.render(colored, &mut out);
                    out.push('\n');
                    self.drawn = self.drawn.saturating_add(1);
                }
            }
        }

        if !out.is_empty() {
            _ = self.out.write_all(out.as_bytes());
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
