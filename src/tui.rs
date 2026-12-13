//! How commands show what they are doing.
//!
//! A command over repos has a *task* for each of them. A task is made up of
//! *steps*, run with [`timed_step`] or [`timed_step_async`], and a step run
//! inside of another is a *part* of it. While it runs, a task or step can say
//! what it is on right now with [`set_step`], and how far it has come with
//! [`set_sub_progress`] or [`set_byte_progress`]. A step which is over leaves a
//! line with its time, and with what came out of it if that was set with
//! [`set_result`].
//!
//! ```text
//! ✓   0.4s repos/a reading manifests
//! ✗   3.2s repos/b cargo upgrade · exit code 101
//! error: no such crate
//! ▸   1.2s repos/a cargo upgrade · updating index
//! ⠹   3.4s upgrade ──────────────────── 0/2 · 1 failed
//! ```
//!
//! None of these take a handle. They apply to the innermost step running on the
//! current thread, or the task if there is none, and do nothing outside of a
//! task. [`WithRepos`] enters the task of each repo, for async bodies too. A
//! thread started by a step takes part in it if its body is wrapped with
//! [`inherit`]. Commands which are not run over repos use [`task_async`].
//!
//! Commands are shown by [`Command`] itself with `--verbose`, and what one
//! printed is shown if it fails through [`command_failed`].
//!
//! When stdout or stderr is not a terminal, with `--no-tui`, `KICK_NO_TUI` or
//! `TERM=dumb`, only the lines which are left behind are printed.
//!
//! [`Command`]: crate::process::Command
//! [`WithRepos`]: crate::cli::WithRepos

use std::cell::RefCell;
use std::env;
use std::ffi::OsString;
use std::fmt;
use std::future::{self, Future};
use std::io::{self, IsTerminal, Write};
use std::marker::PhantomData;
use std::pin::pin;
use std::process::ExitStatus;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use termcolor::{Buffer, ColorChoice};

use self::display::{CommandEvent, Count, Node};
pub(crate) use self::line::format_bytes;
use self::screen::{Lines, Mode, Screen, Settings};

mod display;
mod line;
mod screen;
#[cfg(test)]
mod tests;

#[cfg(test)]
pub(crate) use self::tests::{capture, capture_live, on_terminal};
#[cfg(all(test, unix))]
pub(crate) use self::tests::{capture_async, capture_live_async};

/// How often what is running is drawn anew.
const TICK_INTERVAL: Duration = Duration::from_millis(80);

static SCREEN: LazyLock<Arc<Screen>> = LazyLock::new(|| {
    Screen::new(
        Settings {
            mode: Mode::Off,
            colored: false,
            stdout_colored: false,
            stdout_is_terminal: false,
            verbose: 0,
            size: None,
            now: None,
        },
        io::stderr(),
        io::stdout(),
    )
});

/// The screen used by the current thread.
fn screen() -> Arc<Screen> {
    #[cfg(test)]
    if let Some(captured) = self::tests::captured() {
        return captured.screen;
    }

    current().map_or_else(|| SCREEN.clone(), |node| node.screen)
}

/// How colors are chosen for output streams.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
enum ColorMode {
    /// Emit colors only when the output stream is a terminal.
    Auto = 0,
    /// Always emit colors, even when not writing to a terminal.
    Always = 1,
    /// Never emit colors.
    Never = 2,
}

impl ColorMode {
    fn from_u8(value: u8) -> Self {
        match value {
            1 => Self::Always,
            2 => Self::Never,
            _ => Self::Auto,
        }
    }

    fn should_color(self, is_terminal: bool) -> bool {
        match self {
            Self::Auto => is_terminal,
            Self::Always => true,
            Self::Never => false,
        }
    }
}

/// How colors are chosen, configured from environment variables.
static COLOR_MODE: AtomicU8 = AtomicU8::new(ColorMode::Auto as u8);

