//! Building a web frontend with [trug], which is what `trug` in the `[build]`
//! section configures.
//!
//! trug is run with `--message-format json`, which writes one JSON message per
//! line to stdout while the programs it runs write to stderr.
//!
//! [trug]: https://github.com/udoprog/trug

use std::fmt;
use std::io::{self, BufRead, BufReader, Write as _};
use std::path::Path;
use std::process::{ExitStatus, Stdio};
use std::sync::{Mutex, MutexGuard};
use std::thread;
use std::time::Duration;

use crate::error::{Context, Error, Message as ErrorMessage, Result};
use fanfare::{Scope, Step};
use musli::Decode;
use termcolor::WriteColor;

use crate::cargo::runner::{parse_cargo_status, strip_ansi};
use crate::config::Build;
use crate::process::CommandLog;
use crate::process::{Command, OsArg};
use crate::terminal;

use super::show;

/// The newest version of the message format which is understood.
const FORMAT: u32 = 1;

/// The command which builds the frontend, or `None` if trug is not used.
pub(crate) fn command(build: &Build, cargo_profile: &str) -> Option<Command> {
    let trug = build.trug.as_ref().filter(|t| t.enabled.unwrap_or(true))?;

    let mut command = Command::new("trug");
    command.arg("build");

    if trug.release.unwrap_or(cargo_profile != "dev") {
        command.arg("--release");
    }

    if let Some(config) = &trug.config {
        command.arg("--config");
        command.arg(config.as_str());
    }

    Some(command)
}

/// Build the frontend in the given directory.
pub(super) fn build(
    scope: &Scope,
    o: &mut dyn WriteColor,
    dry_run: bool,
    command: &mut Command,
    root: &Path,
) -> Result<()> {
    let repr = command.display().abbreviated().to_string();

    if dry_run {
        writeln!(o, "{repr}").context(ErrorMessage::WritingOutput)?;
        return Ok(());
    }

    let color = if terminal::is_stderr_colored() {
        "always"
    } else {
        "never"
    };

    command
        .args([
            OsArg::from("--message-format"),
            OsArg::from("json"),
            OsArg::from("--color"),
            OsArg::from(color),
        ])
        .current_dir(root);

    run(command, &Parts::new(scope), &repr)
}

/// The steps trug tells about, as parts of the build.
struct Parts {
    build: Scope,
    /// The part which is running, and its name.
    running: Mutex<Option<(String, Step)>>,
}

impl Parts {
    fn new(build: &Scope) -> Self {
        Self {
            build: build.clone(),
            running: Mutex::new(None),
        }
    }

    fn running(&self) -> MutexGuard<'_, Option<(String, Step)>> {
        self.running.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Say what the part which is running is on, or else the build.
    fn activity(&self, activity: impl fmt::Display) {
        let activity = terminal::hide(activity);

        match &*self.running() {
            Some((_, step)) => step.activity(activity),
            None => self.build.activity(activity),
        }
    }

    /// Start a part, which takes the place of any other.
    fn start(&self, name: &str) {
        let step = self.build.step(name);
        let previous = self.running().replace((name.to_owned(), step));
        drop(previous);
    }

    /// End a part which took the given time.
    fn finish(&self, name: &str, ok: bool, took: Duration) {
        let running = self.running().take_if(|(n, _)| n == name);

        let step = match running {
            Some((_, step)) => step,
            None => self.build.step(name),
        };

        let step = step.took(took);

        if ok {
            step.ok();
        } else {
            step.fail();
        }
    }
}

fn run(command: &mut Command, parts: &Parts, repr: &str) -> Result<()> {
    command.stdout(Stdio::piped()).stderr(Stdio::piped());

    let mut child = command.spawn(&parts.build).map_err(missing)?;
    let stdout = child.stdout()?;
    let stderr = child.stderr()?;
    let log = child.log().clone();

    read_output(stdout, stderr, || child.wait(), parts, &log, repr)
}

