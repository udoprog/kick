//! How commands show what they are doing.
//!
//! Transitional: a bridge from kick's implicit current task onto the explicit
//! [`fanfare::Scope`] handles, until each command is given a `&Scope`.
//!
//! A command over repos has a *task* for each of them. A task is made up of
//! *steps*, run with [`timed_step`] or [`timed_step_async`], and a step run
//! inside of another is a *part* of it. While it runs, a task or step can say
//! what it is on right now with [`set_step`], and how far it has come with
//! [`set_sub_progress`] or [`set_byte_progress`]. What came out of a step is
//! told with [`set_result`].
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
//! [`Command`]: crate::process::Command
//! [`WithRepos`]: crate::cli::WithRepos

// NB: What is left of the bridge goes unused as commands take a `&Scope`.
#![allow(dead_code)]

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
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use fanfare::{AnyError, Group, Interactive, Scope, Step, Task};
use termcolor::{Buffer, ColorChoice};

#[cfg(test)]
mod tests;

#[cfg(all(test, unix))]
pub(crate) use self::tests::capture_async;
#[cfg(test)]
pub(crate) use self::tests::{Shown, capture, capture_live};

/// The scope of the application, for what is outside of any task.
static ROOT: Mutex<Option<Scope>> = Mutex::new(None);

/// How many times `--verbose` was given.
static VERBOSE: AtomicU8 = AtomicU8::new(0);

/// Whether what is running is drawn on the terminal.
static LIVE: AtomicBool = AtomicBool::new(false);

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

/// Configure how much is shown from CLI options and the environment, and give
/// the flags which tell fanfare the same.
pub(crate) fn configure(no_tui: bool, verbose: u8, debug: bool, trace: bool) -> fanfare::Flags {
    let plain = no_tui || env::var("KICK_NO_TUI").is_ok_and(|v| is_env_truthy(&v));

    let is_plain_env = env::var("KICK_PLAIN").is_ok_and(|v| is_env_truthy(&v));
    let dumb_term = env::var("TERM").is_ok_and(|v| v.eq_ignore_ascii_case("dumb"));
    let live = !plain && !is_plain_env && !dumb_term && io::stderr().is_terminal();

    VERBOSE.store(verbose, Ordering::Relaxed);
    LIVE.store(live, Ordering::Relaxed);

    let mut flags = fanfare::Flags::default();
    flags.plain = plain;
    flags.verbose = verbose > 0;
    flags.debug = debug;
    flags.trace = trace;
    flags
}

/// Run `future` as the body of the application whose scope is `scope`.
pub(crate) async fn run_app<F>(scope: Scope, future: F) -> F::Output
where
    F: Future,
{
    *lock(&ROOT) = Some(scope.clone());

    let current = Current {
        root: Some(scope),
        ..Current::default()
    };

    enter_async(current, future).await
}

/// Without a counterpart in fanfare, which writes what is running to stderr.
pub(crate) fn lines_to_stdout() {}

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
    #[cfg(test)]
    if let Some(captured) = &current().captured {
        return captured.live;
    }

    LIVE.load(Ordering::Relaxed)
}

/// Whether anything is being drawn right now, in which case anything written
/// straight to the terminal interleaves with it.
pub(crate) fn is_active() -> bool {
    is_enabled() && root().is_some()
}

/// Whether the current thread takes part in a task.
pub(crate) fn in_task() -> bool {
    current().node.is_some()
}

/// The innermost task or step of the current thread, else the application's
/// scope, for code which is handed a `&Scope` from code which isn't yet.
pub(crate) fn scope() -> Scope {
    // NB: Only outside of the application is there neither, where nothing is
    // shown.
    node()
        .or_else(root)
        .unwrap_or_else(|| Scope::clone(&fanfare::testing::Recorder::new()))
}

/// Make `scope` the innermost task or step of the current thread until the
/// guard is dropped, so that what still reports through this module, such as
/// [`Command`], reports to it.
///
/// [`Command`]: crate::process::Command
pub(crate) fn enter_scope(scope: &Scope) -> CurrentGuard {
    enter_node(Some(scope.clone()))
}