fn color_mode() -> ColorMode {
    ColorMode::from_u8(COLOR_MODE.load(Ordering::Relaxed))
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

/// Configure how colors are chosen from environment variables. Call this before
/// anything is written, help for the arguments included.
pub(crate) fn configure_colors() {
    let mode = env_color_mode(|name| env::var_os(name));
    COLOR_MODE.store(mode as u8, Ordering::Relaxed);
}

/// Configure how progress is shown from CLI options, environment variables and
/// what stdout and stderr are.
pub(crate) fn configure(no_tui: bool, verbose: u8) {
    let env_disabled = env::var("KICK_NO_TUI").is_ok_and(|v| is_env_truthy(&v));
    let dumb_term = env::var("TERM").is_ok_and(|v| v.eq_ignore_ascii_case("dumb"));
    let is_tty = io::stderr().is_terminal() && io::stdout().is_terminal();
    SCREEN.configure(Settings {
        mode: select_mode(no_tui, env_disabled, dumb_term, is_tty),
        colored: is_stderr_colored(),
        stdout_colored: is_stdout_colored(),
        stdout_is_terminal: io::stdout().is_terminal(),
        verbose,
        size: None,
        now: None,
    });
}

/// Write the lines which tasks, steps and commands leave behind to stdout rather
/// than stderr, for a command whose output they are part of. Call this before
/// making any [`Progress`].
///
/// What is running is still drawn on stderr, and logs still go there. However
/// much a command prints is written, and if stdout is not a terminal each of its
/// lines is left exactly as it is.
pub(crate) fn lines_to_stdout() {
    screen().lines_to_stdout();
}

fn select_mode(no_tui: bool, env_disabled: bool, dumb_term: bool, is_tty: bool) -> Mode {
    if !no_tui && !env_disabled && !dumb_term && is_tty {
        Mode::Live
    } else {
        Mode::Lines
    }
}

fn env_color_mode(env: impl Fn(&str) -> Option<OsString>) -> ColorMode {
    let string = |name| env(name).and_then(|v| v.into_string().ok());
    let is_truthy = |name| string(name).is_some_and(|v| is_env_truthy(&v));

    select_color_mode(
        string("KICK_COLOR").as_deref(),
        env("NO_COLOR").is_some_and(|v| !v.is_empty()),
        is_truthy("CLICOLOR_FORCE") || is_truthy("FORCE_COLOR"),
        string("TERM").is_some_and(|v| v.eq_ignore_ascii_case("dumb")),
    )
}

fn select_color_mode(
    kick_color: Option<&str>,
    no_color: bool,
    force_color: bool,
    dumb_term: bool,
) -> ColorMode {
    if let Some(value) = kick_color.map(str::trim).filter(|v| !v.is_empty()) {
        if value.eq_ignore_ascii_case("always")
            || value == "1"
            || value.eq_ignore_ascii_case("true")
            || value.eq_ignore_ascii_case("yes")
        {
            return ColorMode::Always;
        }

        if value.eq_ignore_ascii_case("never")
            || value == "0"
            || value.eq_ignore_ascii_case("false")
            || value.eq_ignore_ascii_case("no")
        {
            return ColorMode::Never;
        }

        if value.eq_ignore_ascii_case("auto") {
            return if dumb_term {
                ColorMode::Never
            } else {
                ColorMode::Auto
            };
        }
    }

    if no_color {
        return ColorMode::Never;
    }

    if force_color {
        return ColorMode::Always;
    }

    if dumb_term {
        return ColorMode::Never;
    }

    ColorMode::Auto
}

fn is_env_truthy(value: &str) -> bool {
    let trimmed = value.trim();
    !trimmed.is_empty() && trimmed != "0" && !trimmed.eq_ignore_ascii_case("false")
}

/// Whether what is running is drawn on the terminal.
pub(crate) fn is_enabled() -> bool {
    screen().mode() == Mode::Live
}

/// Whether anything is being drawn right now, in which case anything written
/// straight to the terminal interleaves with it.
pub(crate) fn is_active() -> bool {
    screen().is_active()
}

/// Whether the current thread takes part in a task.
pub(crate) fn in_task() -> bool {
    current().is_some()
}

/// Draw nothing while `f` runs, so that it can prompt and write straight to the
/// terminal.
pub(crate) fn suspend<T>(f: impl FnOnce() -> T) -> T {
    suspend_screen(&screen(), f)
}

fn suspend_screen<T>(screen: &Screen, f: impl FnOnce() -> T) -> T {
    struct Resume<'a>(&'a Screen);

    impl Drop for Resume<'_> {
        fn drop(&mut self) {
            _ = io::stdout().flush();
            _ = io::stderr().flush();
            self.0.resume();
        }
    }

    screen.suspend();
    let _resume = Resume(screen);
    f()
}