/// Follow a build through its output, calling `wait` for its status once both
/// streams have ended.
fn read_output(
    stdout: impl io::Read,
    stderr: impl io::Read + Send,
    wait: impl FnOnce() -> Result<ExitStatus>,
    parts: &Parts,
    log: &CommandLog,
    repr: &str,
) -> Result<()> {
    let mut reader = Reader::default();

    // NB: Both pipes are drained at once, since trug stalls if either fills up.
    let (stdout, stderr) = thread::scope(|scope| {
        let stderr = scope.spawn(|| each_line(stderr, |line| stderr_line(parts, log, line)));

        let stdout = each_line(stdout, |line| {
            if let Some(event) = reader.line(line) {
                apply(parts, log, event);
            }
        });

        let stderr = stderr
            .join()
            .unwrap_or_else(|_| Err(io::Error::other("stderr reader panicked")));

        (stdout, stderr)
    });

    let status = wait()?;
    stdout.context(ErrorMessage::ReadingCommandOutput)?;
    stderr.context(ErrorMessage::ReadingCommandOutput)?;

    // NB: Held back until stderr is drained, so that it ends up below the
    // diagnostics which explain it.
    if let Some((step, took)) = reader.failed_step {
        parts.finish(&step, false, took);
    }

    if let Some(message) = reader.error {
        let message = terminal::hide(message);
        return Err(ErrorMessage::TrugError { message }.into());
    }

    if !status.success() {
        return Err(ErrorMessage::TrugCommandFailed {
            status: status.to_string(),
            command: repr.to_owned(),
            never_started: !reader.started,
        }
        .into());
    }

    if let Some(summary) = reader.summary {
        parts.build.result(summary);
    }

    Ok(())
}

/// Explain how to get trug if that is why it could not be started.
fn missing(error: Error) -> Error {
    let not_found = error
        .root_cause()
        .downcast_ref::<io::Error>()
        .is_some_and(|e| e.kind() == io::ErrorKind::NotFound);

    if !not_found {
        return error;
    }

    Error::from(ErrorMessage::MissingTrug)
}

fn each_line(read: impl io::Read, mut f: impl FnMut(&str)) -> io::Result<()> {
    let mut read = BufReader::new(read);
    let mut buf = Vec::new();

    loop {
        buf.clear();

        if read.read_until(b'\n', &mut buf)? == 0 {
            return Ok(());
        }

        f(String::from_utf8_lossy(&buf).trim_end_matches(['\r', '\n']));
    }
}

/// Handle a line written by one of the programs trug runs, where what cargo is
/// up to is only shown as it happens in the live display.
fn stderr_line(parts: &Parts, log: &CommandLog, line: &str) {
    if let Some(status) = parse_cargo_status(strip_ansi(line).trim()) {
        parts.activity(status);

        if terminal::is_live() && !log.is_shown() {
            return;
        }
    }

    print(parts, log, line);
}

fn print(parts: &Parts, log: &CommandLog, line: &str) {
    if log.is_shown() {
        _ = log.output().write_all(line.as_bytes());
    } else {
        show(&parts.build, line.as_bytes());
    }
}

fn apply(parts: &Parts, log: &CommandLog, event: Event) {
    match event {
        Event::Started(step) => parts.start(&step),
        Event::Finished(step, took) => parts.finish(&step, true, took),
        Event::Detail(detail) => parts.activity(detail),
        // NB: What a part was on is shown until the next or until it ends.
        Event::Idle => {}
        Event::Line(line) => print(parts, log, &line),
        Event::Warning(message) => print_diagnostic(parts, log, "warning", "\x1b[1;33m", &message),
        Event::Error(message) => print_diagnostic(parts, log, "error", "\x1b[1;31m", &message),
    }
}

fn print_diagnostic(parts: &Parts, log: &CommandLog, level: &str, color: &str, message: &str) {
    if terminal::is_stderr_colored() {
        print(parts, log, &format!("{color}{level}\x1b[0m: {message}"));
    } else {
        print(parts, log, &format!("{level}: {message}"));
    }
}

/// What a message means to the user.
#[derive(Debug, PartialEq, Eq)]
enum Event {
    Started(String),
    Finished(String, Duration),
    /// What the current step is doing.
    Detail(String),
    /// What the current step was doing is done.
    Idle,
    /// A line to print as it is.
    Line(String),
    Warning(String),
    Error(String),
}