fn verbose() -> u8 {
    #[cfg(test)]
    if let Some(captured) = &current().captured {
        return captured.verbose;
    }

    VERBOSE.load(Ordering::Relaxed)
}

/// Leave the terminal to `f`, so that it can prompt and write straight to it.
pub(crate) fn suspend<T>(f: impl FnOnce() -> T) -> T {
    let _terminal = interactive();
    f()
}

fn interactive() -> Option<Interactive> {
    Some(node().or_else(root)?.interactive())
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
    if stdout.is_empty() && stderr.is_empty() {
        return;
    }

    #[cfg(test)]
    if let Some(captured) = &current().captured {
        captured.write(&end_line(stdout));
        captured.write(&end_line(stderr));
        return;
    }

    let _terminal = interactive();

    if !stdout.is_empty() {
        let mut out = io::stdout().lock();
        _ = out.write_all(&end_line(stdout));
        _ = out.flush();
    }

    if !stderr.is_empty() {
        let mut out = io::stderr().lock();
        _ = out.write_all(&end_line(stderr));
        _ = out.flush();
    }
}

/// Write to stderr without interleaving with what is drawn.
pub(crate) fn write_stderr(bytes: &[u8]) {
    write_output(&[], bytes);
}

fn end_line(bytes: &[u8]) -> Vec<u8> {
    let mut bytes = bytes.to_owned();

    if !bytes.is_empty() && !bytes.ends_with(b"\n") {
        bytes.push(b'\n');
    }

    bytes
}

/// What the current thread takes part in.
#[derive(Clone, Default)]
struct Current {
    /// Where what is outside of any task goes, if not the application.
    root: Option<Scope>,
    /// The innermost task or step.
    node: Option<Scope>,
    #[cfg(test)]
    captured: Option<Arc<tests::Captured>>,
}

thread_local! {
    static CURRENT: RefCell<Current> = RefCell::default();
}

fn current() -> Current {
    CURRENT.with(|cell| cell.borrow().clone())
}

fn node() -> Option<Scope> {
    CURRENT.with(|cell| cell.borrow().node.clone())
}

fn root() -> Option<Scope> {
    CURRENT
        .with(|cell| cell.borrow().root.clone())
        .or_else(|| lock(&ROOT).clone())
}

/// Restores what the current thread took part in before when dropped.
pub(crate) struct CurrentGuard {
    previous: Option<Current>,
    /// This belongs to the thread it was made on.
    _not_send: PhantomData<*const ()>,
}

impl Drop for CurrentGuard {
    fn drop(&mut self) {
        if let Some(previous) = self.previous.take() {
            CURRENT.with(|cell| *cell.borrow_mut() = previous);
        }
    }
}

fn enter(current: Current) -> CurrentGuard {
    let previous = CURRENT.with(|cell| cell.replace(current));

    CurrentGuard {
        previous: Some(previous),
        _not_send: PhantomData,
    }
}

/// Make `node` the innermost task or step of the current thread.
fn enter_node(node: Option<Scope>) -> CurrentGuard {
    let mut current = current();
    current.node = node;
    enter(current)
}

/// Run a future with `current` as what it takes part in whenever it is polled.
async fn enter_async<F>(current: Current, future: F) -> F::Output
where
    F: Future,
{
    let mut future = pin!(future);

    future::poll_fn(move |cx| {
        let _current = enter(current.clone());
        future.as_mut().poll(cx)
    })
    .await
}

/// Run a future with `node` as the innermost task or step.
async fn enter_node_async<F>(node: Option<Scope>, future: F) -> F::Output
where
    F: Future,
{
    let mut current = current();
    current.node = node;
    enter_async(current, future).await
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
    let current = current();
    #[cfg(test)]
    let dispatch = tracing::dispatcher::get_default(|dispatch| dispatch.clone());

    move || {
        let _current = enter(current);
        #[cfg(test)]
        let _dispatch = tracing::dispatcher::set_default(&dispatch);
        f()
    }
}