/// Whether to write colors to stderr.
pub(crate) fn is_stderr_colored() -> bool {
    color_mode().should_color(io::stderr().is_terminal())
}

/// Whether to write colors to stdout.
pub(crate) fn is_stdout_colored() -> bool {
    color_mode().should_color(io::stdout().is_terminal())
}

/// Color choice for a `termcolor::StandardStream` on stdout.
pub(crate) fn color_choice() -> ColorChoice {
    stream_color_choice(is_stdout_colored())
}

fn stream_color_choice(colored: bool) -> ColorChoice {
    // Never `ColorChoice::Auto`, which doesn't check for a terminal.
    if colored {
        ColorChoice::Always
    } else {
        ColorChoice::Never
    }
}

/// A buffer which is colored if stdout is.
pub(crate) fn stdout_buffer() -> Buffer {
    if is_stdout_colored() {
        Buffer::ansi()
    } else {
        Buffer::no_color()
    }
}

/// Write to stdout and stderr without interleaving with what is drawn, ending
/// both with a newline.
pub(crate) fn write_output(stdout: &[u8], stderr: &[u8]) {
    if !stdout.is_empty() || !stderr.is_empty() {
        screen().write(&end_line(stdout), &end_line(stderr));
    }
}

/// Write to stderr without interleaving with what is drawn.
pub(crate) fn write_stderr(bytes: &[u8]) {
    if !bytes.is_empty() {
        screen().write(&[], bytes);
    }
}

fn end_line(bytes: &[u8]) -> Vec<u8> {
    let mut bytes = bytes.to_owned();

    if !bytes.is_empty() && !bytes.ends_with(b"\n") {
        bytes.push(b'\n');
    }

    bytes
}

/// `tracing_subscriber::fmt::MakeWriter` which does not interleave with what is
/// drawn.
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
        write_stderr(&self.0);
    }
}

/// A task or step which is running.
#[derive(Clone)]
struct NodeRef {
    screen: Arc<Screen>,
    display: u64,
    node: u64,
}

impl NodeRef {
    fn update(&self, f: impl FnOnce(&mut Node)) {
        self.screen.update_node(self.display, self.node, f);
    }

    fn start_step(&self, name: &str) -> Option<NodeRef> {
        let now = self.screen.now();

        let node = self.screen.update(self.display, |display| {
            display.start_step(self.node, name, now)
        })?;

        Some(NodeRef {
            screen: self.screen.clone(),
            display: self.display,
            node,
        })
    }

    fn finish_step(&self, ok: bool, took: Option<Duration>) {
        let now = self.screen.now();

        self.screen.finish(self.display, |display, _| {
            display.finish_step(self.node, ok, took, now)
        });
    }

    fn remove(&self) {
        self.screen
            .update(self.display, |display| display.remove(self.node));
    }
}

thread_local! {
    static CURRENT: RefCell<Option<NodeRef>> = const { RefCell::new(None) };
}

fn current() -> Option<NodeRef> {
    CURRENT.with(|cell| cell.borrow().clone())
}

/// Restores what the current thread took part in before when dropped.
pub(crate) struct CurrentGuard {
    previous: Option<NodeRef>,
    /// This belongs to the thread it was made on.
    _not_send: PhantomData<*const ()>,
}

impl Drop for CurrentGuard {
    fn drop(&mut self) {
        CURRENT.with(|cell| *cell.borrow_mut() = self.previous.take());
    }
}

fn enter(node: Option<NodeRef>) -> CurrentGuard {
    let previous = CURRENT.with(|cell| cell.replace(node));

    CurrentGuard {
        previous,
        _not_send: PhantomData,
    }
}

/// Run a future with `node` as the current one whenever it is polled.
async fn enter_async<F>(node: Option<NodeRef>, future: F) -> F::Output
where
    F: Future,
{
    let mut future = pin!(future);

    future::poll_fn(move |cx| {
        let _current = enter(node.clone());
        future.as_mut().poll(cx)
    })
    .await
}

