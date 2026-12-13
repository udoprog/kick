//! Following the script which applies a deployment as it runs.
//!
//! The script reports each command as it starts and ends on its stdout, mixed
//! with whatever the commands print. [`Decoder`] tells the two apart, and
//! [`Report`] writes what is shown to the user.

use std::io::Write as _;
use std::ops::ControlFlow;
use std::process::ExitStatus;
use std::sync::Mutex;

use anyhow::{Result, bail};
use bstr::ByteSlice;

use super::steps::{Action, Steps};

/// What lines with events start with.
///
/// This is random, so that nothing a command prints is taken for an event.
pub(super) struct Marker(String);

impl Marker {
    pub(super) fn random() -> Self {
        Self::new(rand::random())
    }

    pub(super) fn new(id: u128) -> Self {
        Self(format!("kick-{id:032x}"))
    }

    pub(super) fn split(&self) -> (&str, &str) {
        self.0.split_at_checked(16).unwrap_or((&self.0, ""))
    }
}

/// Something which happened while the script runs.
///
/// Commands are identified by the index of their step and their index in it.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Event {
    /// A command printed something.
    Output(Vec<u8>),
    Started {
        step: usize,
        command: usize,
    },
    Ended {
        step: usize,
        command: usize,
        code: i32,
    },
    /// The script is over.
    Exited {
        code: i32,
    },
}

impl Event {
    fn parse(line: &str) -> Option<Self> {
        let parts = line.split(' ').collect::<Vec<_>>();

        Some(match parts[..] {
            ["start", step, command] => Event::Started {
                step: step.parse().ok()?,
                command: command.parse().ok()?,
            },
            ["end", step, command, code] => Event::Ended {
                step: step.parse().ok()?,
                command: command.parse().ok()?,
                code: code.parse().ok()?,
            },
            ["exit", code] => Event::Exited {
                code: code.parse().ok()?,
            },
            _ => return None,
        })
    }
}

/// Splits the stdout of the script into events.
struct Decoder {
    /// The marker and the space which follows it.
    marker: Vec<u8>,
    /// What might turn out to be an event once there is more of it.
    pending: Vec<u8>,
}

impl Decoder {
    fn new(marker: &Marker) -> Self {
        Self {
            marker: format!("{} ", marker.0).into_bytes(),
            pending: Vec::new(),
        }
    }

    fn feed(&mut self, bytes: &[u8]) -> Vec<Event> {
        let mut events = Vec::new();

        self.pending.extend_from_slice(bytes);
        let pending = std::mem::take(&mut self.pending);
        let mut rest = &pending[..];

        // NB: A command might not end what it prints with a newline, so the
        // marker can be anywhere in a line.
        while let Some((before, after)) = rest.split_once_str(&self.marker) {
            let Some((line, after)) = after.split_once_str("\n") else {
                self.pending = rest.to_vec();
                return events;
            };

            push_output(&mut events, before);

            match line.to_str().ok().and_then(Event::parse) {
                Some(event) => events.push(event),
                None => push_output(&mut events, line),
            }

            rest = after;
        }

        // NB: Anything which can't be the start of a marker is let through
        // right away, since it might be a prompt.
        let output = (1..self.marker.len())
            .rev()
            .filter_map(|n| rest.strip_suffix(self.marker.get(..n)?))
            .next()
            .unwrap_or(rest);

        self.pending = rest.strip_prefix(output).unwrap_or_default().to_vec();
        push_output(&mut events, output);
        events
    }

    /// What is left once there is nothing more to feed.
    fn finish(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.pending)
    }
}

fn push_output(events: &mut Vec<Event>, output: &[u8]) {
    if !output.is_empty() {
        events.push(Event::Output(output.to_vec()));
    }
}

/// Where the report and what the commands print goes.
///
/// While the TUI is drawing it is captured, to be shown only if the deployment
/// fails. Failing to write is ignored, since it is no reason to abandon a
/// deployment half way through.
pub(super) struct Console {
    captured: Option<Mutex<Vec<u8>>>,
}

impl Console {
    pub(super) fn new(capture: bool) -> Self {
        Self {
            captured: capture.then(Mutex::default),
        }
    }

    pub(super) fn is_captured(&self) -> bool {
        self.captured.is_some()
    }

    pub(super) fn stdout(&self, bytes: &[u8]) {
        if !self.capture(bytes) {
            let mut out = std::io::stdout().lock();
            let _ = out.write_all(bytes);
            let _ = out.flush();
        }
    }