/// End `step` by `result`. The error is told where it ends up, as it is of any
/// type.
fn end_step<T, E>(step: Option<Step>, result: Result<T, E>) -> Result<T, E> {
    if let Some(step) = step {
        if result.is_ok() {
            step.ok();
        } else {
            step.fail();
        }
    }

    result
}

/// Run a step of the current task, or a part of the current step.
///
/// Name it by what it does, such as `reading manifests` or `cargo build`.
pub(crate) fn timed_step<T, E>(name: &str, f: impl FnOnce() -> Result<T, E>) -> Result<T, E> {
    let step = node().map(|node| node.step(name));

    let result = {
        let _current = step
            .as_ref()
            .map(|step| enter_node(Some(Scope::clone(step))));
        f()
    };

    end_step(step, result)
}

/// Like [`timed_step`], for a future.
pub(crate) async fn timed_step_async<T, E>(
    name: &str,
    f: impl Future<Output = Result<T, E>>,
) -> Result<T, E> {
    let step = node().map(|node| node.step(name));

    let result = match &step {
        Some(step) => enter_node_async(Some(Scope::clone(step)), f).await,
        None => f.await,
    };

    end_step(step, result)
}

/// Tell that a step or part is not run and why, such as `incompatible with
/// distro`.
pub(crate) fn skip_step(name: &str, reason: impl fmt::Display) {
    if let Some(node) = node() {
        node.step(name).skip(reason);
    }
}

/// Show what the current step is on right now, such as the file it is at.
pub(crate) fn set_step(detail: impl Into<String>) {
    if let Some(node) = node() {
        node.activity(detail.into());
    }
}

/// Show how many items of the current step are done.
pub(crate) fn set_sub_progress(done: usize, total: usize) {
    if let Some(node) = node() {
        node.progress(done, total);
    }
}

/// Show how many bytes of the current step are done, such as of a download.
pub(crate) fn set_byte_progress(done: u64, total: Option<u64>) {
    if let Some(node) = node() {
        node.progress_bytes(done, total);
    }
}

/// Without a counterpart in fanfare: progress stays until the step ends.
pub(crate) fn clear_sub_progress() {}

/// Say what came out of the current step in a few words, such as `3 files
/// changed`.
pub(crate) fn set_result(result: impl Into<String>) {
    if let Some(node) = node() {
        node.result(result.into());
    }
}

/// Say how the current task or step ended, such as `exit code 0`.
pub(crate) fn set_completion(detail: Option<String>) {
    if let Some(detail) = detail {
        set_result(detail);
    }
}

/// Show a command with the current task or step, if it fails or with
/// `--verbose`.
pub(crate) fn attach_command(host: Option<&str>, command: impl Into<String>) {
    if let Some(node) = node() {
        node.output(command_line(host, &command.into()));
    }
}

fn command_line(host: Option<&str>, command: &str) -> String {
    match host {
        Some(host) => format!("{host}$ {command}\n"),
        None => format!("$ {command}\n"),
    }
}

/// Show what a command printed with the current task or step if it fails, or
/// with `--verbose`.
pub(crate) fn attach_output(output: &[u8]) {
    if output.is_empty() {
        return;
    }

    match node() {
        Some(node) => node.output(output),
        None => write_stderr(output),
    }
}

/// Show what a command printed with the current step, since the command failed
/// with `status`. Leave `output` empty if it was already shown.
///
/// [`Command::status_in_tui`] does this by itself.
///
/// [`Command::status_in_tui`]: crate::process::Command::status_in_tui
pub(crate) fn command_failed(status: impl fmt::Display, output: &[u8]) {
    match node() {
        Some(node) => {
            if !output.is_empty() {
                node.output(output);
            }

            node.result(status);
        }
        None => write_stderr(output),
    }
}

/// Tell what to do about the current step.
pub(crate) fn set_hint(hint: impl Into<String>) {
    if let Some(node) = node() {
        node.hint(hint.into());
    }
}