/// Make a closure take part in the current task and step, wherever it is run.
///
/// Threads don't by themselves, so this wraps what they run:
///
/// ```text
/// thread::scope(|scope| {
///     scope.spawn(tui::inherit(|| tui::timed_step("copying", copy)));
/// });
/// ```
///
/// The same goes for `tokio::task::spawn_blocking`.
pub(crate) fn inherit<T>(f: impl FnOnce() -> T) -> impl FnOnce() -> T {
    let node = current();
    #[cfg(test)]
    let captured = self::tests::captured();

    move || {
        let _current = enter(node);
        #[cfg(test)]
        let _captured = self::tests::enter_captured(captured);
        f()
    }
}

/// A step which is discarded unless it is finished.
struct StepGuard {
    node: Option<NodeRef>,
}

impl StepGuard {
    fn new(name: &str) -> Self {
        Self {
            node: current().and_then(|node| node.start_step(name)),
        }
    }

    fn current(&self) -> Option<NodeRef> {
        self.node.clone().or_else(current)
    }

    fn finish(mut self, ok: bool) {
        if let Some(node) = self.node.take() {
            node.finish_step(ok, None);
        }
    }
}

impl Drop for StepGuard {
    fn drop(&mut self) {
        if let Some(node) = self.node.take() {
            node.remove();
        }
    }
}

/// Run a step of the current task, or a part of the current step, which leaves
/// a line once it completes or fails.
///
/// Name it by what it does, such as `reading manifests` or `cargo build`. Steps
/// which complete in an instant leave no line unless they [`set_result`].
pub(crate) fn timed_step<T, E>(name: &str, f: impl FnOnce() -> Result<T, E>) -> Result<T, E> {
    let step = StepGuard::new(name);

    let result = {
        let _current = enter(step.current());
        f()
    };

    step.finish(result.is_ok());
    result
}

/// Like [`timed_step`], for a future.
pub(crate) async fn timed_step_async<T, E>(
    name: &str,
    f: impl Future<Output = Result<T, E>>,
) -> Result<T, E> {
    let step = StepGuard::new(name);
    let result = enter_async(step.current(), f).await;
    step.finish(result.is_ok());
    result
}

/// Leave a line which says that a step or part is not run and why, such as
/// `incompatible with distro`.
///
/// A task which has only skipped steps is told as skipped too, unless it
/// [`set_result`].
pub(crate) fn skip_step(name: &str, reason: impl fmt::Display) {
    if let Some(node) = current() {
        node.screen.finish(node.display, |display, _| {
            display.skip_step(node.node, name, &reason.to_string())
        });
    }
}

fn update(f: impl FnOnce(&mut Node)) {
    if let Some(node) = current() {
        node.update(f);
    }
}

/// Show what the current step is on right now, such as the file it is at. This
/// leaves nothing behind.
pub(crate) fn set_step(detail: impl Into<String>) {
    update(|node| node.detail = Some(detail.into()));
}

/// Show how many items of the current step are done.
pub(crate) fn set_sub_progress(done: usize, total: usize) {
    update(|node| node.count = Some(Count::Items(done as u64, total as u64)));
}

/// Show how many bytes of the current step are done, such as of a download.
///
/// This is cheap enough to call for every chunk, since no more than some of
/// them are drawn. See [`format_bytes`] to mention the total in a result.
pub(crate) fn set_byte_progress(done: u64, total: Option<u64>) {
    update(|node| node.count = Some(Count::Bytes(done, total)));
}

/// Stop showing how far the current step has come.
pub(crate) fn clear_sub_progress() {
    update(|node| node.count = None);
}

/// Say what came out of the current step in a few words, such as `3 files
/// changed`, which is added to the line it leaves behind.
pub(crate) fn set_result(result: impl Into<String>) {
    update(|node| node.result = Some(result.into()));
}

/// Use a compact completion header (`✓ 0.0s <repo> 1/3 · exit code 0`) for the
/// current task or step instead of repeating the command label with column padding.
pub(crate) fn set_completion(detail: Option<String>) {
    update(|node| node.set_completion(detail));
}

/// Show a command below the current task or step once it finishes, together
/// with whatever else it leaves behind.
pub(crate) fn attach_command(host: Option<&str>, command: impl Into<String>) {
    let command = command.into();
    update(|node| node.attach_command(host, command));
}