    pub(super) fn stderr(&self, bytes: &[u8]) {
        if !self.capture(bytes) {
            let _ = std::io::stderr().lock().write_all(bytes);
        }
    }

    fn capture(&self, bytes: &[u8]) -> bool {
        let Some(captured) = &self.captured else {
            return false;
        };

        let mut captured = captured.lock().unwrap_or_else(|e| e.into_inner());
        captured.extend_from_slice(bytes);
        true
    }

    /// Take what has been captured.
    pub(super) fn take(&self) -> Vec<u8> {
        self.captured.as_ref().map_or_else(Vec::new, |captured| {
            std::mem::take(&mut *captured.lock().unwrap_or_else(|e| e.into_inner()))
        })
    }
}

/// Reports on the steps of a deployment as they are carried out.
pub(super) struct Report<'a> {
    steps: &'a Steps,
    console: &'a Console,
    decoder: Decoder,
    /// The first step which hasn't been reported on.
    next: usize,
    /// The step and command which is running.
    running: Option<(usize, usize)>,
    /// How many commands have succeeded.
    succeeded: usize,
    /// The step which failed, and the exit code it failed with.
    failed: Option<(usize, i32)>,
    /// Whether the last thing printed left a line unfinished.
    unfinished: bool,
}

impl<'a> Report<'a> {
    pub(super) fn new(steps: &'a Steps, console: &'a Console, marker: &Marker) -> Self {
        Self {
            steps,
            console,
            decoder: Decoder::new(marker),
            next: 0,
            running: None,
            succeeded: 0,
            failed: None,
            unfinished: false,
        }
    }

    /// Feed what the script prints on stdout, which breaks once the script is
    /// over.
    ///
    /// Something a command left running in the background can hold on to its
    /// stdout, so there might be no end to it.
    pub(super) fn feed(&mut self, bytes: &[u8]) -> ControlFlow<()> {
        for event in self.decoder.feed(bytes) {
            self.event(event)?;
        }

        ControlFlow::Continue(())
    }

    fn event(&mut self, event: Event) -> ControlFlow<()> {
        match event {
            Event::Output(output) => self.output(&output),
            Event::Started { step, command } => {
                self.running = Some((step, command));

                if command == 0 {
                    self.keep(step);
                    self.line(self.action(step).and_then(Action::before));
                }
            }
            Event::Ended {
                step,
                command,
                code,
            } => {
                self.ended(step, command, code);

                if code != 0 {
                    self.line(self.action(step).and_then(Action::failed));
                }
            }
            Event::Exited { code } => {
                if let Some((step, command)) = self.running {
                    self.ended(step, command, code);
                }

                return ControlFlow::Break(());
            }
        }

        ControlFlow::Continue(())
    }

    fn ended(&mut self, step: usize, command: usize, code: i32) {
        self.running = None;

        if code != 0 {
            self.failed = Some((step, code));
            return;
        }

        self.succeeded = self.succeeded.saturating_add(1);

        let commands = self.steps.steps.get(step).map_or(0, |s| s.commands.len());

        if command.saturating_add(1) == commands {
            self.line(self.action(step).and_then(Action::after));
            self.next = step.saturating_add(1);
        }
    }

    /// Report on the steps without commands ahead of `end`.
    fn keep(&mut self, end: usize) {
        for step in self.next..end {
            self.line(self.action(step).and_then(Action::after));
        }

        self.next = self.next.max(end);
    }