/// Reads the messages of a build.
#[derive(Default)]
struct Reader {
    /// Whether any message has been read.
    started: bool,
    failed_step: Option<(String, Duration)>,
    /// The error the build ended with.
    error: Option<String>,
    /// What was built, once the build is done.
    summary: Option<String>,
}

#[derive(Decode)]
#[musli(Text)]
struct Reason {
    reason: String,
}

/// The fields used of every message.
#[derive(Decode)]
#[musli(Text)]
struct Message {
    #[musli(default)]
    format: u32,
    #[musli(default)]
    step: String,
    #[musli(default)]
    took_ms: u64,
    #[musli(default)]
    name: String,
    #[musli(default)]
    version: String,
    #[musli(default)]
    done: u64,
    #[musli(default)]
    total: Option<u64>,
    // NB: The message of a diagnostic includes its location.
    #[musli(default)]
    message: String,
    #[musli(default)]
    outputs: Vec<Output>,
}

#[derive(Decode)]
#[musli(Text)]
struct Output {
    #[musli(default)]
    kind: String,
    #[musli(default)]
    size: u64,
}

impl Reader {
    fn line(&mut self, line: &str) -> Option<Event> {
        if line.trim().is_empty() {
            return None;
        }

        // NB: The reason is decoded on its own, since a message which isn't
        // known might use the same fields for something else.
        let Ok(Reason { reason }) = musli::json::from_str(line) else {
            return Some(Event::Line(line.to_owned()));
        };

        self.started = true;

        if !matches!(
            reason.as_str(),
            "trug_version"
                | "step_started"
                | "step_finished"
                | "step_failed"
                | "download_started"
                | "download_progress"
                | "download_finished"
                | "download_failed"
                | "tool"
                | "installing"
                | "warning"
                | "error"
                | "info"
                | "build_finished"
                | "build_failed"
        ) {
            tracing::debug!("{}", terminal::hide(line));
            return None;
        }

        let m: Message = match musli::json::from_str(line) {
            Ok(message) => message,
            Err(error) => {
                tracing::debug!("{error}: {}", terminal::hide(line));
                return None;
            }
        };

        let took = Duration::from_millis(m.took_ms);

        match reason.as_str() {
            "trug_version" if m.format > FORMAT => Some(Event::Warning(format!(
                "trug {} writes messages in format {}, but kick only knows format {FORMAT}, so some of its output might be missing",
                m.version, m.format
            ))),
            "step_started" => Some(Event::Started(m.step)),
            "step_finished" => Some(Event::Finished(m.step, took)),
            "step_failed" => {
                self.failed_step = Some((m.step, took));
                None
            }
            "download_started" => Some(Event::Detail(format!(
                "downloading {} {}",
                m.name, m.version
            ))),
            "download_progress" => {
                let done = size(m.done);

                let progress = match m.total {
                    Some(total) => format!("{done} of {}", size(total)),
                    None => done,
                };

                Some(Event::Detail(format!(
                    "downloading {} ({progress})",
                    m.name
                )))
            }
            "download_finished" => Some(Event::Line(format!(
                "  downloaded {} {}",
                m.name, m.version
            ))),
            // NB: A tool which had to be downloaded or installed is ready, or it
            // failed and an error or warning says why.
            "tool" | "download_failed" => Some(Event::Idle),
            "installing" => Some(Event::Detail(format!(
                "installing {} {}",
                m.name, m.version
            ))),
            "warning" => Some(Event::Warning(m.message)),
            "error" => Some(Event::Error(m.message)),
            "info" => Some(Event::Line(format!("  {}", m.message))),
            "build_finished" => {
                self.summary = summary(&m.outputs);
                None
            }
            "build_failed" => {
                self.error = Some(m.message);
                None
            }
            _ => None,
        }
    }
}