/// Show what a command printed on its own lines below the current task or step
/// once it finishes, together with its completion line so output from parallel
/// repos does not interleave.
pub(crate) fn attach_output(output: &[u8]) {
    if output.is_empty() {
        return;
    }

    match current() {
        Some(node) => node.update(|node| node.attach_output(output)),
        None => write_stderr(&end_line(output)),
    }
}

/// Show what a command printed below the current step once it ends, since the
/// command failed with `status`. Leave `output` empty if it was already shown.
///
/// [`Command::status_in_tui`] does this by itself.
///
/// [`Command::status_in_tui`]: crate::process::Command::status_in_tui
pub(crate) fn command_failed(status: impl fmt::Display, output: &[u8]) {
    match current() {
        Some(node) => node.update(|node| node.fail(status.to_string(), output)),
        None => write_stderr(&end_line(output)),
    }
}

/// Tell what to do about the current step if it fails, below what its command
/// printed.
pub(crate) fn set_hint(hint: impl Into<String>) {
    update(|node| node.hint = Some(hint.into()));
}

/// Print a standalone `Hint: <hint>` line to stderr (through the live TUI when
/// active) using distinct blue hint styling when stderr is colored.
pub(crate) fn show_hint(hint: &str) {
    let line = if is_stderr_colored() {
        format!("\x1b[1;34mHint:\x1b[0m {hint}")
    } else {
        format!("Hint: {hint}")
    };
    show_output(line.as_bytes());
}

/// Show something a command printed, which is worth it even if the command went
/// well, such as a warning.
pub(crate) fn show_output(output: &[u8]) {
    let output = output.strip_suffix(b"\n").unwrap_or(output);

    if output.is_empty() {
        return;
    }

    match current() {
        Some(node) => {
            let events = output
                .split(|&b| b == b'\n')
                .map(CommandEvent::Output)
                .collect::<Vec<_>>();

            node.screen
                .command(Some((node.display, node.node)), None, &events);
        }
        None => write_stderr(&end_line(output)),
    }
}

/// How a status is told, which unlike its `Display` is the same everywhere.
pub(crate) fn describe_status(status: ExitStatus) -> String {
    match status.code() {
        Some(code) => format!("exit code {code}"),
        None => status.to_string(),
    }
}

/// A command as it is shown with `--verbose`: when it starts, what it prints
/// and how it ends. Clones are of the same command.
///
/// [`Command`](crate::process::Command) does this by itself. Use
/// [`CommandLog::start`] for one which something else runs, such as on another
/// host.
#[derive(Clone, Default)]
pub(crate) struct CommandLog {
    /// Not set if the command isn't shown.
    inner: Option<Arc<CommandLogInner>>,
}

struct CommandLogInner {
    screen: Arc<Screen>,
    node: Option<(u64, u64)>,
    host: Option<String>,
    started: Instant,
    ended: AtomicBool,
}

impl CommandLogInner {
    fn show(&self, events: &[CommandEvent<'_>]) {
        self.screen.command(self.node, self.host.as_deref(), events);
    }
}

impl CommandLog {
    /// Show that a command starts, if `--verbose` is given `level` times. It is
    /// shown as it is, so it should be quoted and have any secrets redacted.
    ///
    /// What it prints goes to [`output`], and [`finish`] ends it.
    ///
    /// [`output`]: Self::output
    /// [`finish`]: Self::finish
    pub(crate) fn start(level: u8, host: Option<&str>, command: impl FnOnce() -> String) -> Self {
        let node = current();
        let screen = node
            .as_ref()
            .map_or_else(screen, |node| node.screen.clone());

        if screen.verbose() < level {
            return Self::default();
        }

        let inner = CommandLogInner {
            started: screen.now(),
            screen,
            node: node.as_ref().map(|node| (node.display, node.node)),
            host: host.map(str::to_owned),
            ended: AtomicBool::new(false),
        };

        inner.show(&[CommandEvent::Started(&command())]);

        Self {
            inner: Some(Arc::new(inner)),
        }
    }

    /// Whether the command is shown, in which case so is what it prints.
    pub(crate) fn is_shown(&self) -> bool {
        self.inner.is_some()
    }

