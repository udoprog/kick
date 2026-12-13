//! Interactive terminal UI for live parallel progress and coordinated output.
//!
//! When enabled (stderr and stdout are terminals, and neither `--no-tui` nor
//! `KICK_NO_TUI` is set), active operations render a live colorful progress bar
//! and active task list on stderr. Any completed command output or tracing log
//! temporarily clears the live region, writes cleanly, and redraws below it so
//! output is never interleaved or corrupted.
//!
//! When the live TUI is disabled (via `--no-tui`, `KICK_NO_TUI`, `TERM=dumb`,
//! or non-terminal stdio), completed tasks print one line each to stderr as
//! they finish, colored when stderr is a color-capable terminal.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::env;
use std::io::{self, IsTerminal, Write};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use prodash::render::line;
use termcolor::{Buffer, ColorChoice};

/// Spinner frames for live progress.
const SPINNER: &[&str] = &["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

/// Tick interval for refreshing spinner and elapsed timers.
const TICK_INTERVAL: Duration = Duration::from_millis(80);

/// Width of the progress bar in cells.
const BAR_WIDTH: usize = 20;

/// Maximum number of active task lines shown below the header.
const MAX_ACTIVE_LINES: usize = 8;

/// How [`Progress`] renders task activity on stderr.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
enum ProgressMode {
    /// Progress output is disabled (default before [`configure`], e.g. in tests).
    Off = 0,
    /// Print one line to stderr as each task completes.
    Lines = 1,
    /// Interactive live-updating progress display on stderr.
    Live = 2,
}

/// Active progress rendering mode for this process.
static MODE: AtomicU8 = AtomicU8::new(ProgressMode::Off as u8);

/// Whether ANSI colors are allowed for TUI rendering.
static COLORED: AtomicBool = AtomicBool::new(true);

/// Serializes all terminal output so parallel workers never interleave writes.
static OUTPUT_LOCK: OnceLock<Mutex<Option<Arc<Mutex<State>>>>> = OnceLock::new();

fn output_lock() -> &'static Mutex<Option<Arc<Mutex<State>>>> {
    OUTPUT_LOCK.get_or_init(|| Mutex::new(None))
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

/// Configure the global TUI state from CLI options, environment variables, and
/// terminal detection.
///
/// The interactive live TUI is disabled (falling back to line-by-line progress
/// output on stderr) if any of the following hold:
/// - `no_tui` (`--no-tui`) is set,
/// - `KICK_NO_TUI` is set to a truthy value (non-empty and not `0` or `false`),
/// - either stdout or stderr is not a terminal (e.g., piped to `less` or `grep`),
/// - `TERM` is `"dumb"`.
pub(crate) fn configure(no_tui: bool) {
    let env_disabled = env::var("KICK_NO_TUI")
        .ok()
        .is_some_and(|v| is_env_truthy(&v));

    let dumb_term = env::var("TERM")
        .ok()
        .is_some_and(|v| v.eq_ignore_ascii_case("dumb"));

    let is_tty = io::stderr().is_terminal() && io::stdout().is_terminal();
    let mode = select_mode(no_tui, env_disabled, dumb_term, is_tty);

    let no_color = env::var_os("NO_COLOR").is_some_and(|v| !v.is_empty());
    let colored = !no_color && !dumb_term;

    MODE.store(mode as u8, Ordering::Relaxed);
    COLORED.store(colored, Ordering::Relaxed);
}

fn select_mode(no_tui: bool, env_disabled: bool, dumb_term: bool, is_tty: bool) -> ProgressMode {
    if !no_tui && !env_disabled && !dumb_term && is_tty {
        ProgressMode::Live
    } else {
        ProgressMode::Lines
    }
}

fn progress_mode() -> ProgressMode {
    match MODE.load(Ordering::Relaxed) {
        1 => ProgressMode::Lines,
        2 => ProgressMode::Live,
        _ => ProgressMode::Off,
    }
}

/// Returns `true` if `value` is a truthy environment variable value.
fn is_env_truthy(value: &str) -> bool {
    let trimmed = value.trim();
    !trimmed.is_empty() && trimmed != "0" && !trimmed.eq_ignore_ascii_case("false")
}

/// Returns whether the interactive live TUI is currently enabled.
#[inline]
pub(crate) fn is_enabled() -> bool {
    progress_mode() == ProgressMode::Live
}

/// Returns whether a live TUI progress display is currently being drawn, in
/// which case anything written straight to the terminal interleaves with it.
pub(crate) fn is_active() -> bool {
    lock(output_lock()).is_some()
}

/// Returns whether ANSI colors are enabled.
#[inline]
pub(crate) fn is_colored() -> bool {
    COLORED.load(Ordering::Relaxed)
}

/// Returns whether ANSI colors should be emitted on stderr.
#[inline]
pub(crate) fn is_stderr_colored() -> bool {
    io::stderr().is_terminal() && is_colored()
}

/// Color choice for `termcolor::StandardStream` respecting `NO_COLOR`.
#[inline]
pub(crate) fn color_choice() -> ColorChoice {
    if is_colored() {
        ColorChoice::Auto
    } else {
        ColorChoice::Never
    }
}

/// Construct a `termcolor::Buffer` matching stdout's terminal/color capability.
pub(crate) fn stdout_buffer() -> Buffer {
    if io::stdout().is_terminal() && is_colored() {
        Buffer::ansi()
    } else {
        Buffer::no_color()
    }
}

/// Write buffered stdout and stderr atomically without colliding with any
/// active TUI progress display.
pub(crate) fn write_output(stdout_bytes: &[u8], stderr_bytes: &[u8]) {
    if stdout_bytes.is_empty() && stderr_bytes.is_empty() {
        return;
    }

    let guard = lock(output_lock());

    if let Some(active) = guard.as_ref() {
        let mut state = lock(active);
        state.erase();
        write_streams(stdout_bytes, stderr_bytes);
        state.draw();
    } else {
        write_streams(stdout_bytes, stderr_bytes);
    }
}

/// Write raw bytes to stderr without colliding with any active TUI progress
/// display.
pub(crate) fn write_stderr(bytes: &[u8]) {
    if bytes.is_empty() {
        return;
    }

    let guard = lock(output_lock());

    if let Some(active) = guard.as_ref() {
        let mut state = lock(active);
        state.erase();
        let mut err = io::stderr().lock();
        let _ = err.write_all(bytes);
        let _ = err.flush();
        drop(err);
        state.draw();
    } else {
        let mut err = io::stderr().lock();
        let _ = err.write_all(bytes);
        let _ = err.flush();
    }
}

fn write_streams(stdout_bytes: &[u8], stderr_bytes: &[u8]) {
    if !stdout_bytes.is_empty() {
        let mut out = io::stdout().lock();
        let _ = out.write_all(stdout_bytes);
        if !stdout_bytes.ends_with(b"\n") {
            let _ = out.write_all(b"\n");
        }
        let _ = out.flush();
    }

    if !stderr_bytes.is_empty() {
        let mut err = io::stderr().lock();
        let _ = err.write_all(stderr_bytes);
        if !stderr_bytes.ends_with(b"\n") {
            let _ = err.write_all(b"\n");
        }
        let _ = err.flush();
    }
}

/// `tracing_subscriber::fmt::MakeWriter` that coordinates log output with any
/// active TUI progress bar.
#[derive(Clone, Copy, Default)]
pub(crate) struct LogWriter;

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for LogWriter {
    type Writer = LogBuffer;

    fn make_writer(&'a self) -> Self::Writer {
        LogBuffer(Vec::new())
    }
}

pub(crate) struct LogBuffer(Vec<u8>);

impl Write for LogBuffer {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Drop for LogBuffer {
    fn drop(&mut self) {
        if !self.0.is_empty() {
            write_stderr(&self.0);
        }
    }
}

struct ActiveTask {
    id: u64,
    label: String,
    detail: Option<String>,
    sub_progress: Option<(usize, usize)>,
    started: Instant,
}

#[derive(Clone)]
struct TaskRef {
    state: Arc<Mutex<State>>,
    id: u64,
}

/// A cloneable handle to the current thread's active TUI task, allowing helper
/// threads (such as subprocess output readers) to update the task's live step.
#[derive(Clone)]
pub(crate) struct TaskHandle(Option<TaskRef>);

impl TaskHandle {
    /// Capture the current thread's active task handle.
    pub(crate) fn current() -> Self {
        Self(CURRENT_TASK.with(|cell| cell.borrow().clone()))
    }

    /// Update this task's active step description in the live TUI.
    pub(crate) fn set_step(&self, step: impl Into<String>) {
        if let Some(task) = &self.0 {
            update_task_step(&task.state, task.id, Some(step.into()));
        }
    }
}

thread_local! {
    static CURRENT_TASK: RefCell<Option<TaskRef>> = const { RefCell::new(None) };
}

/// Update the current repo's active step description in the live TUI.
///
/// No-op when the TUI is disabled or called outside of a tracked task.
pub(crate) fn set_step(step: impl Into<String>) {
    let task = CURRENT_TASK.with(|cell| cell.borrow().clone());
    if let Some(task) = task {
        update_task_step(&task.state, task.id, Some(step.into()));
    }
}

/// Update the current repo's incremental sub-progress `(done, total)` in the
/// live TUI (for example, crate `2/5` or toolchain `3/6`).
pub(crate) fn set_sub_progress(done: usize, total: usize) {
    let task = CURRENT_TASK.with(|cell| cell.borrow().clone());
    if let Some(task) = task {
        update_task_progress(&task.state, task.id, Some((done, total)));
    }
}

/// Clear the current repo's incremental sub-progress indicator.
pub(crate) fn clear_sub_progress() {
    let task = CURRENT_TASK.with(|cell| cell.borrow().clone());
    if let Some(task) = task {
        update_task_progress(&task.state, task.id, None);
    }
}

fn update_task_step(state_arc: &Arc<Mutex<State>>, id: u64, detail: Option<String>) {
    let _guard = lock(output_lock());
    let mut state = lock(state_arc);
    if let Some(task) = state.active.iter_mut().find(|t| t.id == id) {
        task.detail = detail;
    }
    state.draw();
}

fn update_task_progress(
    state_arc: &Arc<Mutex<State>>,
    id: u64,
    sub_progress: Option<(usize, usize)>,
) {
    let _guard = lock(output_lock());
    let mut state = lock(state_arc);
    if let Some(task) = state.active.iter_mut().find(|t| t.id == id) {
        task.sub_progress = sub_progress;
    }
    state.draw();
}

struct State {
    label: String,
    total: usize,
    completed: usize,
    failed: usize,
    started: Instant,
    tick: usize,
    active: VecDeque<ActiveTask>,
    drawn_lines: usize,
    colored: bool,
    stopped: bool,
    suspended: bool,
}

impl State {
    fn new(label: String, total: usize, colored: bool) -> Self {
        Self {
            label,
            total,
            completed: 0,
            failed: 0,
            started: Instant::now(),
            tick: 0,
            active: VecDeque::new(),
            drawn_lines: 0,
            colored,
            stopped: false,
            suspended: false,
        }
    }

    fn erase(&mut self) {
        if self.drawn_lines == 0 {
            return;
        }

        let mut err = io::stderr().lock();
        let _ = write!(err, "\x1b[{}A\r\x1b[J", self.drawn_lines);
        let _ = err.flush();
        self.drawn_lines = 0;
    }

    fn draw(&mut self) {
        if self.stopped || self.suspended {
            return;
        }

        let (cols, rows) = terminal_dimensions();
        let max_width = (cols as usize).saturating_sub(1).max(20);
        let max_tasks = MAX_ACTIVE_LINES.min((rows as usize).saturating_sub(3));

        let lines = self.render_lines(max_width, max_tasks);

        let mut out = String::new();

        if self.drawn_lines > 0 {
            out.push_str(&format!("\x1b[{}A\r\x1b[J", self.drawn_lines));
        }

        for line in &lines {
            out.push_str(line);
            out.push('\n');
        }

        let mut err = io::stderr().lock();
        let _ = err.write_all(out.as_bytes());
        let _ = err.flush();
        self.drawn_lines = lines.len();
    }

    fn render_lines(&self, max_width: usize, max_tasks: usize) -> Vec<String> {
        let mut lines = Vec::new();
        let spinner = SPINNER[self.tick % SPINNER.len()];
        let elapsed = format_duration(self.started.elapsed());

        lines.push(self.render_header(spinner, &elapsed, max_width));

        if max_tasks == 0 || self.active.is_empty() {
            return lines;
        }

        let total_active = self.active.len();
        let overflow = total_active > max_tasks;
        let show_count = if overflow {
            max_tasks.saturating_sub(1)
        } else {
            total_active
        };

        for (idx, task) in self.active.iter().take(show_count).enumerate() {
            let is_last = !overflow && idx + 1 == show_count;
            let connector = if is_last { "└─" } else { "├─" };
            let task_elapsed = format_duration(task.started.elapsed());

            lines.push(self.render_task(task, connector, &task_elapsed, max_width));
        }

        if overflow {
            let remaining = total_active - show_count;
            let plain = format!("  └─ ... and {remaining} more");

            if self.colored && plain.chars().count() <= max_width {
                lines.push(format!("  \x1b[90m└─ ... and {remaining} more\x1b[0m"));
            } else {
                lines.push(truncate_str(&plain, max_width));
            }
        }

        lines
    }

    /// Render the header line.
    ///
    /// A run of a single step (as `kick install` in one project) never shows
    /// an advancing bar, so the bar and counter are only drawn when there is
    /// more than one step.
    fn render_header(&self, spinner: &str, elapsed: &str, max_width: usize) -> String {
        let label = &self.label;
        let failed = self.failed;
        let show_bar = self.total > 1;

        let (bar_filled, bar_empty) = if show_bar {
            let filled = (self.completed.min(self.total) * BAR_WIDTH)
                .checked_div(self.total)
                .unwrap_or(BAR_WIDTH);
            let empty = BAR_WIDTH.saturating_sub(filled);
            ("━".repeat(filled), "━".repeat(empty))
        } else {
            (String::new(), String::new())
        };

        let mut plain = format!("{spinner} {label}");

        if show_bar {
            plain.push_str(&format!(
                "  {bar_filled}{bar_empty}  {}/{}",
                self.completed, self.total
            ));
        }

        if failed > 0 {
            let sep = if show_bar { " " } else { "  " };
            plain.push_str(&format!("{sep}({failed} failed)"));
        }

        plain.push_str(&format!("  ({elapsed})"));

        if !self.colored || plain.chars().count() > max_width {
            return truncate_str(&plain, max_width);
        }

        let mut out = format!("\x1b[1;36m{spinner}\x1b[0m \x1b[1m{label}\x1b[0m");

        if show_bar {
            out.push_str(&format!(
                "  \x1b[32m{bar_filled}\x1b[90m{bar_empty}\x1b[0m  \x1b[1;32m{}\x1b[0m/\x1b[1m{}\x1b[0m",
                self.completed, self.total
            ));
        }

        if failed > 0 {
            let sep = if show_bar { " " } else { "  " };
            out.push_str(&format!("{sep}\x1b[1;31m({failed} failed)\x1b[0m"));
        }

        out.push_str(&format!("  \x1b[90m({elapsed})\x1b[0m"));
        out
    }

    /// Render one active task line.
    ///
    /// A task for the current directory (labelled `.` or nothing) carries no
    /// useful label, so its detail is shown directly after the connector.
    fn render_task(
        &self,
        task: &ActiveTask,
        connector: &str,
        elapsed: &str,
        max_width: usize,
    ) -> String {
        let label = task_label(&task.label);
        let detail = task.detail.as_deref();

        let mut plain = format!("  {connector}");

        if let Some(label) = label {
            plain.push_str(&format!(" {label}"));
        }

        if let Some(detail) = detail {
            if label.is_some() {
                plain.push_str(" ·");
            }

            plain.push_str(&format!(" {detail}"));
        }

        if let Some((done, total)) = task.sub_progress {
            plain.push_str(&format!(" [{done}/{total}]"));
        }

        plain.push_str(&format!(" ({elapsed})"));

        if !self.colored || plain.chars().count() > max_width {
            return truncate_str(&plain, max_width);
        }

        let mut out = format!("  \x1b[90m{connector}\x1b[0m");

        if let Some(label) = label {
            out.push_str(&format!(" \x1b[36m{label}\x1b[0m"));
        }

        if let Some(detail) = detail {
            if label.is_some() {
                out.push_str(" \x1b[90m·\x1b[0m");
            }

            out.push_str(&format!(" \x1b[33m{detail}\x1b[0m"));
        }

        if let Some((done, total)) = task.sub_progress {
            out.push_str(&format!(" \x1b[32m[{done}/{total}]\x1b[0m"));
        }

        out.push_str(&format!(" \x1b[90m({elapsed})\x1b[0m"));
        out
    }
}

/// The label to show for a task, or `None` for the current directory (`.`),
/// which says nothing in a live task line.
fn task_label(label: &str) -> Option<&str> {
    match label.trim() {
        "" | "." => None,
        label => Some(label),
    }
}

fn terminal_dimensions() -> (u16, u16) {
    line::Options::default()
        .auto_configure(line::StreamKind::Stderr)
        .terminal_dimensions
}

fn format_duration(d: Duration) -> String {
    let secs = d.as_secs_f32();
    if secs < 60.0 {
        format!("{secs:.1}s")
    } else {
        let total = d.as_secs();
        let mins = total / 60;
        let rem = total % 60;
        format!("{mins}m{rem:02}s")
    }
}

fn truncate_str(s: &str, max_chars: usize) -> String {
    let count = s.chars().count();
    if count <= max_chars {
        return s.to_owned();
    }

    if max_chars <= 1 {
        return "…".to_owned();
    }

    let mut out: String = s.chars().take(max_chars - 1).collect();
    out.push('…');
    out
}

struct LineState {
    label: String,
    total: usize,
    completed: usize,
    failed: usize,
    colored: bool,
}

impl LineState {
    fn new(label: String, total: usize, colored: bool) -> Self {
        Self {
            label,
            total,
            completed: 0,
            failed: 0,
            colored,
        }
    }

    fn complete(&mut self, raw_task_label: &str, ok: bool, elapsed: &str) -> String {
        self.completed += 1;
        if !ok {
            self.failed += 1;
        }
        self.render_completion(raw_task_label, ok, elapsed)
    }

    fn render_completion(&self, raw_task_label: &str, ok: bool, elapsed: &str) -> String {
        let icon = if ok { "✓" } else { "✗" };
        let show_count = self.total > 1;
        let label = &self.label;
        let target = task_label(raw_task_label);

        if !self.colored {
            let mut out = String::from(icon);

            if show_count {
                out.push_str(&format!(" [{}/{}]", self.completed, self.total));
            }

            out.push_str(&format!(" {label}"));

            if let Some(target) = target {
                out.push_str(&format!(" · {target}"));
            }

            out.push_str(&format!(" ({elapsed})"));
            return out;
        }

        let icon_color = if ok { "\x1b[1;32m" } else { "\x1b[1;31m" };
        let mut out = format!("{icon_color}{icon}\x1b[0m");

        if show_count {
            out.push_str(&format!(
                " \x1b[90m[\x1b[0m{icon_color}{}\x1b[0m/\x1b[1m{}\x1b[0m\x1b[90m]\x1b[0m",
                self.completed, self.total
            ));
        }

        out.push_str(&format!(" \x1b[1m{label}\x1b[0m"));

        if let Some(target) = target {
            out.push_str(&format!(" \x1b[90m·\x1b[0m \x1b[36m{target}\x1b[0m"));
        }

        out.push_str(&format!(" \x1b[90m({elapsed})\x1b[0m"));
        out
    }
}

/// Progress display for a batch of parallel or sequential tasks.
///
/// In live TUI mode, dropping `Progress` cleanly stops the background renderer
/// and clears the live progress region. In line mode (`--no-tui`, non-TTY,
/// etc.), each completed task prints a status line to stderr.
pub(crate) struct Progress {
    inner: ProgressKind,
}

enum ProgressKind {
    None,
    Live(LiveProgress),
    Lines(Arc<Mutex<LineState>>),
}

struct LiveProgress {
    state: Arc<Mutex<State>>,
    stop: Arc<AtomicBool>,
    next_id: AtomicU64,
    ticker: Option<JoinHandle<()>>,
}

impl Progress {
    /// Start a new progress display if enabled and `total > 0`.
    pub(crate) fn new(label: impl Into<String>, total: usize) -> Self {
        if total == 0 {
            return Self {
                inner: ProgressKind::None,
            };
        }

        match progress_mode() {
            ProgressMode::Off => Self {
                inner: ProgressKind::None,
            },
            ProgressMode::Lines => Self {
                inner: ProgressKind::Lines(Arc::new(Mutex::new(LineState::new(
                    label.into(),
                    total,
                    is_stderr_colored(),
                )))),
            },
            ProgressMode::Live => Self::new_live(label.into(), total),
        }
    }

    fn new_live(label: String, total: usize) -> Self {
        let state = Arc::new(Mutex::new(State::new(label, total, is_colored())));
        let stop = Arc::new(AtomicBool::new(false));

        {
            let mut active = lock(output_lock());
            if active.is_some() {
                // Another progress bar is already active; avoid nesting two live regions.
                return Self {
                    inner: ProgressKind::None,
                };
            }
            *active = Some(state.clone());
            lock(&state).draw();
        }

        let ticker_state = state.clone();
        let ticker_stop = stop.clone();

        let ticker = thread::spawn(move || {
            while !ticker_stop.load(Ordering::Relaxed) {
                thread::sleep(TICK_INTERVAL);
                if ticker_stop.load(Ordering::Relaxed) {
                    break;
                }

                let guard = lock(output_lock());
                if guard.is_none() {
                    break;
                }
                let mut state = lock(&ticker_state);
                if state.stopped {
                    break;
                }
                state.tick = state.tick.wrapping_add(1);
                state.draw();
            }
        });

        Self {
            inner: ProgressKind::Live(LiveProgress {
                state,
                stop,
                next_id: AtomicU64::new(1),
                ticker: Some(ticker),
            }),
        }
    }

    /// Record that a task with `label` has started.
    pub(crate) fn start_task(&self, label: impl Into<String>) -> TaskGuard {
        match &self.inner {
            ProgressKind::None => TaskGuard {
                kind: TaskGuardKind::None,
                finished: true,
            },
            ProgressKind::Lines(state) => TaskGuard {
                kind: TaskGuardKind::Lines {
                    state: state.clone(),
                    label: label.into(),
                    started: Instant::now(),
                },
                finished: false,
            },
            ProgressKind::Live(live) => {
                let id = live.next_id.fetch_add(1, Ordering::Relaxed);
                let task = ActiveTask {
                    id,
                    label: label.into(),
                    detail: None,
                    sub_progress: None,
                    started: Instant::now(),
                };

                {
                    let _guard = lock(output_lock());
                    let mut state = lock(&live.state);
                    state.active.push_back(task);
                    state.draw();
                }

                TaskGuard {
                    kind: TaskGuardKind::Live {
                        state: live.state.clone(),
                        id,
                    },
                    finished: false,
                }
            }
        }
    }

    /// Temporarily clear the live TUI region, run `f`, and redraw the live TUI
    /// region below any output produced by `f`.
    pub(crate) fn suspend<F, R>(&self, f: F) -> R
    where
        F: FnOnce() -> R,
    {
        match &self.inner {
            ProgressKind::None => f(),
            ProgressKind::Lines(_) => {
                let result = f();
                let _ = io::stdout().flush();
                let _ = io::stderr().flush();
                result
            }
            ProgressKind::Live(live) => {
                {
                    let _guard = lock(output_lock());
                    let mut state = lock(&live.state);
                    state.erase();
                    state.suspended = true;
                }

                let result = f();
                let _ = io::stdout().flush();
                let _ = io::stderr().flush();

                {
                    let _guard = lock(output_lock());
                    let mut state = lock(&live.state);
                    state.suspended = false;
                    state.draw();
                }

                result
            }
        }
    }

    /// Stop the live progress display and clear its region from stderr.
    pub(crate) fn finish(mut self) {
        self.stop();
    }

    fn stop(&mut self) {
        let ProgressKind::Live(mut live) = std::mem::replace(&mut self.inner, ProgressKind::None)
        else {
            return;
        };

        live.stop.store(true, Ordering::Relaxed);

        {
            let mut active = lock(output_lock());
            let mut state = lock(&live.state);
            state.stopped = true;
            state.erase();
            *active = None;
        }

        if let Some(handle) = live.ticker.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for Progress {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Guard representing an active task in a [`Progress`] display.
pub(crate) struct TaskGuard {
    kind: TaskGuardKind,
    finished: bool,
}

enum TaskGuardKind {
    None,
    Live {
        state: Arc<Mutex<State>>,
        id: u64,
    },
    Lines {
        state: Arc<Mutex<LineState>>,
        label: String,
        started: Instant,
    },
}

/// Scope guard restoring the previous thread-local active task on drop.
pub(crate) struct CurrentTaskGuard {
    previous: Option<TaskRef>,
}

impl Drop for CurrentTaskGuard {
    fn drop(&mut self) {
        CURRENT_TASK.with(|cell| {
            *cell.borrow_mut() = self.previous.take();
        });
    }
}

impl TaskGuard {
    /// Bind this task as the current thread's active task so nested code can
    /// report incremental progress via [`set_step`] and [`set_sub_progress`].
    pub(crate) fn enter(&self) -> CurrentTaskGuard {
        let next = match &self.kind {
            TaskGuardKind::Live { state, id } => Some(TaskRef {
                state: state.clone(),
                id: *id,
            }),
            TaskGuardKind::None | TaskGuardKind::Lines { .. } => None,
        };
        let previous = CURRENT_TASK.with(|cell| std::mem::replace(&mut *cell.borrow_mut(), next));
        CurrentTaskGuard { previous }
    }

    /// Mark the task as completed successfully.
    pub(crate) fn finish_ok(mut self) {
        self.complete(true);
    }

    /// Mark the task as failed.
    pub(crate) fn finish_err(mut self) {
        self.complete(false);
    }

    fn complete(&mut self, ok: bool) {
        if self.finished {
            return;
        }
        self.finished = true;

        match std::mem::replace(&mut self.kind, TaskGuardKind::None) {
            TaskGuardKind::None => {}
            TaskGuardKind::Live { state, id } => {
                let _guard = lock(output_lock());
                let mut state = lock(&state);
                state.active.retain(|t| t.id != id);
                state.completed += 1;
                if !ok {
                    state.failed += 1;
                }
                state.draw();
            }
            TaskGuardKind::Lines {
                state,
                label,
                started,
            } => {
                let elapsed = format_duration(started.elapsed());
                let guard = lock(output_lock());
                let line = lock(&state).complete(&label, ok, &elapsed);

                if let Some(active) = guard.as_ref() {
                    let mut active_state = lock(active);
                    active_state.erase();
                    write_stderr_line(&line);
                    active_state.draw();
                } else {
                    write_stderr_line(&line);
                }
            }
        }
    }
}

fn write_stderr_line(line: &str) {
    let mut err = io::stderr().lock();
    let _ = writeln!(err, "{line}");
    let _ = err.flush();
}

impl Drop for TaskGuard {
    fn drop(&mut self) {
        if !self.finished {
            self.finished = true;
            if let TaskGuardKind::Live { state, id } =
                std::mem::replace(&mut self.kind, TaskGuardKind::None)
            {
                let _guard = lock(output_lock());
                let mut state = lock(&state);
                state.active.retain(|t| t.id != id);
                state.draw();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::{
        ActiveTask, LineState, ProgressMode, State, format_duration, is_env_truthy, select_mode,
        task_label, truncate_str,
    };

    fn task(id: u64, label: &str, detail: Option<&str>, sub: Option<(usize, usize)>) -> ActiveTask {
        ActiveTask {
            id,
            label: label.to_owned(),
            detail: detail.map(str::to_owned),
            sub_progress: sub,
            started: Instant::now(),
        }
    }

    #[test]
    fn env_truthy_parsing() {
        assert!(!is_env_truthy(""));
        assert!(!is_env_truthy("   "));
        assert!(!is_env_truthy("0"));
        assert!(!is_env_truthy("false"));
        assert!(!is_env_truthy("FALSE"));
        assert!(is_env_truthy("1"));
        assert!(is_env_truthy("true"));
        assert!(is_env_truthy("yes"));
    }

    #[test]
    fn truncate_handles_unicode_and_bounds() {
        assert_eq!(truncate_str("hello", 10), "hello");
        assert_eq!(truncate_str("hello", 5), "hello");
        assert_eq!(truncate_str("hello world", 5), "hell…");
        assert_eq!(truncate_str("hello", 1), "…");
    }

    #[test]
    fn duration_formatting() {
        assert_eq!(format_duration(Duration::from_millis(250)), "0.2s");
        assert_eq!(format_duration(Duration::from_secs(65)), "1m05s");
    }

    #[test]
    fn render_lines_shows_header_and_overflow() {
        let mut state = State::new(String::from("Checking @outdated"), 10, false);
        state.completed = 4;
        state.failed = 1;

        for i in 0..5 {
            state.active.push_back(ActiveTask {
                id: i,
                label: format!("repos/r{i}"),
                detail: (i == 0).then(|| String::from("checking Cargo.toml")),
                sub_progress: (i == 1).then_some((2, 5)),
                started: Instant::now(),
            });
        }

        let lines = state.render_lines(100, 3);
        // 1 header + 2 active + 1 overflow line = 4 lines
        assert_eq!(lines.len(), 4);
        assert!(lines[0].contains("Checking @outdated"));
        assert!(lines[0].contains("4/10 (1 failed)"));
        assert!(lines[1].contains("├─ repos/r0 · checking Cargo.toml"));
        assert!(lines[2].contains("├─ repos/r1 [2/5]"));
        assert!(lines[3].contains("└─ ... and 3 more"));
    }

    #[test]
    fn render_lines_multi_step_keeps_bar() {
        for colored in [false, true] {
            let mut state = State::new(String::from("install"), 3, colored);
            state.completed = 1;
            let lines = state.render_lines(200, 8);
            assert_eq!(lines.len(), 1);
            assert!(lines[0].contains("━"), "{colored}: {}", lines[0]);
        }

        let mut state = State::new(String::from("install"), 3, false);
        state.completed = 1;
        let lines = state.render_lines(200, 8);
        assert!(lines[0].contains("  1/3  ("), "{}", lines[0]);
    }

    #[test]
    fn render_lines_single_step_has_no_bar() {
        for colored in [false, true] {
            let mut state = State::new(String::from("install"), 1, colored);
            let lines = state.render_lines(200, 8);
            assert_eq!(lines.len(), 1);
            assert!(lines[0].contains("install"));
            assert!(!lines[0].contains("━"), "{colored}: {}", lines[0]);
            assert!(!lines[0].contains("0/1"), "{colored}: {}", lines[0]);
            assert!(lines[0].contains("s)"), "{colored}: {}", lines[0]);

            state.failed = 1;
            let lines = state.render_lines(200, 8);
            assert!(lines[0].contains("(1 failed)"), "{colored}: {}", lines[0]);
            assert!(!lines[0].contains("━"), "{colored}: {}", lines[0]);
        }

        let state = State::new(String::from("install"), 1, false);
        let lines = state.render_lines(200, 8);
        assert!(lines[0].starts_with("⠋ install  ("), "{}", lines[0]);
    }

    #[test]
    fn task_label_skips_current_directory() {
        assert_eq!(task_label("."), None);
        assert_eq!(task_label(""), None);
        assert_eq!(task_label("repos/a"), Some("repos/a"));
    }

    #[test]
    fn render_lines_current_directory_task() {
        for colored in [false, true] {
            let mut state = State::new(String::from("install"), 1, colored);
            state
                .active
                .push_back(task(1, ".", Some("built kanban"), None));
            state.active.push_back(task(2, ".", None, Some((2, 5))));
            state.active.push_back(task(3, ".", None, None));

            let lines = state.render_lines(200, 8);
            assert_eq!(lines.len(), 4);

            for line in &lines[1..] {
                assert!(!line.contains(" . "), "{colored}: {line}");
                assert!(!line.contains('·'), "{colored}: {line}");
            }

            assert!(lines[1].contains("built kanban"), "{colored}: {}", lines[1]);
            assert!(lines[2].contains("[2/5]"), "{colored}: {}", lines[2]);
        }

        let mut state = State::new(String::from("install"), 1, false);
        state
            .active
            .push_back(task(1, ".", Some("built kanban"), None));
        state.active.push_back(task(2, ".", None, None));
        let lines = state.render_lines(200, 8);
        assert!(lines[1].starts_with("  ├─ built kanban ("), "{}", lines[1]);
        assert!(lines[2].starts_with("  └─ ("), "{}", lines[2]);
    }

    #[test]
    fn render_lines_colored_named_task_keeps_separator() {
        let mut state = State::new(String::from("install"), 2, true);
        state
            .active
            .push_back(task(1, "repos/a", Some("building"), Some((1, 2))));
        let lines = state.render_lines(200, 8);
        assert!(lines[1].contains("repos/a"), "{}", lines[1]);
        assert!(lines[1].contains('·'), "{}", lines[1]);
        assert!(lines[1].contains("building"), "{}", lines[1]);
        assert!(lines[1].contains("[1/2]"), "{}", lines[1]);
    }

    #[test]
    fn select_mode_falls_back_to_lines_when_tui_disabled() {
        assert_eq!(select_mode(false, false, false, true), ProgressMode::Live);
        assert_eq!(select_mode(true, false, false, true), ProgressMode::Lines);
        assert_eq!(select_mode(false, true, false, true), ProgressMode::Lines);
        assert_eq!(select_mode(false, false, true, true), ProgressMode::Lines);
        assert_eq!(select_mode(false, false, false, false), ProgressMode::Lines);
    }

    #[test]
    fn line_completion_multi_step_plain() {
        let mut state = LineState::new(String::from("check"), 3, false);

        assert_eq!(
            state.complete("repos/a", true, "0.1s"),
            "✓ [1/3] check · repos/a (0.1s)"
        );
        assert_eq!(
            state.complete("repos/b", false, "0.4s"),
            "✗ [2/3] check · repos/b (0.4s)"
        );
        assert_eq!(state.complete(".", true, "0.2s"), "✓ [3/3] check (0.2s)");
        assert_eq!(state.completed, 3);
        assert_eq!(state.failed, 1);
    }

    #[test]
    fn line_completion_single_step_omits_counter() {
        let mut plain = LineState::new(String::from("install"), 1, false);
        assert_eq!(plain.complete(".", true, "1.2s"), "✓ install (1.2s)");

        let mut named = LineState::new(String::from("install"), 1, false);
        assert_eq!(
            named.complete("repos/a", false, "0.5s"),
            "✗ install · repos/a (0.5s)"
        );
    }

    #[test]
    fn line_completion_colored_uses_ansi_and_preserves_text() {
        let mut state = LineState::new(String::from("check"), 2, true);

        let ok = state.complete("repos/a", true, "0.1s");
        assert!(ok.contains("\x1b[1;32m✓\x1b[0m"), "{ok}");
        assert!(ok.contains("\x1b[1;32m1\x1b[0m/\x1b[1m2\x1b[0m"), "{ok}");
        assert!(ok.contains("\x1b[1mcheck\x1b[0m"), "{ok}");
        assert!(ok.contains("\x1b[36mrepos/a\x1b[0m"), "{ok}");
        assert!(ok.contains("\x1b[90m(0.1s)\x1b[0m"), "{ok}");

        let err = state.complete("repos/b", false, "0.3s");
        assert!(err.contains("\x1b[1;31m✗\x1b[0m"), "{err}");
        assert!(err.contains("\x1b[1;31m2\x1b[0m/\x1b[1m2\x1b[0m"), "{err}");
        assert!(err.contains("\x1b[36mrepos/b\x1b[0m"), "{err}");

        let mut single = LineState::new(String::from("install"), 1, true);
        let single_line = single.complete(".", true, "2.0s");
        assert!(single_line.contains("\x1b[1;32m✓\x1b[0m"), "{single_line}");
        assert!(
            single_line.contains("\x1b[1minstall\x1b[0m"),
            "{single_line}"
        );
        assert!(!single_line.contains("1/1"), "{single_line}");
        assert!(!single_line.contains(']'), "{single_line}");
        assert!(!single_line.contains('·'), "{single_line}");
    }
}
