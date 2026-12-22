use std::cell::RefCell;
use std::ffi::OsString;
use std::fmt;
use std::future::{self, Future};
use std::ops::Deref;
use std::pin::pin;
use std::sync::{Arc, Mutex};

use fanfare::Scope;
use fanfare::testing::{Described, Recorder};
use termcolor::ColorChoice;
use tracing::Subscriber;
use tracing::instrument::WithSubscriber;
use tracing_subscriber::Layer;
use tracing_subscriber::filter::LevelFilter;
use tracing_subscriber::prelude::*;
use tracing_subscriber::registry::LookupSpan;

use crate::rstr::Secrets;

use super::{ColorMode, env_color_mode, is_env_truthy, select_color_mode, stream_color_choice};

/// What takes the place of the terminal on a thread.
pub(super) struct Captured {
    pub(super) verbose: u8,
    pub(super) live: bool,
    /// What is written straight to stdout and stderr.
    written: Mutex<Vec<u8>>,
    secrets: Mutex<Arc<Secrets>>,
}

impl Captured {
    pub(super) fn write(&self, bytes: &[u8]) {
        self.written
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .extend_from_slice(bytes);
    }

    pub(super) fn secrets(&self) -> Arc<Secrets> {
        self.secrets
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub(super) fn set_secrets(&self, secrets: Arc<Secrets>) {
        *self.secrets.lock().unwrap_or_else(|e| e.into_inner()) = secrets;
    }
}

thread_local! {
    static CAPTURED: RefCell<Option<Arc<Captured>>> = const { RefCell::new(None) };
}

/// What takes the place of the terminal on the current thread, if anything.
pub(super) fn captured() -> Option<Arc<Captured>> {
    CAPTURED.with(|cell| cell.borrow().clone())
}

/// Restores what took the place of the terminal before when dropped.
struct Guard(Option<Arc<Captured>>);

impl Drop for Guard {
    fn drop(&mut self) {
        CAPTURED.with(|cell| *cell.borrow_mut() = self.0.take());
    }
}

fn enter(captured: Option<Arc<Captured>>) -> Guard {
    Guard(CAPTURED.with(|cell| cell.replace(captured)))
}

/// Have `f` capture the terminal as the current thread does, wherever it runs.
pub(super) fn inherit<T, F>(f: F) -> impl FnOnce() -> T + use<T, F>
where
    F: FnOnce() -> T,
{
    let captured = captured();
    let dispatch = tracing::dispatcher::get_default(|dispatch| dispatch.clone());

    move || {
        let _captured = enter(captured);
        let _dispatch = tracing::dispatcher::set_default(&dispatch);
        f()
    }
}

/// What a test described, followed by what it wrote straight to stdout and
/// stderr with [`write_output`] and [`write_stderr`].
///
/// [`write_output`]: super::write_output
/// [`write_stderr`]: super::write_stderr
pub(crate) struct Shown {
    described: Described,
    written: String,
}

impl Deref for Shown {
    type Target = Described;

    fn deref(&self) -> &Described {
        &self.described
    }
}

impl fmt::Display for Shown {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.described)?;

        if !self.written.is_empty() {
            write!(f, "written\n{}", self.written)?;
        }

        Ok(())
    }
}