    /// Where to write what the command prints, one for each stream so that
    /// their lines stay whole.
    pub(crate) fn output(&self) -> CommandOutput {
        CommandOutput {
            log: self.clone(),
            lines: Lines::new(),
        }
    }

    /// Show how the command ended.
    pub(crate) fn finish(&self, status: ExitStatus) {
        self.end(&describe_status(status), status.success());
    }

    /// Show how the command ended, by its exit code.
    pub(crate) fn finish_code(&self, code: i32) {
        self.end(&format!("exit code {code}"), code == 0);
    }

    /// Show that the command could not be started.
    pub(crate) fn not_started(&self, error: impl fmt::Display) {
        if let Some(inner) = &self.inner
            && !inner.ended.swap(true, Ordering::Relaxed)
        {
            inner.show(&[CommandEvent::NotStarted(&error.to_string())]);
        }
    }

    fn end(&self, status: &str, ok: bool) {
        if let Some(inner) = &self.inner
            && !inner.ended.swap(true, Ordering::Relaxed)
        {
            let took = inner.screen.now().saturating_duration_since(inner.started);
            inner.show(&[CommandEvent::Ended(status, ok, took)]);
        }
    }
}

/// Shows what is written to it as printed by a command, see
/// [`CommandLog::output`].
pub(crate) struct CommandOutput {
    log: CommandLog,
    lines: Lines,
}

impl Write for CommandOutput {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if let Some(log) = &self.log.inner {
            self.lines.push(bytes, |events| log.show(events));
        }

        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Drop for CommandOutput {
    fn drop(&mut self) {
        if let Some(log) = &self.log.inner {
            self.lines.finish(|events| log.show(events));
        }
    }
}

/// A handle to what the current thread is on, for a reader of messages which
/// say that parts start and end. Anything else is better off with
/// [`timed_step`] and [`inherit`].
#[derive(Clone)]
pub(crate) struct TaskHandle {
    node: Option<NodeRef>,
    /// The part which is running, and its name.
    part: Arc<Mutex<Option<(String, NodeRef)>>>,
}

impl TaskHandle {
    pub(crate) fn current() -> Self {
        Self {
            node: current(),
            part: Arc::default(),
        }
    }

    fn update(&self, f: impl FnOnce(&mut Node)) {
        let part = lock(&self.part).as_ref().map(|(_, node)| node.clone());

        if let Some(node) = part.or_else(|| self.node.clone()) {
            node.update(f);
        }
    }

    /// Like [`set_step`], for the part which is running.
    pub(crate) fn set_step(&self, detail: impl Into<String>) {
        self.update(|node| node.detail = Some(detail.into()));
    }

    pub(crate) fn clear_step(&self) {
        self.update(|node| node.detail = None);
    }

    /// Start a part, which takes the place of any other.
    pub(crate) fn start_sub_step(&self, name: &str) {
        let next = self
            .node
            .as_ref()
            .and_then(|node| Some((name.to_owned(), node.start_step(name)?)));

        let previous = std::mem::replace(&mut *lock(&self.part), next);

        if let Some((_, node)) = previous {
            node.remove();
        }
    }

    /// End a part which took the given time, leaving a line.
    pub(crate) fn finish_sub_step(&self, name: &str, ok: bool, took: Duration) {
        let part = lock(&self.part).take_if(|(n, _)| n == name);

        let node = match part {
            Some((_, node)) => Some(node),
            None => self.node.as_ref().and_then(|node| node.start_step(name)),
        };

        if let Some(node) = node {
            node.finish_step(ok, Some(took));
        }
    }
}

/// Tasks which are part of the same command, shown until dropped.
pub(crate) struct Progress {
    open: Option<(Arc<Screen>, u64)>,
    ticker: Option<(Arc<AtomicBool>, JoinHandle<()>)>,
}

impl Progress {
    /// Start showing a command called `label`, which has `total` tasks.
    pub(crate) fn new(label: impl Into<String>, total: usize) -> Self {
        Self::with_screen(&screen(), label, total)
    }

