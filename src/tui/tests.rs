use std::ffi::OsString;
use std::future;
use std::sync::{Arc, Mutex};
use std::thread;

use fanfare::testing::{Outcome, Recorder};
use termcolor::ColorChoice;
use tracing::instrument::WithSubscriber;
use tracing_subscriber::prelude::*;

use super::{
    ColorMode, CommandLog, Current, Progress, TaskHandle, enter, enter_async, env_color_mode,
    inherit, is_env_truthy, select_color_mode, set_result, set_step, stream_color_choice,
    timed_step, timed_step_async,
};
use crate::error::{Error, Message};

/// What takes the place of the terminal on a thread.
pub(super) struct Captured {
    pub(super) verbose: u8,
    pub(super) live: bool,
    /// What is written straight to stdout and stderr.
    written: Mutex<Vec<u8>>,
}

impl Captured {
    pub(super) fn write(&self, bytes: &[u8]) {
        self.written
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .extend_from_slice(bytes);
    }
}

fn recorder(live: bool, verbose: u8) -> (Recorder, Current) {
    let recorder = Recorder::new().errors(crate::error::errors());

    let current = Current {
        root: Some(fanfare::Scope::clone(&recorder)),
        node: None,
        captured: Some(Arc::new(Captured {
            verbose,
            live,
            written: Mutex::default(),
        })),
    };

    (recorder, current)
}

fn finish(recorder: Recorder, current: Current) -> String {
    let described = recorder.end();

    let written = current
        .captured
        .map(|captured| {
            let written = captured.written.lock().unwrap().clone();
            String::from_utf8(written).unwrap()
        })
        .unwrap_or_default();

    if written.is_empty() {
        described.to_string()
    } else {
        format!("{described}written\n{written}")
    }
}

fn capture_with<T>(live: bool, verbose: u8, f: impl FnOnce() -> T) -> (T, String) {
    let (recorder, current) = recorder(live, verbose);
    let subscriber = tracing_subscriber::registry().with(recorder.log_layer());

    let result = tracing::subscriber::with_default(subscriber, || {
        let _current = enter(current.clone());
        f()
    });

    (result, finish(recorder, current))
}

async fn capture_async_with<T>(live: bool, verbose: u8, f: impl Future<Output = T>) -> (T, String) {
    let (recorder, current) = recorder(live, verbose);
    let subscriber = tracing_subscriber::registry().with(recorder.log_layer());

    let result = enter_async(current.clone(), f)
        .with_subscriber(subscriber)
        .await;

    (result, finish(recorder, current))
}

/// Run `f` as if without a terminal and with `--verbose` given `verbose` times,
/// returning what it described, followed by anything written with
/// [`write_output`] and [`write_stderr`].
///
/// This goes for the current thread, for those which enter a task started while
/// `f` runs, and for what is wrapped with [`inherit`].
///
/// [`write_output`]: super::write_output
/// [`write_stderr`]: super::write_stderr
pub(crate) fn capture<T>(verbose: u8, f: impl FnOnce() -> T) -> (T, String) {
    capture_with(false, verbose, f)
}

/// Like [`capture`], but as if on a terminal.
pub(crate) fn capture_live<T>(_columns: u16, verbose: u8, f: impl FnOnce() -> T) -> (T, String) {
    capture_with(true, verbose, f)
}

/// Like [`capture`], for a future.
pub(crate) async fn capture_async<T>(verbose: u8, f: impl Future<Output = T>) -> (T, String) {
    capture_async_with(false, verbose, f).await
}

