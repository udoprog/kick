//! What kick still decides about the terminal by itself, beside what it shows
//! through [`fanfare::Scope`].

use std::env;
use std::ffi::OsString;
use std::fmt;
use std::io::{self, IsTerminal, Write};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, PoisonError, RwLock};

use fanfare::Scope;
use termcolor::{Buffer, ColorChoice};

use crate::rstr::Secrets;

#[cfg(test)]
mod tests;

#[cfg(test)]
pub(crate) use self::tests::{Shown, capture, capture_async, capture_live};

/// How many times `--verbose` was given.
static VERBOSE: AtomicU8 = AtomicU8::new(0);

/// Whether what is running is drawn on the terminal.
static LIVE: AtomicBool = AtomicBool::new(false);

/// What is hidden in what is shown, see [`add_secrets`].
static SECRETS: RwLock<Option<Arc<Secrets>>> = RwLock::new(None);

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
///
/// Waits for fanfare to tell whether its output is live.
pub(crate) fn is_live() -> bool {
    #[cfg(test)]
    if let Some(captured) = tests::captured() {
        return captured.live;
    }

    LIVE.load(Ordering::Relaxed)
}

/// How many times `--verbose` was given.
///
/// Waits for fanfare to show commands by how verbose it is asked to be.
pub(crate) fn verbose() -> u8 {
    #[cfg(test)]
    if let Some(captured) = tests::captured() {
        return captured.verbose;
    }

    VERBOSE.load(Ordering::Relaxed)
}

/// Hide `added` from now on in what the programs kick runs print, in addition to
/// the secrets which are hidden already.
pub(crate) fn add_secrets(added: &Secrets) {
    let mut all = Secrets::clone(&secrets());
    all.extend(added);
    let all = Arc::new(all);

    #[cfg(test)]
    if let Some(captured) = tests::captured() {
        captured.set_secrets(all);
        return;
    }

    *SECRETS.write().unwrap_or_else(PoisonError::into_inner) = Some(all);
}

/// Every secret which is known so far.
pub(crate) fn secrets() -> Arc<Secrets> {
    #[cfg(test)]
    if let Some(captured) = tests::captured() {
        return captured.secrets();
    }

    let secrets = SECRETS.read().unwrap_or_else(PoisonError::into_inner);
    secrets.clone().unwrap_or_default()
}

/// Hide every known secret in text which is shown, such as what a program
/// printed as part of an error.
pub(crate) fn hide(text: impl fmt::Display) -> String {
    secrets().hide(&text.to_string()).into_owned()
}

/// Like [`hide`], for what is logged by its [`Debug`](fmt::Debug).
pub(crate) fn hide_debug(value: impl fmt::Debug) -> String {
    hide(format_args!("{value:?}"))
}

/// Have `f` run on a thread of its own as part of what `scope` runs in, as
/// [`fanfare::host::thread`] does. A test's captured terminal goes with it.
pub(crate) fn thread<T, F>(scope: &Scope, f: F) -> impl FnOnce() -> T + use<T, F>
where
    F: FnOnce() -> T,
{
    #[cfg(test)]
    let f = tests::inherit(f);
    fanfare::host::thread(scope, f)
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
    // NB: Never `ColorChoice::Auto`, which doesn't check for a terminal.
    if colored {
        ColorChoice::Always
    } else {
        ColorChoice::Never
    }
}

/// A buffer which is colored if stdout is.
///
/// Waits for fanfare to print styled results.
pub(crate) fn stdout_buffer() -> Buffer {
    if is_stdout_colored() {
        Buffer::ansi()
    } else {
        Buffer::no_color()
    }
}

/// Write to stdout and stderr without interleaving with what `scope` draws,
/// ending both with a newline.
///
/// Waits for fanfare to print results on stdout as they come.
pub(crate) fn write_output(scope: &Scope, stdout: &[u8], stderr: &[u8]) {
    if stdout.is_empty() && stderr.is_empty() {
        return;
    }

    #[cfg(test)]
    if let Some(captured) = tests::captured() {
        captured.write(&end_line(stdout));
        captured.write(&end_line(stderr));
        return;
    }

    let _terminal = scope.interactive();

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

/// Write to stderr without interleaving with what `scope` draws.
///
/// Waits for fanfare to print results on stdout as they come.
pub(crate) fn write_stderr(scope: &Scope, bytes: &[u8]) {
    write_output(scope, &[], bytes);
}

fn end_line(bytes: &[u8]) -> Vec<u8> {
    let mut bytes = bytes.to_owned();

    if !bytes.is_empty() && !bytes.ends_with(b"\n") {
        bytes.push(b'\n');
    }

    bytes
}