impl fmt::Debug for Shown {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

fn recorder(live: bool, verbose: u8) -> (Recorder, Arc<Captured>) {
    let recorder = Recorder::new().errors(crate::error::errors());

    let captured = Arc::new(Captured {
        verbose,
        live,
        written: Mutex::default(),
        secrets: Mutex::default(),
    });

    (recorder, captured)
}

fn finish(recorder: Recorder, captured: Arc<Captured>) -> Shown {
    let written = captured.written.lock().unwrap().clone();

    Shown {
        described: recorder.end(),
        written: String::from_utf8(written).unwrap(),
    }
}

/// What is logged at the levels shown without `--debug`.
fn log_layer<S>(recorder: &Recorder) -> impl Layer<S>
where
    S: Subscriber + for<'a> LookupSpan<'a>,
{
    recorder.log_layer().with_filter(LevelFilter::INFO)
}

fn capture_with<T>(live: bool, verbose: u8, f: impl FnOnce(&Scope) -> T) -> (T, Shown) {
    let (recorder, captured) = recorder(live, verbose);
    let subscriber = tracing_subscriber::registry().with(log_layer(&recorder));

    let result = tracing::subscriber::with_default(subscriber, || {
        let _captured = enter(Some(captured.clone()));
        f(&recorder)
    });

    (result, finish(recorder, captured))
}

/// Run `f` with the scope of an application which is recorded, as if without a
/// terminal and with `--verbose` given `verbose` times, returning what it
/// described.
///
/// This goes for the current thread and for those started with
/// [`thread`](super::thread).
pub(crate) fn capture<T>(verbose: u8, f: impl FnOnce(&Scope) -> T) -> (T, Shown) {
    capture_with(false, verbose, f)
}

/// Like [`capture`], but as if on a terminal.
pub(crate) fn capture_live<T>(
    _columns: u16,
    verbose: u8,
    f: impl FnOnce(&Scope) -> T,
) -> (T, Shown) {
    capture_with(true, verbose, f)
}

/// Like [`capture`], for a future.
pub(crate) async fn capture_async<F>(verbose: u8, f: impl FnOnce(Scope) -> F) -> (F::Output, Shown)
where
    F: Future,
{
    let (recorder, captured) = recorder(false, verbose);
    let subscriber = tracing_subscriber::registry().with(log_layer(&recorder));

    let mut future = pin!(f(Scope::clone(&recorder)).with_subscriber(subscriber));

    let result = {
        let captured = captured.clone();

        future::poll_fn(move |cx| {
            let _captured = enter(Some(captured.clone()));
            future.as_mut().poll(cx)
        })
        .await
    };

    (result, finish(recorder, captured))
}

#[test]
fn what_turns_live_progress_off() {
    for (value, truthy) in [("", false), (" ", false), ("0", false), ("FALSE", false)] {
        assert_eq!(is_env_truthy(value), truthy);
    }

    assert!(is_env_truthy("1"));
    assert!(is_env_truthy("yes"));
}

#[test]
fn color_mode_overrides() {
    assert_eq!(
        select_color_mode(None, false, false, false),
        ColorMode::Auto
    );
    assert_eq!(
        select_color_mode(None, false, false, true),
        ColorMode::Never
    );
    assert_eq!(
        select_color_mode(None, true, false, false),
        ColorMode::Never
    );
    assert_eq!(select_color_mode(None, true, true, false), ColorMode::Never);
    assert_eq!(
        select_color_mode(None, false, true, false),
        ColorMode::Always
    );
    assert_eq!(
        select_color_mode(None, false, true, true),
        ColorMode::Always
    );

    assert_eq!(
        select_color_mode(Some("always"), true, false, true),
        ColorMode::Always
    );
    assert_eq!(
        select_color_mode(Some("1"), true, false, false),
        ColorMode::Always
    );
    assert_eq!(
        select_color_mode(Some("never"), false, true, false),
        ColorMode::Never
    );
    assert_eq!(
        select_color_mode(Some("0"), false, true, false),
        ColorMode::Never
    );
    assert_eq!(
        select_color_mode(Some("auto"), true, true, false),
        ColorMode::Auto
    );
    assert_eq!(
        select_color_mode(Some("auto"), false, true, true),
        ColorMode::Never
    );

    assert!(ColorMode::Auto.should_color(true));
    assert!(!ColorMode::Auto.should_color(false));
    assert!(ColorMode::Always.should_color(false));
    assert!(!ColorMode::Never.should_color(true));
}

#[test]
fn color_choice_of_reports_follows_terminal_and_environment() {
    let choice = |vars: &[(&str, &str)], is_terminal: bool| {
        let env = |name: &str| {
            let (_, value) = vars.iter().find(|(n, _)| *n == name)?;
            Some(OsString::from(value))
        };

        stream_color_choice(env_color_mode(env).should_color(is_terminal))
    };

    let (on, off) = (ColorChoice::Always, ColorChoice::Never);

    assert_eq!(choice(&[], true), on);
    assert_eq!(choice(&[], false), off);
    assert_eq!(choice(&[("TERM", "dumb")], true), off);
    assert_eq!(choice(&[("NO_COLOR", "1")], true), off);
    assert_eq!(choice(&[("NO_COLOR", "")], true), on);
    assert_eq!(choice(&[("CLICOLOR_FORCE", "1")], false), on);
    assert_eq!(choice(&[("FORCE_COLOR", "1")], false), on);
    assert_eq!(choice(&[("FORCE_COLOR", "0")], false), off);

    let auto = [("KICK_COLOR", "auto"), ("NO_COLOR", "1")];
    assert_eq!(choice(&auto, true), on);
    assert_eq!(choice(&auto, false), off);

    let always = [("KICK_COLOR", "always"), ("TERM", "dumb")];
    assert_eq!(choice(&always, false), on);
}