/// Summarize what was built, such as `dist: wasm 1.2 MB, css 14.1 kB`.
fn summary(outputs: &[Output]) -> Option<String> {
    let sizes = ["wasm", "js", "css", "assets"]
        .into_iter()
        .filter_map(|kind| {
            let total = outputs
                .iter()
                .filter(|o| o.kind == kind)
                .map(|o| o.size)
                .reduce(u64::saturating_add)?;

            Some(format!("{kind} {}", size(total)))
        })
        .collect::<Vec<_>>();

    (!sizes.is_empty()).then(|| format!("dist: {}", sizes.join(", ")))
}

fn size(bytes: u64) -> String {
    match bytes {
        0..1_000 => format!("{bytes} B"),
        1_000..1_000_000 => format!("{:.1} kB", bytes as f64 / 1e3),
        _ => format!("{:.1} MB", bytes as f64 / 1e6),
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use relative_path::RelativePathBuf;

    use crate::config::{Build, Trug};

    use super::{Event, Reader, command, size};

    const SUCCESS: &str = r#"
{"reason":"trug_version","format":1,"version":"0.4.1","command":"build"}
{"reason":"step_started","step":"styles","child_output":false}
{"reason":"warning","message":"careful\n    style/app.scss 1:1  root stylesheet","location":{"file":"style/app.scss","line":1,"column":1}}
{"reason":"step_finished","step":"styles","took_ms":0}
{"reason":"step_started","step":"cargo","child_output":true}
{"reason":"command","command":"cargo build --target wasm32-unknown-unknown --release"}
{"reason":"step_finished","step":"cargo","took_ms":4643}
{"reason":"step_started","step":"wasm-bindgen","child_output":false}
{"reason":"download_started","name":"wasm-bindgen","version":"0.2.130"}
{"reason":"download_progress","name":"wasm-bindgen","done":1048576,"total":4194304}
{"reason":"download_progress","name":"wasm-bindgen","done":2048,"total":null}
{"reason":"download_finished","name":"wasm-bindgen","version":"0.2.130"}
{"reason":"tool","name":"wasm-bindgen","path":"/cache/trug/wasm-bindgen/0.2.130/bin/wasm-bindgen"}
{"reason":"step_finished","step":"wasm-bindgen","took_ms":4}
{"reason":"build_finished","success":true,"release":true,"took_ms":4820,"dist":"/app/dist","outputs":[{"path":"app-d98c52920bd2f5ac.css","kind":"css","size":20,"gzip_size":40,"files":null},{"path":"scratch_bg-b417aa7182145a1d.wasm","kind":"wasm","size":17145,"gzip_size":7857,"files":null},{"path":"scratch-5d4762dc4c80fa0f.js","kind":"js","size":5092,"gzip_size":1512,"files":null},{"path":"index.html","kind":"html","size":461,"gzip_size":284,"files":null}],"stylesheets":[{"source":"style/app.scss","size":20,"pruned_classes":[],"pruned_rules":0,"pruned_bytes":0}],"modules":[],"wasm_opt":"ran","wasm_unoptimized":25246,"reused":[]}
"#;

    const FAILURE: &str = r#"
{"reason":"trug_version","format":1,"version":"0.4.1","command":"build"}
{"reason":"step_started","step":"styles","child_output":false}
{"reason":"step_failed","step":"styles","took_ms":70}
{"reason":"build_failed","success":false,"message":"/app/style/app.scss: Undefined variable.\n  ╷\n3 │ .b { color: $x; }\n  │             ^^\n  ╵\n  style/app.scss 3:13  root stylesheet","location":{"file":"style/app.scss","line":3,"column":13}}
"#;

    fn read(lines: &str) -> (Reader, Vec<Event>) {
        let mut reader = Reader::default();
        let events = lines.lines().filter_map(|line| reader.line(line)).collect();
        (reader, events)
    }

    fn line(command: Option<crate::process::Command>) -> Option<String> {
        command.map(|c| c.display().to_string())
    }

    #[test]
    fn command_line() {
        let build = |trug| Build {
            trug,
            ..Build::default()
        };

        assert_eq!(line(command(&build(None), "release")), None);

        let off = Trug {
            enabled: Some(false),
            release: Some(true),
            ..Trug::default()
        };
        assert_eq!(line(command(&build(Some(off)), "release")), None);

        let on = build(Some(Trug::default()));

        for (profile, expected) in [
            ("release", "trug build --release"),
            ("release-lto", "trug build --release"),
            ("dev", "trug build"),
        ] {
            assert_eq!(line(command(&on, profile)).as_deref(), Some(expected));
        }

        let configured = build(Some(Trug {
            enabled: None,
            config: Some(RelativePathBuf::from("web/Trug.toml")),
            release: Some(false),
        }));

        assert_eq!(
            line(command(&configured, "release")).as_deref(),
            Some("trug build --config web/Trug.toml")
        );
    }

    #[test]
    fn success() {
        let (reader, events) = read(SUCCESS);

        assert_eq!(
            events,
            [
                Event::Started("styles".into()),
                Event::Warning("careful\n    style/app.scss 1:1  root stylesheet".into()),
                Event::Finished("styles".into(), Duration::ZERO),
                Event::Started("cargo".into()),
                Event::Finished("cargo".into(), Duration::from_millis(4643)),
                Event::Started("wasm-bindgen".into()),
                Event::Detail("downloading wasm-bindgen 0.2.130".into()),
                Event::Detail("downloading wasm-bindgen (1.0 MB of 4.2 MB)".into()),
                Event::Detail("downloading wasm-bindgen (2.0 kB)".into()),
                Event::Line("  downloaded wasm-bindgen 0.2.130".into()),
                Event::Idle,
                Event::Finished("wasm-bindgen".into(), Duration::from_millis(4)),
            ]
        );

        assert_eq!(
            reader.summary.as_deref(),
            Some("dist: wasm 17.1 kB, js 5.1 kB, css 20 B")
        );
        assert_eq!(reader.error, None);
        assert_eq!(reader.failed_step, None);
    }

    #[test]
    fn failure() {
        let (reader, events) = read(FAILURE);
        assert_eq!(events, [Event::Started("styles".into())]);

        let error = reader.error.unwrap();
        assert!(error.contains("Undefined variable.\n"), "{error}");
        assert!(error.contains("style/app.scss 3:13"), "{error}");
        assert_eq!(
            reader.failed_step,
            Some(("styles".into(), Duration::from_millis(70)))
        );
        assert_eq!(reader.summary, None);
    }

    #[test]
    fn unknown_messages_and_fields_are_ignored() {
        let (_, events) = read(concat!(
            r#"{"reason":"telepathy","step":{"nested":[1]},"message":5}"#,
            "\n",
            r#"{"reason":"step_started","step":"cargo","mood":{"good":true}}"#,
        ));

        assert_eq!(events, [Event::Started("cargo".into())]);
    }

    #[test]
    fn other_lines_are_passed_through() {
        let (reader, events) = read("hello from a hook\n\n{\"not\": \"ours\"}\n{\"reason\":");

        assert_eq!(
            events,
            [
                Event::Line("hello from a hook".into()),
                Event::Line("{\"not\": \"ours\"}".into()),
                Event::Line("{\"reason\":".into()),
            ]
        );
        assert!(!reader.started);
    }

    #[test]
    fn newer_format_warns_and_carries_on() {
        let (_, events) = read(concat!(
            r#"{"reason":"trug_version","format":2,"version":"1.0.0","command":"build"}"#,
            "\n",
            r#"{"reason":"step_started","step":"cargo"}"#,
        ));

        let [Event::Warning(warning), Event::Started(step)] = &events[..] else {
            panic!("{events:?}");
        };

        assert!(warning.contains("trug 1.0.0"), "{warning}");
        assert!(warning.contains("format 2"), "{warning}");
        assert_eq!(step, "cargo");
    }

    #[test]
    fn sizes() {
        assert_eq!(size(999), "999 B");
        assert_eq!(size(1_500), "1.5 kB");
        assert_eq!(size(2_340_000), "2.3 MB");
    }

    #[cfg(unix)]
    mod run {
        use std::io::{self, Read, Write};
        use std::os::unix::process::ExitStatusExt;
        use std::process::ExitStatus;
        use std::thread;

        use fanfare::testing::Recorder;

        use crate::process::Command;
        use crate::process::CommandLog;
        use crate::rstr::Secrets;
        use crate::terminal;

        use super::super::{Parts, read_output};

        fn read(
            stdout: impl Read,
            stderr: impl Read + Send,
            code: i32,
        ) -> crate::error::Result<()> {
            let wait = || Ok(ExitStatus::from_raw(code << 8));

            read_output(
                stdout,
                stderr,
                wait,
                &Parts::new(&Recorder::new()),
                &CommandLog::default(),
                "trug build",
            )
        }

        #[test]
        fn failure_is_the_message() {
            let stdout = r#"{"reason":"build_failed","message":"no such thing"}"#;

            assert_eq!(
                read(stdout.as_bytes(), &b"diagnostics\n"[..], 1)
                    .unwrap_err()
                    .to_string(),
                "trug build failed: no such thing"
            );
        }

        #[test]
        fn secrets_are_hidden() {
            let stdout = concat!(
                "hook hunter2\n",
                r#"{"reason":"warning","message":"careful hunter2"}"#,
                "\n",
                r#"{"reason":"build_failed","message":"bad hunter2"}"#,
            );

            for verbose in [0, 1] {
                let (error, shown) = terminal::capture(verbose, |scope| {
                    let mut secrets = Secrets::default();
                    secrets.insert("hunter2");
                    terminal::add_secrets(&secrets);

                    let build = scope.step("build");
                    let log = CommandLog::start_by_level(&build, 1, None, || "trug build".into());
                    let wait = || Ok(ExitStatus::from_raw(1 << 8));
                    let parts = Parts::new(&build);
                    let stdout = stdout.as_bytes();

                    let error = read_output(stdout, io::empty(), wait, &parts, &log, "trug build")
                        .unwrap_err()
                        .to_string();

                    build.fail();
                    error
                });

                assert_eq!(error, "trug build failed: bad ***");

                let shown = shown.to_string();
                assert!(!shown.contains("hunter2"), "{shown}");
                assert!(shown.contains("hook ***"), "{shown}");
                assert!(shown.contains("careful ***"), "{shown}");
            }
        }

        #[test]
        fn failure_without_messages_mentions_the_version() {
            let error = read(io::empty(), io::empty(), 2).unwrap_err();
            let hints = error.hints().join("\n");
            assert!(hints.contains("trug 0.4.0"), "{error} (hints: {hints})");

            let stdout = r#"{"reason":"trug_version","format":1}"#;
            let error = read(stdout.as_bytes(), io::empty(), 2).unwrap_err();
            let hints = error.hints().join("\n");
            assert!(!hints.contains("trug 0.4.0"), "{error} (hints: {hints})");
        }

        /// More than a pipe holds is written to each of them in turn.
        #[test]
        fn neither_pipe_stalls() {
            const STDOUT: &[u8] = b"{\"reason\":\"unknown\",\"padding\":\"0123456789012345678901234567890123456789\"}\n";
            const STDERR: &[u8] =
                b"   Compiling padding v0.1.0 (/0123456789012345678901234567890123456789)\n";

            let (stdout, mut stdout_writer) = io::pipe().unwrap();
            let (stderr, mut stderr_writer) = io::pipe().unwrap();

            let writer = thread::spawn(move || {
                for _ in 0..3000 {
                    stdout_writer.write_all(STDOUT).unwrap();
                    stderr_writer.write_all(STDERR).unwrap();
                }
            });

            read(stdout, stderr, 0).unwrap();
            writer.join().unwrap();
        }

        #[test]
        fn missing_trug_says_what_to_install() {
            let mut command = Command::new("kick-test-no-such-trug");
            let error =
                super::super::run(&mut command, &Parts::new(&Recorder::new()), "trug build")
                    .unwrap_err();
            let hints = error.hints().join("\n");
            assert!(
                hints.contains("cargo install trug"),
                "{error} (hints: {hints})"
            );
        }
    }
}
