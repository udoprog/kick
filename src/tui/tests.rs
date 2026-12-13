use std::cell::RefCell;
use std::ffi::OsString;
use std::future;
use std::io::{self, Write};
use std::pin::pin;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use termcolor::ColorChoice;

use super::display::{Count, Display};
use super::line::{
    Format, Line, Output, Style, clean_output, format_bytes, format_duration, shorten_start,
};
use super::screen::{Mode, Screen, Settings};
use super::{
    ColorMode, CommandLog, Progress, TaskHandle, clear_sub_progress, command_failed,
    env_color_mode, inherit, is_env_truthy, select_color_mode, select_mode, set_byte_progress,
    set_result, set_step, show_output, stream_color_choice, suspend_screen, timed_step,
    timed_step_async,
};

#[derive(Clone, Default)]
struct Buf(Arc<Mutex<Vec<u8>>>);

impl Buf {
    fn text(&self) -> String {
        String::from_utf8(self.0.lock().unwrap().clone()).unwrap()
    }

    /// What a terminal shows, which wraps lines that are too long for it.
    fn terminal(&self, columns: usize) -> String {
        let text = self.text();
        let mut chars = text.chars();
        let mut rows = vec![String::new()];
        let mut row = 0;

        while let Some(c) = chars.next() {
            match c {
                '\n' => {
                    row += 1;
                    rows.resize(rows.len().max(row + 1), String::new());
                }
                '\r' => rows[row].clear(),
                '\x1b' => {
                    assert_eq!(chars.next(), Some('['));
                    let sequence = chars.by_ref().take_while(|c| !c.is_alphabetic());
                    let mut sequence = sequence.collect::<String>();

                    // NB: The letter is consumed, and only these are used.
                    if sequence.is_empty() {
                        rows.truncate(row + 1);
                        rows[row].clear();
                    } else {
                        sequence.retain(|c| c.is_ascii_digit());
                        row -= sequence.parse::<usize>().unwrap();
                    }
                }
                c => {
                    if rows[row].chars().count() == columns {
                        row += 1;
                        rows.insert(row, String::new());
                    }

                    rows[row].push(c);
                }
            }
        }

        rows.join("\n")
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

fn screen_at(
    mode: Mode,
    verbose: u8,
    columns: u16,
    colored: bool,
    now: Option<Instant>,
) -> (Arc<Screen>, Buf) {
    let buf = Buf::default();

    let settings = Settings {
        mode,
        colored,
        stdout_colored: colored,
        stdout_is_terminal: true,
        verbose,
        size: Some((columns, 24)),
        now,
    };

    (Screen::new(settings, buf.clone(), buf.clone()), buf)
}

fn screen_with(mode: Mode, verbose: u8, columns: u16, colored: bool) -> (Arc<Screen>, Buf) {
    screen_at(mode, verbose, columns, colored, None)
}

/// What takes the place of the terminal on a thread.
#[derive(Clone)]
pub(super) struct Captured {
    pub(super) screen: Arc<Screen>,
    out: Buf,
    columns: u16,
}

impl Captured {
    /// The time stands still, so that what is shown is the same every time.
    fn new(mode: Mode, verbose: u8, columns: u16) -> Self {
        let (screen, out) = screen_at(mode, verbose, columns, false, Some(Instant::now()));

        Self {
            screen,
            out,
            columns,
        }
    }

    fn run<T>(&self, f: impl FnOnce() -> T) -> T {
        let _captured = enter_captured(Some(self.clone()));
        f()
    }

    async fn run_async<T>(&self, f: impl Future<Output = T>) -> T {
        let mut f = pin!(f);
        future::poll_fn(|cx| self.run(|| f.as_mut().poll(cx))).await
    }
}

thread_local! {
    static CAPTURED: RefCell<Option<Captured>> = const { RefCell::new(None) };
}

pub(super) fn captured() -> Option<Captured> {
    CAPTURED.with(|cell| cell.borrow().clone())
}

pub(super) struct CapturedGuard(Option<Captured>);

impl Drop for CapturedGuard {
    fn drop(&mut self) {
        CAPTURED.with(|cell| *cell.borrow_mut() = self.0.take());
    }
}

pub(super) fn enter_captured(captured: Option<Captured>) -> CapturedGuard {
    CapturedGuard(CAPTURED.with(|cell| cell.replace(captured)))
}

/// Run `f` as if without a terminal and with `--verbose` given `verbose` times,
/// returning what it shows: the lines of tasks, steps and commands, and
/// anything written with [`write_output`] and [`write_stderr`]. No time passes
/// in the meantime.
///
/// This goes for the current thread, for those which enter a task started while
/// `f` runs, and for what is wrapped with [`inherit`].
///
/// [`write_output`]: super::write_output
/// [`write_stderr`]: super::write_stderr
pub(crate) fn capture<T>(verbose: u8, f: impl FnOnce() -> T) -> (T, String) {
    let captured = Captured::new(Mode::Lines, verbose, 80);
    let result = captured.run(f);
    (result, captured.out.text())
}

/// Like [`capture`], but as if on a terminal which is `columns` wide, returning
/// what it ends up showing. See [`on_terminal`] for what it shows until then.
pub(crate) fn capture_live<T>(columns: u16, verbose: u8, f: impl FnOnce() -> T) -> (T, String) {
    let captured = Captured::new(Mode::Live, verbose, columns);
    let result = captured.run(f);
    (result, captured.out.terminal(usize::from(columns)))
}

/// What the terminal of [`capture_live`] shows right now, including what is
/// running.
pub(crate) fn on_terminal() -> String {
    let captured = captured().expect("not called within `capture_live`");
    // NB: Not every change is drawn right away.
    captured.screen.write(&[], &[]);
    captured.out.terminal(usize::from(captured.columns))
}

/// Like [`capture`], for a future.
pub(crate) async fn capture_async<T>(verbose: u8, f: impl Future<Output = T>) -> (T, String) {
    let captured = Captured::new(Mode::Lines, verbose, 80);
    let result = captured.run_async(f).await;
    (result, captured.out.text())
}

/// Like [`capture_live`], for a future.
#[cfg(unix)]
pub(crate) async fn capture_live_async<T>(
    columns: u16,
    verbose: u8,
    f: impl Future<Output = T>,
) -> (T, String) {
    let captured = Captured::new(Mode::Live, verbose, columns);
    let result = captured.run_async(f).await;
    (result, captured.out.terminal(usize::from(columns)))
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
        "         $ cargo publish\n\
         \x20        └ exit code 0 in 0.0s\n\
         log\n\
         out\n\
         err\n\
         ✓   0.0s publish\n"
    );

    assert!(captured().is_none());
}

#[test]
fn captures_what_a_terminal_shows() {
    let (during, after) = capture_live(40, 0, || {
        super::task("deploy", || {
            timed_step("stopping web", || {
                set_result("changed");
                Ok::<_, ()>(())
            })?;

            timed_step("uploading", || {
                for done in 1..=5 {
                    set_byte_progress(done * 1000, Some(5000));
                }

                set_step("a name which is too long to fit");
                let during = on_terminal();
                assert_eq!(on_terminal(), during);
                set_result("5.0 kB");
                Ok::<_, ()>(during)
            })
        })
    });

    assert_eq!(
        during.unwrap(),
        "✓   0.0s stopping web · changed\n\
         ▸   0.0s uploading 5.0 kB/5.0 kB · a n…\n\
         ⠋   0.0s deploy\n"
    );

    assert_eq!(
        after,
        "✓   0.0s stopping web · changed\n\
         ✓   0.0s uploading · 5.0 kB\n\
         ✓   0.0s deploy\n"
    );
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
    assert_eq!(text, "✓   0.0s fetch · got 12.3 MB\n");
}

fn screen(mode: Mode, verbose: u8) -> (Arc<Screen>, Buf) {
    screen_with(mode, verbose, 80, false)
}

fn plain(lines: &[Line]) -> Vec<String> {
    lines
        .iter()
        .map(|line| {
            let format = Format {
                colored: false,
                output: Output::Short,
            };

            let mut out = Vec::new();
            line.render(format, &mut out);
            String::from_utf8(out).unwrap().trim_end().to_owned()
        })
        .collect()
}

fn secs(secs: u64) -> Duration {
    Duration::from_secs(secs)
}

#[test]
fn lines_of_several_repos() {
    let start = Instant::now();
    let mut display = Display::new(1, String::from("upgrade"), 3, start);

    for repo in ["repos/alpha", "repos/b", "."] {
        display.align(repo);
    }

    let a = display.start_task("repos/alpha", start);
    let b = display.start_task("repos/b", start);

    let step_a = display.start_step(a, "cargo upgrade", start);
    let step_b = display.start_step(b, "reading manifests", start);

    display.get_mut(step_a).unwrap().detail = Some(String::from("updating index"));
    display.get_mut(step_b).unwrap().count = Some(Count::Items(2, 5));

    let now = start + secs(65);

    assert_eq!(
        plain(&display.render(now, 0, 80, 8)),
        [
            "▸  1m05s repos/alpha cargo upgrade · updating index",
            "▸  1m05s repos/b     reading manifests 2/5",
            "⠋  1m05s upgrade ──────────────────── 0/3",
        ]
    );

    display.get_mut(step_a).unwrap().result = Some(String::from("2 files changed"));

    assert_eq!(
        plain(&display.finish_step(step_a, true, None, now)),
        ["✓  1m05s repos/alpha cargo upgrade · 2 files changed"]
    );

    display
        .get_mut(step_b)
        .unwrap()
        .fail(String::from("exit code 101"), b"error: no\n\n  help\n");

    assert_eq!(
        plain(&display.finish_step(step_b, false, None, now)),
        [
            "✗  1m05s repos/b     reading manifests · exit code 101",
            "error: no",
            "",
            "  help",
        ]
    );

    assert_eq!(
        plain(&display.finish_task(b, false, false, now)),
        ["✗  1m05s repos/b     upgrade 1/3 · failed"]
    );

    assert_eq!(
        plain(&display.render(now, 1, 80, 8)),
        [
            "▸  1m05s repos/alpha",
            "⠙  1m05s upgrade ━━━━━━────────────── 1/3 · 1 failed",
        ]
    );

    assert_eq!(
        plain(&display.finish_task(a, true, false, now)),
        ["✓  1m05s repos/alpha upgrade 2/3"]
    );

    // Even the current directory is named among several.
    let c = display.start_task(".", now);
    let step = display.start_step(c, "building", now);

    assert_eq!(
        plain(&display.finish_step(step, true, Some(secs(3)), now)),
        ["✓   3.0s .           building"]
    );
}

#[test]
fn lines_of_one_project() {
    let start = Instant::now();
    let mut display = Display::new(1, String::from("install"), 1, start);
    let task = display.start_task(".", start);

    // There is nothing to say about it yet.
    assert_eq!(
        plain(&display.render(start, 0, 80, 8)),
        ["⠋   0.0s install"]
    );

    let step = display.start_step(task, "building", start);
    let part = display.start_step(step, "trug", start);
    let other = display.start_step(step, "cargo", start + secs(1));
    display.get_mut(part).unwrap().count = Some(Count::Bytes(1_500_000, Some(12_000_000)));

    let now = start + secs(4);

    assert_eq!(
        plain(&display.render(now, 0, 80, 8)),
        [
            "▸   4.0s building › trug 1.5 MB/12.0 MB",
            "▸   3.0s building › cargo",
            "⠋   4.0s install",
        ]
    );

    assert_eq!(
        plain(&display.finish_step(part, true, None, now)),
        ["✓   4.0s building › trug"]
    );

    // Whatever was still running in it is gone with it.
    assert_eq!(
        plain(&display.finish_step(step, false, None, now)),
        ["✗   4.0s building · failed"]
    );
    assert!(display.get_mut(other).is_none());

    assert_eq!(
        plain(&display.finish_task(task, false, false, now)),
        ["✗   4.0s install · failed"]
    );
}

#[test]
fn quick_steps_are_only_told_if_worth_it() {
    let now = Instant::now();
    let mut display = Display::new(1, String::from("check"), 1, now);
    let task = display.start_task(".", now);
    let took = Some(Duration::from_millis(99));

    let step = display.start_step(task, "reading", now);
    assert!(display.finish_step(step, true, took, now).is_empty());

    // Nor is the task, unless every one of them is to be told.
    let quiet = display.start_task(".", now);
    assert!(display.finish_task(quiet, true, false, now).is_empty());
    let told = display.start_task(".", now);
    assert_eq!(
        plain(&display.finish_task(told, true, true, now)),
        ["✓   0.0s check"]
    );

    let step = display.start_step(task, "reading", now);
    assert_eq!(
        plain(&display.finish_step(step, false, took, now)),
        ["✗   0.0s reading · failed"]
    );

    let step = display.start_step(task, "reading", now);
    display.get_mut(step).unwrap().result = Some(String::from("3 files"));
    assert_eq!(
        plain(&display.finish_step(step, true, took, now)),
        ["✓   0.0s reading · 3 files"]
    );
}

#[test]
fn narrow_terminals() {
    let now = Instant::now();
    let mut display = Display::new(1, String::from("upgrade"), 12, now);
    let long = "repos/some-organization/with-a-long-name";

    for repo in [long, "a"] {
        let task = display.start_task(repo, now);
        let step = display.start_step(task, "cargo upgrade", now);
        display.get_mut(step).unwrap().detail = Some(String::from("updating crates.io"));
    }

    assert_eq!(
        plain(&display.render(now, 0, 48, 8)),
        [
            "▸   0.0s …ith-a-long-name cargo upgrade · updat…",
            "▸   0.0s a                cargo upgrade · updat…",
            "⠋   0.0s upgrade ──────────────────── 0/12",
        ]
    );

    assert_eq!(
        plain(&display.render(now, 0, 28, 8))[2],
        "⠋   0.0s upgrade ────── 0/12"
    );

    assert_eq!(
        plain(&display.render(now, 0, 24, 8))[2],
        "⠋   0.0s upgrade 0/12"
    );

    for width in 1..60 {
        for line in display.render(now, 0, width, 8) {
            assert!(line.width() <= width, "{width}: {line:?}");
        }
    }

    // Only what doesn't fit is told as a number.
    let lines = plain(&display.render(now, 0, 48, 1));
    assert_eq!(lines[0], "         … and 2 more");
    assert_eq!(lines.len(), 2);
}

#[test]
fn what_tells_most_is_kept_if_narrow() {
    let start = Instant::now();
    let label = "cargo clippy --workspace --all-features --all-targets -- -D …";
    let mut display = Display::new(1, String::from(label), 12, start);
    let task = display.start_task("repos/a", start);
    let job = display.start_step(task, "ci / test (os=ubuntu-latest)", start);
    display.start_step(job, "cargo test", start);
    let failed = display.start_task("repos/b", start);
    display.finish_task(failed, false, false, start);

    assert_eq!(
        plain(&display.render(start, 0, 79, 8)),
        [
            "▸   0.0s repos/a ci / test (os=ubuntu-latest) › cargo test",
            "⠋   0.0s cargo clippy --workspace --all-features --all-targets… 1/12 · 1 failed",
        ]
    );

    assert_eq!(
        plain(&display.render(start, 0, 40, 8)),
        [
            "▸   0.0s repos/a …u-latest) › cargo test",
            "⠋   0.0s cargo clippy -… 1/12 · 1 failed",
        ]
    );

    assert_eq!(
        plain(&display.render(start, 0, 30, 8)),
        [
            "▸   0.0s repos/a cargo test",
            "⠋   0.0s cargo c… 1/12 · 1 fa…",
        ]
    );
}

#[test]
fn more_active_than_fits() {
    let now = Instant::now();
    let mut display = Display::new(1, String::from("Checking @outdated"), 10, now);

    for ok in [true, true, true, false] {
        let task = display.start_task("r", now);
        display.finish_task(task, ok, false, now);
    }

    for i in 0..5 {
        let task = display.start_task(&format!("repos/r{i}"), now);
        let node = display.get_mut(task).unwrap();

        match i {
            0 => node.detail = Some(String::from("checking Cargo.toml")),
            1 => node.count = Some(Count::Items(2, 5)),
            _ => {}
        }
    }

    assert_eq!(
        plain(&display.render(now, 0, 80, 3)),
        [
            "▸   0.0s repos/r0 checking Cargo.toml",
            "▸   0.0s repos/r1 2/5",
            "         … and 3 more",
            "⠋   0.0s Checking @outdated ━━━━━━━━──────────── 4/10 · 1 failed",
        ]
    );

    // All of them are shown if there is room for exactly as many.
    assert_eq!(display.render(now, 0, 80, 5).len(), 6);
    assert_eq!(display.render(now, 0, 80, 0).len(), 1);
}

#[test]
fn one_task_has_no_bar() {
    let now = Instant::now();
    let mut display = Display::new(1, String::from("install"), 1, now);
    let task = display.start_task(".", now);
    display.finish_task(task, false, false, now);

    assert_eq!(
        plain(&display.render(now, 0, 80, 8)),
        ["⠋   0.0s install 1 failed"]
    );
}

#[test]
fn truncation_goes_by_columns() {
    let truncate = |text: &str, max| {
        let mut line = Line::default();
        line.push(Style::Bold, "a ").push(Style::Plain, text);
        line.truncate(max);
        assert!(line.width() <= max);
        plain(&[line]).remove(0)
    };

    assert_eq!(truncate("hello", 7), "a hello");
    assert_eq!(truncate("hello", 6), "a hel…");
    assert_eq!(truncate("hello", 2), "a…");
    assert_eq!(truncate("hello", 1), "…");
    assert_eq!(truncate("hello", 0), "");
    // These are two columns each.
    assert_eq!(truncate("日本語", 8), "a 日本語");
    assert_eq!(truncate("日本語", 7), "a 日本…");
    assert_eq!(truncate("日本語", 6), "a 日…");
}

#[test]
fn live_lines_are_the_same_in_color() {
    let now = Instant::now();
    let mut display = Display::new(1, String::from("install"), 2, now);
    let task = display.start_task("repos/a", now);
    let step = display.start_step(task, "building", now);
    display.get_mut(step).unwrap().detail = Some(String::from("compiling syn"));
    display.get_mut(step).unwrap().count = Some(Count::Items(1, 2));

    for width in [80, 30, 12] {
        let lines = display.render(now, 0, width, 8);

        let colored = lines.iter().map(|line| {
            let format = Format {
                colored: true,
                output: Output::Short,
            };

            let mut out = Vec::new();
            line.render(format, &mut out);
            assert!(out.contains(&b'\x1b'));
            clean_output(&out, false, None).trim_end().to_owned()
        });

        assert_eq!(colored.collect::<Vec<_>>(), plain(&lines), "{width}");
    }
}

/// Everything a run leaves behind, with and without a terminal.
fn upgrade_two_repos(mode: Mode, verbose: u8, columns: u16) -> (Arc<Screen>, Buf) {
    let (screen, out) = screen_with(mode, verbose, columns, false);
    let progress = Progress::with_screen(&screen, "upgrade", 2);
    progress.align(["repos/alpha", "repos/b"]);

    for (repo, code) in [("repos/alpha", 0), ("repos/b", 101)] {
        let task = progress.start_task(repo);

        let result = {
            let _current = task.enter();

            timed_step("cargo upgrade", || {
                let log = CommandLog::start(1, None, || String::from("cargo upgrade"));
                set_step("updating index");
                log.output().write_all(b"Updating index\n").unwrap();
                log.finish_code(code);

                if code != 0 {
                    let output: &[u8] = if log.is_shown() {
                        b""
                    } else {
                        b"Updating index\n"
                    };
                    command_failed(format_args!("exit code {code}"), output);
                    return Err(());
                }

                set_result("1 file changed");
                Ok(())
            })
        };

        match result {
            Ok(()) => task.finish_ok(),
            Err(()) => task.finish_err(),
        }
    }

    progress.finish();
    (screen, out)
}

#[test]
fn the_same_is_left_behind_with_and_without_a_terminal() {
    let expected = "\
✓   0.0s repos/alpha cargo upgrade · 1 file changed
✓   0.0s repos/alpha upgrade 1/2
✗   0.0s repos/b     cargo upgrade · exit code 101
Updating index
✗   0.0s repos/b     upgrade 2/2 · failed
";

    let (_, out) = upgrade_two_repos(Mode::Lines, 0, 80);
    assert_eq!(out.text(), expected);

    for columns in [80, 60] {
        let (_, out) = upgrade_two_repos(Mode::Live, 0, columns);
        assert_eq!(out.terminal(columns.into()), expected);
    }
}

#[test]
fn verbose_shows_commands_in_place() {
    let expected = "         repos/alpha $ cargo upgrade
Updating index
         repos/alpha └ exit code 0 in 0.0s
✓   0.0s repos/alpha cargo upgrade · 1 file changed
✓   0.0s repos/alpha upgrade 1/2
         repos/b     $ cargo upgrade
Updating index
         repos/b     └ exit code 101 in 0.0s
✗   0.0s repos/b     cargo upgrade · exit code 101
✗   0.0s repos/b     upgrade 2/2 · failed
";

    let (_, out) = upgrade_two_repos(Mode::Lines, 1, 80);
    assert_eq!(out.text(), expected);

    let (_, out) = upgrade_two_repos(Mode::Live, 1, 80);
    assert_eq!(out.terminal(80), expected);
}

#[test]
fn lookups_need_more_verbose() {
    for (verbose, shown) in [(0, false), (1, false), (2, true)] {
        let (screen, out) = screen(Mode::Lines, verbose);
        let progress = Progress::with_screen(&screen, "check", 1);
        let task = progress.start_task(".");
        let _current = task.enter();

        let log = CommandLog::start(2, None, || String::from("git rev-parse HEAD"));
        assert_eq!(log.is_shown(), shown);
        assert_eq!(out.text().contains("git rev-parse"), shown);
    }
}

#[test]
fn nothing_is_drawn_while_suspended() {
    let (screen, out) = screen(Mode::Live, 0);
    let progress = Progress::with_screen(&screen, "deploy", 1);
    let task = progress.start_task(".");
    let _current = task.enter();

    _ = timed_step("checking access", || {
        assert!(out.terminal(80).contains("▸   0.0s checking access\n"));

        suspend_screen(&screen, || {
            assert_eq!(out.terminal(80), "");

            // Another one finishing first doesn't resume drawing.
            suspend_screen(&screen, || ());
            set_step("not drawn");
            screen.tick();
            assert_eq!(out.terminal(80), "");

            // While lines are still left behind.
            out.clone().write_all(b"Password: \n").unwrap();
            show_output(b"note\n");
            assert_eq!(out.terminal(80), "Password: \nnote\n");
        });

        assert!(out.terminal(80).contains("checking access · not drawn"));
        Ok::<_, ()>(())
    });
}

#[test]
fn fast_progress_is_not_drawn_every_time() {
    let (screen, out) = screen(Mode::Live, 0);
    let progress = Progress::with_screen(&screen, "fetch", 1);
    let task = progress.start_task(".");

    let drawn = || out.text().matches("\u{1b}[J").count();

    {
        let _current = task.enter();

        _ = timed_step("downloading", || {
            let started = Instant::now();
            let before = drawn();

            for done in 1..=10_000 {
                set_byte_progress(done * 1000, Some(10_000_000));
            }

            let drawn = drawn() - before;
            let most = started.elapsed().as_millis() as usize / 50 + 2;
            // NB: Ticks come on top, which are fewer.
            assert!(drawn <= most * 2, "{drawn} > {most} * 2");

            screen.tick();
            assert!(out.terminal(80).contains("downloading 10.0 MB/10.0 MB"));

            // Nothing is stale once anything else happens.
            set_byte_progress(1, None);
            show_output(b"note");
            assert!(out.terminal(80).contains("downloading 1 B"));

            clear_sub_progress();
            show_output(b"note");
            assert!(!out.terminal(80).contains("1 B"));
            Ok::<_, ()>(())
        });
    }
}

#[test]
fn steps_which_never_end_are_removed() {
    let (screen, out) = screen(Mode::Live, 0);
    let progress = Progress::with_screen(&screen, "sync", 1);
    let task = progress.start_task(".");

    let mut step = Box::pin(task.scope(timed_step_async("fetching", async {
        future::pending::<Result<(), ()>>().await
    })));

    let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
    assert!(step.as_mut().poll(&mut cx).is_pending());
    assert!(out.terminal(80).contains("fetching"));

    drop(step);
    assert!(!out.terminal(80).contains("fetching"));
}

#[test]
fn parts_reported_by_a_reader() {
    let (screen, out) = screen(Mode::Live, 0);
    let progress = Progress::with_screen(&screen, "install", 1);
    let task = progress.start_task(".");

    {
        let _current = task.enter();

        _ = timed_step("trug", || {
            let handle = TaskHandle::current();
            handle.start_sub_step("cargo");
            handle.clone().set_step("compiling syn");
            screen.tick();
            assert!(out.terminal(80).contains("trug › cargo · compiling syn"));
            handle.finish_sub_step("cargo", true, secs(62));
            handle.set_step("idle");
            screen.tick();
            assert!(out.terminal(80).contains("trug · idle"));
            handle.finish_sub_step("never-started", false, secs(1));
            Err::<(), _>(())
        });
    }

    task.finish_err();
    drop(progress);

    assert_eq!(
        out.terminal(80),
        "✓  1m02s trug › cargo\n\
         ✗   1.0s trug › never-started · failed\n\
         ✗   0.0s trug · failed\n\
         ✗   0.0s install · failed\n"
    );
}

#[test]
fn colors_only_add_to_the_text() {
    let (colored, out) = screen_with(Mode::Lines, 1, 80, true);
    let progress = Progress::with_screen(&colored, "upgrade", 2);
    let task = progress.start_task("a");

    {
        let _current = task.enter();
        show_output(b"\x1b[33mwarning\x1b[0m: \x1b[2Kunused\n");
        super::set_hint("try --force");
    }

    task.finish_err();

    assert_eq!(
        out.text(),
        "\x1b[33mwarning\x1b[0m: unused\x1b[0m\n\
         \x1b[1;31m✗\x1b[0m\x1b[90m   0.0s \x1b[0m\x1b[36ma\x1b[0m \x1b[1;31mupgrade\x1b[0m\
         \x1b[90m 1/2\x1b[0m\x1b[90m · \x1b[0m\x1b[1;31mfailed\x1b[0m\n\
         \x1b[1;34mHint:\x1b[0m try --force\n"
    );
}

#[test]
fn output_can_not_affect_the_terminal() {
    let clean = |text: &str| clean_output(text.as_bytes(), false, Some(2000));

    for (text, expected) in [
        ("\x1b[1;31merror\x1b[0m: no\r\n", "error: no"),
        ("\x1b[2J\x1b[5Agone\x07\0\x08", "gone"),
        (" 10%\r 50%\r100%\r", "100%"),
        ("a\tb", "a\tb"),
        // Links and titles, ended in each way there is or not at all.
        (
            "see \x1b]8;;https://example.com\x1b\\this\x1b]8;;\x07",
            "see this",
        ),
        ("\x1b]0;title\u{9c}a\x1bPdata\x1b[31mb", "ab"),
        ("a\x1b]0;title", "a"),
        // Character sets, such as by `tput sgr0`.
        ("a\x1b(B\x1b[mb", "ab"),
        ("\x1b7a\x1b8b\x1bc", "ab"),
        // The same as single characters.
        ("\u{9b}2Ja\u{9d}0;title\x07b\u{85}", "ab"),
        // Sequences which are cut off, or broken by another.
        ("a\x1b", "a"),
        ("a\x1b[3", "a"),
        ("a\x1b[3\x1b[2Jb", "ab"),
        ("a\x1b\x1b[2Jb", "ab"),
    ] {
        assert_eq!(clean(text), expected, "{text:?}");
    }

    let long = clean(&"x".repeat(5000));
    assert!(long.ends_with("x… (5000 bytes)"), "{long}");
}

#[test]
fn output_keeps_only_colors() {
    for (text, expected) in [
        ("\x1b[32mok\x1b[0m\x1b[K", "\x1b[32mok\x1b[0m"),
        ("\x1b[32mok\x1b[m", "\x1b[32mok\x1b[m"),
        ("\x1b[4:3mcurly\x1b[0m", "\x1b[4:3mcurly\x1b[0m"),
        ("a\x1b(B\x1b[mb", "a\x1b[mb"),
        ("\x1b]0;t\x1b[31mred", "\x1b[31mred"),
        // These end like a color, but change how keys are sent and move the
        // cursor.
        ("\x1b[>4;2ma", "a"),
        ("\x1b[\x1b8ma", "ma"),
        ("\x1b[\x085ma", "5ma"),
    ] {
        assert_eq!(
            clean_output(text.as_bytes(), true, None),
            expected,
            "{text:?}"
        );
    }
}

#[test]
fn text_stays_on_its_line() {
    let now = Instant::now();
    let mut display = Display::new(1, String::from("check"), 1, now);
    let task = display.start_task(".", now);
    display.get_mut(task).unwrap().detail = Some(String::from("a\nb\x1b[2J"));

    assert_eq!(plain(&display.render(now, 0, 80, 8))[0], "▸   0.0s a b [2J");
}

#[test]
fn amounts() {
    assert_eq!(format_duration(Duration::from_millis(250)), "0.2s");
    assert_eq!(format_duration(Duration::from_millis(59_990)), "59.9s");
    assert_eq!(format_duration(secs(65)), "1m05s");
    assert_eq!(format_duration(secs(3600 + 125)), "1h02m");

    assert_eq!(format_bytes(999), "999 B");
    assert_eq!(format_bytes(1_000), "1.0 kB");
    assert_eq!(format_bytes(999_999), "1.0 MB");
    assert_eq!(format_bytes(2_340_000_000), "2.3 GB");

    assert_eq!(shorten_start("repos/alpha", 11), "repos/alpha");
    assert_eq!(shorten_start("repos/alpha", 6), "…alpha");
}

#[test]
fn what_turns_live_progress_off() {
    assert_eq!(select_mode(false, false, false, true), Mode::Live);
    assert_eq!(select_mode(true, false, false, true), Mode::Lines);
    assert_eq!(select_mode(false, true, false, true), Mode::Lines);
    assert_eq!(select_mode(false, false, true, true), Mode::Lines);
    assert_eq!(select_mode(false, false, false, false), Mode::Lines);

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
fn lines_can_go_to_stdout() {
    for mode in [Mode::Lines, Mode::Live] {
        let (err, out) = (Buf::default(), Buf::default());

        let settings = Settings {
            mode,
            colored: true,
            stdout_colored: false,
            stdout_is_terminal: false,
            verbose: 1,
            size: Some((80, 24)),
            now: None,
        };

        let screen = Screen::new(settings, err.clone(), out.clone());
        screen.lines_to_stdout();

        let progress = Progress::with_screen(&screen, "run", 1);
        let task = progress.start_task("repos/a");

        {
            let _current = task.enter();
            let log = CommandLog::start(1, None, || String::from("git log"));
            log.output().write_all(b"commit\n").unwrap();
            log.finish_code(0);
            super::skip_step("clippy", "not on a tag");
        }

        task.finish_err();
        drop(progress);

        assert_eq!(
            out.text(),
            "         repos/a $ git log\n\
             commit\n\
             \x20        repos/a └ exit code 0 in 0.0s\n\
             ○        repos/a clippy · skipped: not on a tag\n\
             ✗   0.0s repos/a run · failed\n"
        );

        match mode {
            Mode::Live => assert!(err.text().ends_with("\x1b[J"), "{:?}", err.text()),
            _ => assert_eq!(err.text(), ""),
        }
    }
}

#[test]
fn what_is_drawn_is_gone_before_lines_go_to_stdout() {
    let (screen, both) = screen(Mode::Live, 0);
    screen.lines_to_stdout();

    let progress = Progress::with_screen(&screen, "run", 2);
    let task = progress.start_task("repos/a");
    let before = both.text().len();

    {
        let _current = task.enter();
        super::skip_step("test", "draft");
    }

    let text = both.text();
    let line = "○        repos/a test · skipped: draft\n";
    // Other than by a tick, nothing is written between these.
    assert!(
        text[before..].contains(&format!("\x1b[J{line}")),
        "{text:?}"
    );
    assert!(text[before..].contains(&format!("{line}▸   0.0s repos/a\n")));
}

#[test]
fn skipped_is_not_done() {
    let ((), text) = capture(0, || {
        super::lines_to_stdout();
        let progress = Progress::new("run", 3);
        progress.align(["a", "b"]);

        for (repo, run, result) in [("a", false, false), ("b", true, false), ("c", false, true)] {
            let task = progress.start_task(repo);

            {
                let _current = task.enter();

                _ = timed_step("ci", || {
                    super::skip_step("clippy", "incompatible with distro");
                    Ok::<_, ()>(())
                });

                super::skip_step("test", "draft");

                if run {
                    _ = timed_step("build", || Ok::<_, ()>(()));
                }

                if result {
                    set_result("nothing to do");
                }
            }

            task.finish_ok();
        }
    });

    assert_eq!(
        text,
        "\
○        a ci › clippy · skipped: incompatible with distro
○        a test · skipped: draft
○   0.0s a run 1/3 · skipped
○        b ci › clippy · skipped: incompatible with distro
○        b test · skipped: draft
✓   0.0s b run 2/3
○        c ci › clippy · skipped: incompatible with distro
○        c test · skipped: draft
✓   0.0s c run 3/3 · nothing to do
"
    );
}

#[test]
fn output_is_left_whole_on_stdout() {
    let long = "x".repeat(5000);
    let printed = format!("\x1b[31m{long}\x1b[0m\r\n 50%\r100%\t\x07\n\n").into_bytes();
    let printed = [&printed[..], b"\xff\xfe\n"].concat();

    for (terminal, expected) in [
        (
            false,
            [
                format!("\u{1b}[31m{long}\u{1b}[0m\r").into_bytes(),
                b" 50%\r100%\t\x07".to_vec(),
                b"".to_vec(),
                b"\xff\xfe".to_vec(),
            ],
        ),
        (
            true,
            [
                long.clone().into_bytes(),
                b"100%\t".to_vec(),
                b"".to_vec(),
                "\u{fffd}\u{fffd}".as_bytes().to_vec(),
            ],
        ),
    ] {
        let (err, out) = (Buf::default(), Buf::default());

        let settings = Settings {
            mode: Mode::Lines,
            colored: false,
            stdout_colored: false,
            stdout_is_terminal: terminal,
            verbose: 1,
            size: Some((80, 24)),
            now: None,
        };

        let screen = Screen::new(settings, err, out.clone());
        screen.lines_to_stdout();
        let progress = Progress::with_screen(&screen, "run", 1);
        let task = progress.start_task("a");
        let _current = task.enter();

        show_output(&printed);

        let mut all = Vec::new();

        for line in expected {
            all.extend_from_slice(&line);
            all.push(b'\n');
        }

        assert_eq!(*out.0.lock().unwrap(), all, "{terminal}");
    }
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
        "✓   0.0s copying › one · 2 files\n\
         ✗   0.0s copying · all of it · failed\n\
         ✗   0.0s deploy · failed\n"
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
        "✓   0.0s a fetching · got a\n\
         ✓   0.0s a sync 1/2\n\
         ✓   0.0s b fetching · got b\n\
         ✓   0.0s b sync 2/2\n"
    );
}

#[test]
fn command_on_another_host() {
    let (screen, out) = screen(Mode::Lines, 1);
    let progress = Progress::with_screen(&screen, "deploy", 1);
    let task = progress.start_task(".");

    {
        let _current = task.enter();
        let log = CommandLog::start(1, Some("moore"), || String::from("systemctl restart web"));
        log.output().write_all(b"one\ntwo").unwrap();
        log.finish_code(0);
    }

    drop(task);

    assert_eq!(
        out.text(),
        "         moore $ systemctl restart web\n\
         one\n\
         two\n\
         \x20        moore └ exit code 0 in 0.0s\n"
    );
}

#[test]
fn command_which_can_not_be_started() {
    let (result, text) = capture(1, || {
        crate::process::Command::new("kick-test-no-such-program").output()
    });

    assert!(result.is_err());

    let mut lines = text.lines();
    assert_eq!(lines.next(), Some("$ kick-test-no-such-program"));
    assert!(
        lines.next().unwrap().starts_with("└ not started: "),
        "{text}"
    );
    assert_eq!(lines.next(), None);
}

#[test]
fn attached_command_and_output_print_with_completion_line() {
    for mode in [Mode::Lines, Mode::Live] {
        let (screen, out) = screen(mode, 0);
        let progress = Progress::with_screen(&screen, "git status", 2);
        progress.align(["repos/a", "repos/long"]);

        let task_a = progress.start_task("repos/a");
        let task_b = progress.start_task("repos/long");

        {
            let _current = task_a.enter();
            super::attach_command(Some("Ubuntu (WSL)"), "git status");
            super::attach_output(b" M Cargo.toml\n\n?? notes.txt\n");
            super::set_completion(Some(String::from("Ubuntu (WSL) · exit code 0")));
        }

        {
            let _current = task_b.enter();
            super::attach_output(b"fatal: not a git repo\n");
            super::set_completion(Some(String::from("exit code 128")));
        }

        task_a.finish_ok();
        task_b.finish_err();
        progress.finish();

        let expected = "\
✓ 0.0s repos/a 1/2 · Ubuntu (WSL) · exit code 0
Ubuntu (WSL) $ git status
 M Cargo.toml

?? notes.txt
✗ 0.0s repos/long 2/2 · exit code 128
fatal: not a git repo
";

        match mode {
            Mode::Lines => assert_eq!(out.text(), expected),
            Mode::Live => assert_eq!(out.terminal(80), expected),
            Mode::Off => unreachable!(),
        }
    }
}