fn failed() -> Error {
    Error::new(Message::MissingStdin)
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

#[test]
fn nothing_is_told_outside_of_a_task() {
    let (result, shown) = capture(0, || {
        set_step("not shown");
        timed_step("copying", || Ok::<_, Error>(1))
    });

    assert_eq!(result.unwrap(), 1);
    assert_eq!(shown, "nothing\n");
}

#[test]
fn parts_of_threads_belong_to_their_step() {
    let ((), shown) = capture(0, || {
        let progress = Progress::new("deploy", 1);
        let task = progress.start_task(".");

        let result = {
            let _current = task.enter();

            timed_step("copying", || {
                thread::scope(|scope| {
                    scope.spawn(inherit(|| {
                        timed_step("one", || {
                            set_step("not left behind");
                            set_result("2 files");
                            Ok::<_, Error>(())
                        })
                    }));
                });

                set_result("all of it");
                Err::<(), _>(failed())
            })
        };

        match result {
            Ok(()) => task.finish_ok(),
            Err(error) => task.fail_with(&error),
        }
    });

    assert!(shown.contains("copying: failed"), "{shown}");
    assert!(shown.contains("one: ok"), "{shown}");
    assert!(shown.contains("result: 2 files"), "{shown}");
    assert!(shown.contains("result: all of it"), "{shown}");
}

#[test]
fn steps_belong_to_their_task() {
    let (recorder, current) = recorder(false, 0);

    {
        let _current = enter(current);
        let progress = Progress::new("deploy", 1);
        let task = progress.start_task("a");

        {
            let _current = task.enter();
            _ = timed_step("copying", || {
                set_result("2 files");
                Ok::<_, Error>(())
            });
        }

        task.finish_ok();
    }

    let described = recorder.end();
    let step = described.group("deploy").task("a").step("copying");
    assert_eq!(step.outcome(), Outcome::Ok);
    assert_eq!(step.result(), Some("2 files"));
}

#[tokio::test]
async fn async_bodies_keep_to_their_task() {
    let (recorder, current) = recorder(false, 0);

    enter_async(current, async {
        let progress = Progress::new("sync", 2);

        let run = async |repo: &str| {
            let task = progress.start_task(repo);

            _ = task
                .scope(timed_step_async("fetching", async {
                    tokio::task::yield_now().await;
                    set_result(format!("got {repo}"));
                    Ok::<_, Error>(())
                }))
                .await;

            task.finish_ok();
        };

        let (mut a, mut b) = (Box::pin(run("a")), Box::pin(run("b")));

        // Both are polled in turn on the same thread.
        future::poll_fn(|cx| {
            _ = a.as_mut().poll(cx);
            _ = b.as_mut().poll(cx);
            std::task::Poll::Ready(())
        })
        .await;

        a.await;
        b.await;
    })
    .await;

    let described = recorder.end();
    let group = described.group("sync");

    for repo in ["a", "b"] {
        let step = group.task(repo).step("fetching");
        assert_eq!(step.result(), Some(format!("got {repo}").as_str()));
    }
}

#[test]
fn parts_reported_by_a_reader() {
    let (recorder, current) = recorder(false, 0);

    {
        let _current = enter(current);
        let progress = Progress::new("deploy", 1);
        let task = progress.start_task("a");

        {
            let _current = task.enter();
            let handle = TaskHandle::current();
            handle.start_sub_step("unpacking");
            handle.set_step("bin/kick");
            handle.finish_sub_step("unpacking", true, std::time::Duration::from_secs(1));
            handle.finish_sub_step("restarting", false, std::time::Duration::from_secs(2));
        }

        task.finish_err();
    }

    let described = recorder.end();
    let task = described.group("deploy").task("a");
    assert_eq!(task.step("unpacking").outcome(), Outcome::Ok);
    assert_eq!(task.step("restarting").outcome(), Outcome::Failed);
}

#[test]
fn commands_are_shown_by_level() {
    let ((), shown) = capture(1, || {
        let progress = Progress::new("build", 1);
        let task = progress.start_task("a");

        {
            let _current = task.enter();

            let log = CommandLog::start(1, Some("host"), || String::from("cargo build"));
            assert!(log.is_shown());
            _ = std::io::Write::write_all(&mut log.output(), b"compiling\npartial");
            log.finish_code(0);

            let lookup = CommandLog::start(2, None, || String::from("git rev-parse"));
            assert!(!lookup.is_shown());
        }

        task.finish_ok();
    });

    assert!(shown.contains("host$ cargo build"), "{shown}");
    assert!(shown.contains("compiling\n"), "{shown}");
    assert!(shown.contains("partial\n"), "{shown}");
    assert!(shown.contains("ended with exit code 0"), "{shown}");
    assert!(!shown.contains("git rev-parse"), "{shown}");
}