/// Tell what to do about the current task, or the run outside of one.
pub(crate) fn show_hint(hint: &str) {
    match node().or_else(root) {
        Some(scope) => scope.hint(hint),
        None => write_stderr(format!("Hint: {hint}").as_bytes()),
    }
}

/// Show something which is worth it even if all went well, such as a warning a
/// command printed.
pub(crate) fn show_output(output: &[u8]) {
    let output = output.strip_suffix(b"\n").unwrap_or(output);

    if output.is_empty() {
        return;
    }

    let Some(scope) = node().or_else(root) else {
        write_stderr(output);
        return;
    };

    let _logs = scope.span().entered();

    for line in String::from_utf8_lossy(output).lines() {
        tracing::info!(target: "kick", "{line}");
    }
}

/// How a status is told, which unlike its `Display` is the same everywhere.
pub(crate) fn describe_status(status: ExitStatus) -> String {
    match status.code() {
        Some(code) => format!("exit code {code}"),
        None => status.to_string(),
    }
}

/// Show a size in bytes.
pub(crate) fn format_bytes(bytes: u64) -> String {
    fanfare::bytes(bytes).to_string()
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
    scope: Scope,
    ended: AtomicBool,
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
        if verbose() < level {
            return Self::default();
        }

        let Some(scope) = node().or_else(root) else {
            return Self::default();
        };

        scope.output(command_line(host, &command()));

        Self {
            inner: Some(Arc::new(CommandLogInner {
                scope,
                ended: AtomicBool::new(false),
            })),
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
            partial: Vec::new(),
        }
    }

    /// Show how the command ended.
    pub(crate) fn finish(&self, status: ExitStatus) {
        self.end(&describe_status(status));
    }

    /// Show how the command ended, by its exit code.
    pub(crate) fn finish_code(&self, code: i32) {
        self.end(&format!("exit code {code}"));
    }

    /// Show that the command could not be started.
    pub(crate) fn not_started(&self, error: impl fmt::Display) {
        self.end(&format!("not started: {error}"));
    }

    fn end(&self, status: &str) {
        if let Some(inner) = &self.inner
            && !inner.ended.swap(true, Ordering::Relaxed)
        {
            inner.scope.output(format!("ended with {status}\n"));
        }
    }
}

/// Shows what is written to it as printed by a command, see
/// [`CommandLog::output`].
pub(crate) struct CommandOutput {
    log: CommandLog,
    /// What is written after the last whole line.
    partial: Vec<u8>,
}

impl Write for CommandOutput {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if let Some(log) = &self.log.inner {
            self.partial.extend_from_slice(bytes);

            if let Some(end) = self.partial.iter().rposition(|&b| b == b'\n') {
                let rest = self.partial.split_off(end.saturating_add(1));
                log.scope.output(std::mem::replace(&mut self.partial, rest));
            }
        }

        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Drop for CommandOutput {
    fn drop(&mut self) {
        if let Some(log) = &self.log.inner
            && !self.partial.is_empty()
        {
            log.scope.output(end_line(&self.partial));
        }
    }
}

/// A handle to what the current thread is on, for a reader of messages which
/// say that parts start and end. Anything else is better off with
/// [`timed_step`] and [`inherit`].
#[derive(Clone)]
pub(crate) struct TaskHandle {
    node: Option<Scope>,
    /// The part which is running, and its name.
    part: Arc<Mutex<Option<(String, Step)>>>,
}

impl TaskHandle {
    pub(crate) fn current() -> Self {
        Self {
            node: node(),
            part: Arc::default(),
        }
    }

    fn scope(&self) -> Option<Scope> {
        let part = lock(&self.part)
            .as_ref()
            .map(|(_, step)| Scope::clone(step));

        part.or_else(|| self.node.clone())
    }

    /// Like [`set_step`], for the part which is running.
    pub(crate) fn set_step(&self, detail: impl Into<String>) {
        if let Some(scope) = self.scope() {
            scope.activity(detail.into());
        }
    }

    /// Without a counterpart in fanfare: what a step is on stays until it ends.
    pub(crate) fn clear_step(&self) {}

