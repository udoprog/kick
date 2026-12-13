use std::cell::RefCell;
use std::future;
use std::io::{self, Write};
use std::pin::pin;
use std::sync::{Arc, Mutex};
use std::thread;

use super::screen::{Mode, Screen, Settings};
use super::{CommandLog, Progress, inherit, set_result, set_step, timed_step, timed_step_async};

#[derive(Clone, Default)]
struct Buf(Arc<Mutex<Vec<u8>>>);

impl Buf {
    fn text(&self) -> String {
        String::from_utf8(self.0.lock().unwrap().clone()).unwrap()
    }
}

impl Write for Buf {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn screen(mode: Mode, verbose: u8) -> (Arc<Screen>, Buf) {
    let buf = Buf::default();

    let settings = Settings {
        mode,
        colored: false,
        verbose,
        size: Some((80, 24)),
    };

    (Screen::new(settings, buf.clone()), buf)
}

thread_local! {
    static CAPTURED: RefCell<Option<Arc<Screen>>> = const { RefCell::new(None) };
}

/// The screen which takes the place of the terminal on this thread.
pub(super) fn captured() -> Option<Arc<Screen>> {
    CAPTURED.with(|cell| cell.borrow().clone())
}

pub(super) struct CapturedGuard(Option<Arc<Screen>>);

impl Drop for CapturedGuard {
    fn drop(&mut self) {
        CAPTURED.with(|cell| *cell.borrow_mut() = self.0.take());
    }
}

pub(super) fn enter_captured(screen: Option<Arc<Screen>>) -> CapturedGuard {
    CapturedGuard(CAPTURED.with(|cell| cell.replace(screen)))
}

/// Run `f` as if without a terminal and with `--verbose` given `verbose` times,
/// returning what it shows: the lines of tasks, steps and commands, and
/// anything written with [`write_output`] and [`write_stderr`].
///
/// This goes for the current thread, for those which enter a task started while
/// `f` runs, and for what is wrapped with [`inherit`].
///
/// [`write_output`]: super::write_output
/// [`write_stderr`]: super::write_stderr
pub(crate) fn capture<T>(verbose: u8, f: impl FnOnce() -> T) -> (T, String) {
    let (screen, out) = screen(Mode::Lines, verbose);

    let result = {
        let _captured = enter_captured(Some(screen));
        f()
    };

    (result, out.text())
}

/// Like [`capture`], for a future.
pub(crate) async fn capture_async<T>(verbose: u8, f: impl Future<Output = T>) -> (T, String) {
    let (screen, out) = screen(Mode::Lines, verbose);
    let mut f = pin!(f);

    let result = future::poll_fn(|cx| {
        let _captured = enter_captured(Some(screen.clone()));
        f.as_mut().poll(cx)
    })
    .await;

    (result, out.text())
}

#[test]
fn captures_what_is_shown() {
    let ((), text) = capture(1, || {
        let progress = Progress::new("publish", 1);
        let task = progress.start_task(".");

        // Threads which enter the task are captured along with it.
        thread::scope(|scope| {
            scope.spawn(|| {
                let _current = task.enter();
                CommandLog::start(1, None, || String::from("cargo publish")).finish_code(0);
                super::write_stderr(b"log\n");
            });
        });

        thread::scope(|scope| {
            scope.spawn(inherit(|| super::write_output(b"out", b"err")));
        });

        task.finish_ok();
    });

    assert_eq!(
        text,
        "          $ cargo publish\n\
         \x20         └ exit code 0 in 0.0s\n\
         log\n\
         out\n\
         err\n\
         ✓   0.0s  publish\n"
    );

    assert!(captured().is_none());
}

#[tokio::test]
async fn captures_what_a_future_shows() {
    let (result, text) = capture_async(
        0,
        super::task_async("fetch", async {
            tokio::task::yield_now().await;
            set_result(format!("got {}", super::format_bytes(12_300_000)));
            Ok::<_, ()>(1)
        }),
    )
    .await;

    assert_eq!(result, Ok(1));
    assert_eq!(text, "✓   0.0s  fetch · got 12.3 MB\n");
}

#[test]
fn parts_of_threads_belong_to_their_step() {
    let (screen, out) = screen(Mode::Lines, 0);
    let progress = Progress::with_screen(&screen, "deploy", 1);
    let task = progress.start_task(".");

    {
        let _current = task.enter();

        _ = timed_step("copying", || {
            thread::scope(|scope| {
                scope.spawn(inherit(|| {
                    timed_step("one", || {
                        set_step("not left behind");
                        set_result("2 files");
                        Ok::<_, ()>(())
                    })
                }));
            });

            set_result("all of it");
            Err::<(), _>(())
        });
    }

    task.finish_err();

    assert_eq!(
        out.text(),
        "✓   0.0s  copying › one · 2 files\n\
         ✗   0.0s  copying · all of it · failed\n\
         ✗   0.0s  deploy · failed\n"
    );
}

#[tokio::test]
async fn async_bodies_keep_to_their_task() {
    let (screen, out) = screen(Mode::Lines, 0);
    let progress = Progress::with_screen(&screen, "sync", 2);

    let run = async |repo: &str| {
        let task = progress.start_task(repo);

        _ = task
            .scope(timed_step_async("fetching", async {
                tokio::task::yield_now().await;
                set_result(format!("got {repo}"));
                Ok::<_, ()>(())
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

    assert_eq!(
        out.text(),
        "✓   0.0s  a  fetching · got a\n\
         ✓   0.0s  a  sync  1/2\n\
         ✓   0.0s  b  fetching · got b\n\
         ✓   0.0s  b  sync  2/2\n"
    );
}

#[test]
fn command_on_another_host() {
    let (screen, out) = screen(Mode::Lines, 1);
    let progress = Progress::with_screen(&screen, "deploy", 1);
    let task = progress.start_task(".");

    {
        let _current = task.enter();
        let log = CommandLog::remote("moore", "systemctl restart web");
        log.output().write_all(b"one\ntwo").unwrap();
        log.finish_code(0);
    }

    drop(task);

    assert_eq!(
        out.text(),
        "          moore $ systemctl restart web\n\
         \x20         moore │ one\n\
         \x20         moore │ two\n\
         \x20         moore └ exit code 0 in 0.0s\n"
    );
}
