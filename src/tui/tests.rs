use std::future;
use std::io::{self, Write};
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