    /// Start a part, which takes the place of any other.
    pub(crate) fn start_sub_step(&self, name: &str) {
        let next = self
            .node
            .as_ref()
            .map(|node| (name.to_owned(), node.step(name)));

        let previous = std::mem::replace(&mut *lock(&self.part), next);
        drop(previous);
    }

    /// End a part which took the given time.
    pub(crate) fn finish_sub_step(&self, name: &str, ok: bool, took: Duration) {
        let part = lock(&self.part).take_if(|(n, _)| n == name);

        let step = match part {
            Some((_, step)) => Some(step),
            None => self.node.as_ref().map(|node| node.step(name)),
        };

        if let Some(step) = step {
            let step = step.took(took);

            if ok {
                step.ok();
            } else {
                step.fail();
            }
        }
    }
}

/// Tasks which are part of the same command, shown until dropped.
pub(crate) struct Progress {
    /// What the thread it was started on took part in.
    current: Current,
    parent: Option<Scope>,
    group: Option<Group>,
}

impl Progress {
    /// Start showing a command called `label`, which has `total` tasks.
    pub(crate) fn new(label: impl Into<String>, total: usize) -> Self {
        let current = current();
        let parent = node().or_else(root);

        let group = parent
            .as_ref()
            .filter(|_| total > 0)
            .map(|parent| parent.group(label.into(), total));

        Self {
            current,
            parent,
            group,
        }
    }

    /// Without a counterpart in fanfare, which lines up the names by itself.
    pub(crate) fn align<'a>(&self, _repos: impl IntoIterator<Item = &'a str>) {}

    /// Start a task for `repo`.
    pub(crate) fn start_task(&self, repo: impl AsRef<str>) -> TaskGuard {
        TaskGuard {
            current: self.current.clone(),
            task: self.group.as_ref().map(|group| group.task(repo.as_ref())),
        }
    }

    /// Leave the terminal to `f`, so that it can write straight to it.
    pub(crate) fn suspend<T>(&self, f: impl FnOnce() -> T) -> T {
        let _terminal = self.parent.as_ref().map(Scope::interactive);
        f()
    }

    /// Stop showing the command.
    pub(crate) fn finish(self) {}
}

/// A task which is running, cancelled unless it is finished.
pub(crate) struct TaskGuard {
    /// What the thread the task was started on took part in.
    current: Current,
    task: Option<Task>,
}

impl TaskGuard {
    /// What the task takes part in, on any thread.
    fn current(&self) -> Current {
        let mut current = self.current.clone();

        if let Some(task) = &self.task {
            current.node = Some(Scope::clone(task));
        }

        current
    }

    /// What the current thread does is part of this task until the guard is
    /// dropped. Use [`TaskGuard::scope`] in async code.
    pub(crate) fn enter(&self) -> CurrentGuard {
        enter(self.current())
    }

    /// Make a future part of this task.
    pub(crate) async fn scope<F>(&self, future: F) -> F::Output
    where
        F: Future,
    {
        enter_async(self.current(), future).await
    }

    pub(crate) fn finish_ok(self) {
        if let Some(task) = self.task {
            task.ok();
        }
    }

    pub(crate) fn finish_err(self) {
        if let Some(task) = self.task {
            task.fail();
        }
    }

    /// Fail the task with `error`, which is told with it.
    pub(crate) fn fail_with<M>(self, error: &impl AnyError<M>) {
        if let Some(task) = self.task {
            task.fail_with(error);
        }
    }
}

/// Like [`task_async`], for a closure.
#[cfg(test)]
pub(crate) fn task<T, E>(label: &str, f: impl FnOnce() -> Result<T, E>) -> Result<T, E> {
    if in_task() {
        return timed_step(label, f);
    }

    let Some(root) = root() else {
        return f();
    };

    let step = root.step(label);

    let result = {
        let _current = enter_node(Some(Scope::clone(&step)));
        f()
    };

    end_step(Some(step), result)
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

    let Some(root) = root() else {
        return f.await;
    };

    let step = root.step(label);
    let result = enter_node_async(Some(Scope::clone(&step)), f).await;
    end_step(Some(step), result)
}