    fn action(&self, step: usize) -> Option<&'a Action> {
        Some(&self.steps.steps.get(step)?.action)
    }

    fn line(&mut self, line: Option<String>) {
        let Some(line) = line else {
            return;
        };

        let newline = if self.unfinished { "\n" } else { "" };
        self.output(format!("{newline}{line}\n").as_bytes());
    }

    /// Print something, which is an error once a command has failed.
    fn output(&mut self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }

        self.unfinished = !bytes.ends_with(b"\n");

        if self.failed.is_some() {
            self.console.stderr(bytes);
        } else {
            self.console.stdout(bytes);
        }
    }

    /// Finish the report once the script has exited, which fails unless every
    /// step has been carried out.
    pub(super) fn finish(mut self, status: ExitStatus, repr: &str) -> Result<()> {
        let rest = self.decoder.finish();
        self.output(&rest);

        // NB: The script didn't get to say how it ended, such as when the
        // connection was lost.
        if let (Some((step, command)), Some(code)) = (self.running, status.code())
            && code != 0
        {
            self.ended(step, command, code);
        }

        if let Some((step, code)) = self.failed {
            self.line(
                self.action(step)
                    .map(|action| format!("kick: failed while {action} (exit {code})")),
            );
        }

        if !status.success() {
            bail!("Command failed with {status}: {repr}");
        }

        // NB: A configured command can end the script early by exiting
        // successfully.
        if self.succeeded != self.steps.commands().count() {
            let mut rest = self.steps.steps.iter().skip(self.next);

            match rest.find(|step| !step.commands.is_empty()) {
                Some(step) => bail!("Command ended early, before {}: {repr}", step.action),
                None => bail!("Command ended early: {repr}"),
            }
        }

        self.keep(self.steps.steps.len());
        self.line(Some(self.steps.summary.clone()));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::process::ExitStatus;

    use crate::cli::deploy::steps::{Action, Started, Step, Steps, Why};

    use super::{Console, Decoder, Event, Marker, Report};

    const MARKER: &str = "kick-00000000000000000000000000000001";

    fn marker() -> Marker {
        Marker::new(1)
    }

    /// Decode the given chunks, with adjacent output joined.
    fn decode<'a>(chunks: impl IntoIterator<Item = &'a [u8]>) -> Vec<Event> {
        let mut decoder = Decoder::new(&marker());
        let mut events = Vec::new();

        for chunk in chunks {
            events.extend(decoder.feed(chunk));
        }

        events.push(Event::Output(decoder.finish()));

        let mut joined = Vec::<Event>::new();

        for event in events {
            match (joined.last_mut(), event) {
                (_, Event::Output(output)) if output.is_empty() => {}
                (Some(Event::Output(last)), Event::Output(output)) => last.extend(output),
                (_, event) => joined.push(event),
            }
        }

        joined
    }

    fn output(output: &str) -> Event {
        Event::Output(output.as_bytes().to_vec())
    }

    #[test]
    fn marker_is_random_and_splits() {
        assert_ne!(Marker::random().0, Marker::random().0);

        let marker = marker();
        let (head, tail) = marker.split();
        assert!(!head.is_empty() && !tail.is_empty());
        assert_eq!(format!("{head}{tail}"), MARKER);
    }

    /// Events are found wherever they are, however they are split up.
    #[test]
    fn decodes_in_any_chunks() {
        let stream = format!(
            "{MARKER} start 0 1\nhello\nunfinished{MARKER} end 0 1 0\n\
            kick-0000 start 1 0\n{MARKER} start 2 0\n{MARKER} exit 127\nrest kick-"
        );

        let expected = [
            Event::Started {
                step: 0,
                command: 1,
            },
            output("hello\nunfinished"),
            Event::Ended {
                step: 0,
                command: 1,
                code: 0,
            },
            output("kick-0000 start 1 0\n"),
            Event::Started {
                step: 2,
                command: 0,
            },
            Event::Exited { code: 127 },
            output("rest kick-"),
        ];

        for size in 1..=stream.len() {
            assert_eq!(decode(stream.as_bytes().chunks(size)), expected, "{size}");
        }
    }

    /// Output which isn't text is passed on as it is, and so is anything which
    /// isn't a valid event.
    #[test]
    fn passes_on_everything_else() {
        assert_eq!(
            decode([&b"\xff\x00\r\n"[..]]),
            [Event::Output(b"\xff\x00\r\n".to_vec())]
        );
        assert_eq!(
            decode([format!("{MARKER} start x 0\n").as_bytes()]),
            [output("start x 0")]
        );
    }

    /// A prompt without a newline isn't held back.
    #[test]
    fn output_is_let_through_right_away() {
        let mut decoder = Decoder::new(&marker());
        assert_eq!(decoder.feed(b"Continue? "), [output("Continue? ")]);
        assert_eq!(decoder.feed(b"kick"), []);
        assert_eq!(decoder.feed(b"ing\n"), [output("kicking\n")]);
    }

    fn steps() -> Steps {
        let step = |action, commands: &[&str]| Step {
            action,
            commands: commands.iter().map(|c| c.to_string()).collect(),
            on_failure: None,
        };

        Steps {
            steps: vec![
                step(
                    Action::Keep {
                        dest: String::from("/bin/track"),
                    },
                    &[],
                ),
                step(
                    Action::Install {
                        dest: String::from("/etc/track.toml"),
                        why: Why::Changed,
                    },
                    &["mkdir", "install"],
                ),
                step(
                    Action::Run {
                        option: "post_install",
                        line: String::from("track migrate"),
                    },
                    &["track migrate"],
                ),
                step(
                    Action::Check {
                        service: String::from("track"),
                        started: Started::Restarted,
                    },
                    &["sleep 1", "systemctl is-active track"],
                ),
            ],
            installed: Vec::new(),
            summary: String::from("moore: done"),
        }
    }

    const INSTALLED: &str = "@ start 1 0\n@ end 1 0 0\n@ start 1 1\n@ end 1 1 0\n";
    const MIGRATED: &str = "@ start 2 0\nmigrated@ end 2 0 0\n";

    /// Report on a stream where `@` is the marker, returning what is printed
    /// and the error, if any.
    fn report(streams: &[&str], status: ExitStatus) -> (String, Option<String>) {
        let steps = steps();
        let console = Console::new(true);
        let mut report = Report::new(&steps, &console, &marker());

        for stream in streams {
            let _ = report.feed(stream.replace('@', MARKER).as_bytes());
        }

        let result = report.finish(status, "ssh moore");
        let printed = String::from_utf8(console.take()).unwrap();
        (printed, result.err().map(|e| e.to_string()))
    }

    #[test]
    fn reports_success() {
        let check = "@ start 3 0\n@ end 3 0 0\n@ start 3 1\n@ end 3 1 0\n@ exit 0\n";

        assert_eq!(
            report(&[INSTALLED, MIGRATED, check], ExitStatus::default()),
            (
                String::from(
                    "\
/bin/track: unchanged
/etc/track.toml: updated (changed)
running post_install: track migrate
migrated
track: restarted, active
moore: done
"
                ),
                None
            )
        );
    }

    #[test]
    fn is_over_once_the_script_exits() {
        let steps = steps();
        let console = Console::new(true);
        let mut report = Report::new(&steps, &console, &marker());

        assert!(report.feed(b"output").is_continue());
        assert!(
            report
                .feed(format!("{MARKER} exit 0\nbackground").as_bytes())
                .is_break()
        );
    }

    /// A configured command which ends the script doesn't pass for a finished
    /// deployment.
    #[test]
    fn ending_early_is_an_error() {
        for end in ["@ start 2 0\n@ exit 0\n", "@ start 2 0\n"] {
            let (printed, error) = report(&[INSTALLED, end], ExitStatus::default());
            assert!(
                printed.ends_with("running post_install: track migrate\n"),
                "{printed}"
            );
            assert!(error.unwrap().starts_with("Command ended early, before "));
        }
    }

    #[cfg(unix)]
    mod failing {
        use std::os::unix::process::ExitStatusExt;
        use std::process::ExitStatus;

        use super::{INSTALLED, MIGRATED, report};

        fn exited(code: i32) -> ExitStatus {
            ExitStatus::from_raw(code << 8)
        }

        #[test]
        fn names_the_step() {
            let failed = "@ start 1 0\n@ end 1 0 0\n@ start 1 1\n@ exit 2\n";
            let (printed, error) = report(&[failed], exited(2));

            assert_eq!(
                printed,
                "\
/bin/track: unchanged
kick: failed while installing /etc/track.toml (exit 2)
"
            );
            assert_eq!(
                error.as_deref(),
                Some("Command failed with exit status: 2: ssh moore")
            );
        }

        /// A service which isn't active once it has been started is reported
        /// ahead of its last log lines.
        #[test]
        fn inactive_service() {
            let check = "\
@ start 3 0
@ end 3 0 0
@ start 3 1
@ end 3 1 1
track[1]: out of cheese
@ exit 1
";
            let (printed, error) = report(&[INSTALLED, MIGRATED, check], exited(1));

            assert!(
                printed.ends_with(
                    "\
track: not active after being restarted, last log lines:
track[1]: out of cheese
kick: failed while checking that track is active (exit 1)
"
                ),
                "{printed}"
            );
            assert!(error.is_some());
        }

        /// The script doesn't get to say how it ended if the connection is
        /// lost.
        #[test]
        fn lost_connection() {
            let (printed, error) = report(&[INSTALLED, "@ start 3 0\n"], exited(255));
            assert!(
                printed.ends_with("kick: failed while checking that track is active (exit 255)\n"),
                "{printed}"
            );
            assert!(!printed.contains("last log lines"), "{printed}");
            assert!(error.is_some());

            // Nor does it if it never ran.
            let (printed, error) = report(&[], exited(255));
            assert_eq!(printed, "");
            assert!(error.is_some());
        }
    }
}