    fn with_screen(screen: &Arc<Screen>, label: impl Into<String>, total: usize) -> Self {
        let mode = screen.mode();

        if total == 0 || mode == Mode::Off {
            return Self {
                open: None,
                ticker: None,
            };
        }

        let id = screen.open(label.into(), total);

        let ticker = screen.is_ticking().then(|| {
            let stop = Arc::new(AtomicBool::new(false));

            let handle = thread::spawn({
                let screen = screen.clone();
                let stop = stop.clone();

                move || {
                    while !stop.load(Ordering::Relaxed) {
                        thread::park_timeout(TICK_INTERVAL);
                        screen.tick();
                    }
                }
            });

            (stop, handle)
        });

        Self {
            open: Some((screen.clone(), id)),
            ticker,
        }
    }

    /// Line up what follows the names of the repos, even before all of them
    /// have been started.
    pub(crate) fn align<'a>(&self, repos: impl IntoIterator<Item = &'a str>) {
        if let Some((screen, id)) = &self.open {
            screen.update(*id, |display| {
                for repo in repos {
                    display.align(repo);
                }
            });
        }
    }

    /// Start a task for `repo`, which is named unless it is `.` and the only
    /// one.
    pub(crate) fn start_task(&self, repo: impl AsRef<str>) -> TaskGuard {
        let node = self.open.as_ref().and_then(|(screen, display)| {
            let now = screen.now();

            let node = screen.update(*display, |display| display.start_task(repo.as_ref(), now))?;

            Some(NodeRef {
                screen: screen.clone(),
                display: *display,
                node,
            })
        });

        TaskGuard { node }
    }

    /// Draw nothing while `f` runs, so that it can write straight to the
    /// terminal.
    pub(crate) fn suspend<T>(&self, f: impl FnOnce() -> T) -> T {
        match &self.open {
            Some((screen, _)) => suspend_screen(screen, f),
            None => f(),
        }
    }

    /// Stop showing the command.
    pub(crate) fn finish(self) {}
}

impl Drop for Progress {
    fn drop(&mut self) {
        if let Some((stop, handle)) = self.ticker.take() {
            stop.store(true, Ordering::Relaxed);
            handle.thread().unpark();
            _ = handle.join();
        }

        if let Some((screen, id)) = self.open.take() {
            screen.close(id);
        }
    }
}

/// A task which is running, discarded unless it is finished.
pub(crate) struct TaskGuard {
    node: Option<NodeRef>,
}

impl TaskGuard {
    /// What the current thread does is part of this task until the guard is
    /// dropped. Use [`TaskGuard::scope`] in async code.
    pub(crate) fn enter(&self) -> CurrentGuard {
        enter(self.node.clone().or_else(current))
    }

    /// Make a future part of this task.
    pub(crate) async fn scope<F>(&self, future: F) -> F::Output
    where
        F: Future,
    {
        enter_async(self.node.clone().or_else(current), future).await
    }

    pub(crate) fn finish_ok(self) {
        self.finish(true);
    }

    pub(crate) fn finish_err(self) {
        self.finish(false);
    }

    fn finish(mut self, ok: bool) {
        if let Some(node) = self.node.take() {
            let now = node.screen.now();

            node.screen.finish(node.display, |display, mode| {
                display.finish_task(node.node, ok, mode == Mode::Lines, now)
            });
        }
    }
}

impl Drop for TaskGuard {
    fn drop(&mut self) {
        if let Some(node) = self.node.take() {
            node.remove();
        }
    }
}

/// Like [`task_async`], for a closure.
#[cfg(test)]
pub(crate) fn task<T, E>(label: &str, f: impl FnOnce() -> Result<T, E>) -> Result<T, E> {
    if in_task() {
        return timed_step(label, f);
    }

    let progress = Progress::new(label, 1);
    let task = progress.start_task(".");

    let result = {
        let _current = task.enter();
        f()
    };

    task.finish(result.is_ok());
    result
}

/// Run something which isn't over repos as the only task of `label`, such as
/// `self-update`. Inside of a task this is a step of it instead.
pub(crate) async fn task_async<T, E>(
    label: &str,
    f: impl Future<Output = Result<T, E>>,
) -> Result<T, E> {
    if in_task() {
        return timed_step_async(label, f).await;
    }

    let progress = Progress::new(label, 1);
    let task = progress.start_task(".");
    let result = task.scope(f).await;
    task.finish(result.is_ok());
    result
}
