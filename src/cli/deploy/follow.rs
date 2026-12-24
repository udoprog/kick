//! Following the script which carries out a deployment as it runs.
//!
//! [`start`] runs it, and turns everything which happens into [`Message`]s.
//! [`Script::follow`] goes through the [`Steps`] in order and reads the messages
//! which belong to each of them, so that every step is shown as it happens.

use std::collections::VecDeque;
use std::fmt;
use std::io::{self, Read, Write as _};
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::{Duration, Instant};

use crate::error::{Context, Error, Message as ErrorMessage, Result};

use fanfare::Scope;

use crate::process::{self, Command, CommandLog, CommandOutput};
use crate::rstr::Redactor;
use crate::terminal;

use super::events::{Decoder, Event, Marker};
use super::steps::{Action, Step, Steps};

/// How long to wait for what is left once the script is over.
///
/// Something a command left running in the background can hold on to the
/// streams of the script, or keep `ssh` from ending, so there might be no end
/// to either.
const GRACE: Duration = Duration::from_secs(2);

/// Something which happened to a process.
pub(super) enum Message {
    /// How many bytes of the files have been sent to it so far.
    Sent(u64),
    /// Not all of the files could be sent.
    NotSent(Error),
    Stdout(Vec<u8>),
    Stderr(Vec<u8>),
    Exited(Result<ExitStatus>),
}

/// Start a command, whose messages end once it has exited and nothing holds on
/// to its streams.
///
/// Any `files` are streamed to its stdin as a tar archive, which is otherwise
/// inherited.
pub(super) fn start(
    scope: &Scope,
    command: &mut Command,
    files: Option<Vec<(PathBuf, String)>>,
) -> Result<Receiver<Message>> {
    command.stdout(Stdio::piped()).stderr(Stdio::piped());

    if files.is_some() {
        command.stdin(Stdio::piped());
    }

    let mut child = command.spawn(scope)?;
    let stdout = child.stdout()?;
    let stderr = child.stderr()?;

    let payload = match files {
        Some(files) => Some((child.stdin()?, files)),
        None => None,
    };

    let (sender, messages) = mpsc::channel();

    // NB: These are not waited for, since there might be no end to the streams.
    // Failing to send a message means that nobody is interested any more.
    thread::spawn({
        let sender = sender.clone();
        move || read_messages(stdout, Message::Stdout, &sender)
    });

    thread::spawn({
        let sender = sender.clone();
        move || read_messages(stderr, Message::Stderr, &sender)
    });

    // NB: Without any files nothing reads the archive, so stdin is only closed.
    if let Some((stdin, files)) = payload.filter(|(_, files)| !files.is_empty()) {
        let sender = sender.clone();

        thread::spawn(move || {
            let sent = write_payload(stdin, &files, |sent| {
                _ = sender.send(Message::Sent(sent));
            });

            if let Err(error) = sent {
                _ = sender.send(Message::NotSent(error));
            }
        });
    }

    thread::spawn(move || {
        _ = sender.send(Message::Exited(child.wait()));
    });

    Ok(messages)
}

fn read_messages(
    mut from: impl Read,
    message: fn(Vec<u8>) -> Message,
    sender: &mpsc::Sender<Message>,
) {
    let result = super::read_chunks(&mut from, &mut |bytes| match sender
        .send(message(bytes.to_vec()))
    {
        Ok(()) => ControlFlow::Continue(()),
        Err(..) => ControlFlow::Break(()),
    });

    if let Err(error) = result {
        tracing::debug!("Reading output: {error}");
    }
}

/// Counts what is read in total.
struct Counted<'a, R> {
    inner: R,
    count: &'a mut u64,
    progress: &'a mut dyn FnMut(u64),
}

impl<R> Read for Counted<'_, R>
where
    R: Read,
{
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;

        if n > 0 {
            *self.count = self.count.saturating_add(n as u64);
            (self.progress)(*self.count);
        }

        Ok(n)
    }
}

/// Write the given files as a tar archive, each named by its staged name,
/// telling `progress` how many bytes of them have been read.
///
/// Entries are owned by uid and gid 0 and only readable by their owner. The
/// owner only takes effect when the archive is unpacked as root, which is then
/// who they should belong to, and the staged copies are only read by `install`
/// which applies the mode they are actually installed with.
#[allow(
    clippy::disallowed_methods,
    reason = "the files are built by cargo, or in a temporary directory"
)]
fn write_payload<W>(out: W, files: &[(PathBuf, String)], mut progress: impl FnMut(u64)) -> Result<W>
where
    W: io::Write,
{
    let mut builder = tar::Builder::new(out);
    let mut count = 0;

    for (path, name) in files {
        let file =
            std::fs::File::open(path).with_context(|| ErrorMessage::OpeningFile(path.clone()))?;

        let len = file_size(path)?;

        let mut header = tar::Header::new_gnu();
        header.set_entry_type(tar::EntryType::Regular);
        header.set_size(len);
        header.set_mode(0o600);
        header.set_uid(0);
        header.set_gid(0);
        header.set_mtime(0);

        let file = Counted {
            inner: Read::take(file, len),
            count: &mut count,
            progress: &mut progress,
        };

        builder
            .append_data(&mut header, name, file)
            .with_context(|| ErrorMessage::SendingFile(path.clone()))?;
    }

    builder.into_inner().context(ErrorMessage::SendingFiles)
}

#[allow(
    clippy::disallowed_methods,
    reason = "the files are built by cargo, or in a temporary directory"
)]
fn file_size(path: &Path) -> Result<u64> {
    let metadata = path
        .metadata()
        .with_context(|| ErrorMessage::ReadingMetadata(path.to_owned()))?;

    Ok(metadata.len())
}

/// The size of everything which is sent, if it is known.
pub(super) fn upload_size(files: &[(PathBuf, String)]) -> Option<u64> {
    files
        .iter()
        .try_fold(0u64, |size, (path, _)| {
            Some(size.saturating_add(file_size(path).ok()?))
        })
        .filter(|_| !files.is_empty())
}

/// How a command in the script ended.
#[derive(Clone, Copy)]
enum Ended {
    Code(i32),
    /// The script exited successfully ahead of its end, such as through a
    /// configured command which runs `exit`.
    Early,
    /// The script didn't get to say, such as when the connection was lost.
    Lost,
}

/// What the command which runs the script prints itself, passed on to the
/// terminal as it comes with secrets hidden.
struct PassedOn {
    scope: Scope,
    redactor: Redactor,
}

impl PassedOn {
    fn new(scope: &Scope) -> Self {
        Self {
            scope: scope.clone(),
            redactor: terminal::secrets().redactor(),
        }
    }

    fn write(&mut self, bytes: &[u8]) {
        terminal::write_stderr(&self.scope, &self.redactor.push(bytes));
    }
}

impl Drop for PassedOn {
    fn drop(&mut self) {
        terminal::write_stderr(&self.scope, &self.redactor.finish());
    }
}

/// A script which is running.
pub(super) struct Script<'a> {
    /// What the host is called.
    pub(super) host: &'a str,
    /// Whether the commands in the script run on another host.
    pub(super) remote: bool,
    /// The size of the files which are sent, if it is known.
    pub(super) size: Option<u64>,
    /// How the command which runs the script is shown.
    log: CommandLog,
    /// What that command prints itself, rather than one in the script.
    output: CommandOutput,
    errors: CommandOutput,
    messages: Receiver<Message>,
    decoder: Decoder,
    events: VecDeque<Event>,
    /// How many bytes have been sent.
    sent: u64,
    not_sent: Option<Error>,
    uploading: bool,
    /// What left the terminal to the command, if anything, so that what it
    /// prints itself has to show up as it comes.
    interactive: Option<PassedOn>,
    /// What has been printed by the command which is running.
    printed: Vec<u8>,
    /// What the command which runs the script has printed itself.
    complaints: Vec<u8>,
    /// The step which is running.
    running: Option<Scope>,
    /// What the script says it exited with.
    exit: Option<i32>,
    status: Option<ExitStatus>,
    /// How long to wait for anything else once the script is over, and until
    /// when that is.
    grace: Duration,
    deadline: Option<Instant>,
}

impl<'a> Script<'a> {
    pub(super) fn new(
        host: &'a str,
        remote: bool,
        marker: &Marker,
        log: CommandLog,
        messages: Receiver<Message>,
    ) -> Self {
        Self {
            host,
            remote,
            size: None,
            output: log.output(),
            errors: log.output(),
            log,
            messages,
            decoder: Decoder::new(marker),
            events: VecDeque::new(),
            sent: 0,
            not_sent: None,
            uploading: false,
            interactive: None,
            printed: Vec::new(),
            complaints: Vec::new(),
            running: None,
            exit: None,
            status: None,
            grace: GRACE,
            deadline: None,
        }
    }

    /// Wait for the script to get going with the terminal left alone, since
    /// `ssh` might ask for something to log in.
    pub(super) fn login(&mut self, scope: &Scope) {
        self.interactive = Some(PassedOn::new(scope));
        let terminal = scope.interactive();

        while self.events.is_empty()
            && let Some(message) = self.receive()
        {
            self.message(message);
        }

        drop(terminal);
        self.interactive = None;
    }

    /// Follow the script to its end with the terminal left alone, since any
    /// command might ask for something.
    pub(super) fn follow_interactive(mut self, scope: &Scope, steps: &Steps) -> Result<()> {
        self.interactive = Some(PassedOn::new(scope));
        let _terminal = scope.interactive();
        self.follow(scope, steps)
    }

    /// Follow the script to its end, showing each of the steps it carries out.
    ///
    /// This fails unless every one of them has been.
    pub(super) fn follow(mut self, scope: &Scope, steps: &Steps) -> Result<()> {
        let total = steps.steps.len();

        for (index, step) in steps.steps.iter().enumerate() {
            scope.step(&step.action).run(|running| {
                running.progress(index.saturating_add(1), total);

                self.running = Some(running.clone());
                let result = self.step(running, index, step);
                self.running = None;
                result
            })?;
        }

        self.wind_down();

        if let Some(error) = self.not_sent {
            return Err(error).context(ErrorMessage::SendingFiles);
        }

        if let Some(status) = self.status.filter(|status| !status.success()) {
            let status = process::describe_status(status);
            process::command_failed(scope, &status, &self.complaints);
            return Err(ErrorMessage::DeployFailedAtEnd {
                host: self.host.to_owned(),
                status,
            }
            .into());
        }

        Ok(())
    }

    fn step(&mut self, scope: &Scope, index: usize, step: &Step) -> Result<()> {
        self.uploading = matches!(step.action, Action::Upload { .. });

        if self.uploading {
            scope.progress_bytes(self.sent, self.size);
        }

        if let Some(line) = step.action.line() {
            scope.activity(line);
            scope.result(line);
        }

        for (n, line) in step.commands.iter().enumerate() {
            self.printed.clear();

            match self.command(scope, index, n, line) {
                Ended::Code(0) => {}
                ended => return Err(self.failed(scope, index, step, ended)),
            }
        }

        if self.uploading {
            scope.result(fanfare::bytes(self.size.unwrap_or(self.sent)));
        } else if let Some(result) = step.action.result() {
            scope.result(result);
        }

        self.uploading = false;
        Ok(())
    }

    /// Follow a command in the script, from when it starts until it ends.
    fn command(&mut self, scope: &Scope, step: usize, command: usize, line: &str) -> Ended {
        loop {
            match self.next() {
                Some(Event::Started {
                    step: s,
                    command: c,
                }) if (s, c) == (step, command) => break,
                Some(Event::Output(output)) => self.stray(&output),
                Some(Event::Exited { code: 0 }) => return Ended::Early,
                Some(Event::Exited { code }) => return Ended::Code(code),
                Some(Event::Started { .. } | Event::Ended { .. }) => {}
                None => return Ended::Lost,
            }
        }

        let host = self.remote.then_some(self.host);
        let log = CommandLog::start_by_level(scope, 1, host, || line.to_owned());
        let mut shown = log.output();

        let (ended, code) = loop {
            match self.next() {
                Some(Event::Output(output)) => {
                    _ = shown.write_all(&output);
                    self.printed.extend_from_slice(&output);
                }
                Some(Event::Ended {
                    step: s,
                    command: c,
                    code,
                }) if (s, c) == (step, command) => break (Ended::Code(code), Some(code)),
                Some(Event::Exited { code: 0 }) => break (Ended::Early, Some(0)),
                Some(Event::Exited { code }) => break (Ended::Code(code), Some(code)),
                Some(Event::Started { .. } | Event::Ended { .. }) => {}
                None => break (Ended::Lost, None),
            }
        };

        // NB: This shows the last line if it wasn't ended.
        drop(shown);

        if let Some(code) = code {
            log.finish_code(code);
        }

        ended
    }

    /// Have the step `scope` is show why it failed.
    fn failed(&mut self, scope: &Scope, index: usize, step: &Step, ended: Ended) -> Error {
        // NB: The script is only still running after a failure if it is about
        // to tell more about it.
        if self.exit.is_none()
            && let (Ended::Code(..), Some(line)) = (ended, &step.on_failure)
        {
            self.command(scope, index, step.commands.len(), line);
        }

        self.wind_down();

        let status = match (ended, self.status) {
            (Ended::Code(code), _) => match step.action.failed() {
                Some(what) => format!("{what}, exit code {code}"),
                None => format!("exit code {code}"),
            },
            (Ended::Early, _) => String::from("ended early"),
            (Ended::Lost, Some(status)) => {
                format!("cut short, {}", process::describe_status(status))
            }
            (Ended::Lost, None) => String::from("cut short"),
        };

        if !self.printed.is_empty() && !self.printed.ends_with(b"\n") {
            self.printed.push(b'\n');
        }

        self.printed.append(&mut self.complaints);

        let printed = match self.log.is_shown() {
            true => &[][..],
            false => &self.printed,
        };

        process::command_failed(scope, &status, printed);

        let hint = match ended {
            Ended::Lost => step.lost.as_ref().or(step.hint.as_ref()),
            _ => step.hint.as_ref(),
        };

        if let Some(hint) = hint {
            scope.hint(hint);
        }

        let message = ErrorMessage::DeployStepFailed {
            host: self.host.to_owned(),
            action: Described(&step.action).to_string(),
            status,
        };

        match self.not_sent.take() {
            // NB: The other end hanging up is only a consequence of the failure.
            Some(not_sent) if !is_broken_pipe(&not_sent) => Error::with_source(message, not_sent),
            _ => Error::from(message),
        }
    }

    /// Wait for the script to end, along with the command which runs it.
    fn wind_down(&mut self) {
        while let Some(event) = self.next() {
            if let Event::Output(output) = event {
                self.stray(&output);
            }
        }

        let rest = self.decoder.finish();
        self.stray(&rest);

        // NB: Dropping these shows any last line which wasn't ended.
        self.output = self.log.output();
        self.errors = self.log.output();

        match (self.status, self.exit) {
            (Some(status), _) => self.log.finish(status),
            (None, Some(code)) => self.log.finish_code(code),
            (None, None) => {}
        }
    }

    /// Something printed on stdout which isn't by any of the commands, such as
    /// by a startup file of the shell.
    fn stray(&mut self, output: &[u8]) {
        _ = self.output.write_all(output);
        self.printed.extend_from_slice(output);
    }

    fn next(&mut self) -> Option<Event> {
        loop {
            if let Some(event) = self.events.pop_front() {
                if let Event::Exited { code } = event {
                    self.exit = Some(code);
                    self.over();
                }

                return Some(event);
            }

            let message = self.receive()?;
            self.message(message);
        }
    }

    fn receive(&self) -> Option<Message> {
        match self.deadline {
            Some(deadline) => {
                let left = deadline.saturating_duration_since(Instant::now());
                self.messages.recv_timeout(left).ok()
            }
            None => self.messages.recv().ok(),
        }
    }

    fn message(&mut self, message: Message) {
        match message {
            Message::Sent(sent) => {
                self.sent = sent;

                if self.uploading
                    && let Some(running) = &self.running
                {
                    running.progress_bytes(sent, self.size);
                }
            }
            Message::NotSent(error) => self.not_sent = Some(error),
            Message::Stdout(bytes) => self.events.extend(self.decoder.feed(&bytes)),
            Message::Stderr(bytes) => {
                if self.log.is_shown() {
                    _ = self.errors.write_all(&bytes);
                } else if let Some(passed_on) = &mut self.interactive {
                    passed_on.write(&bytes);
                } else {
                    self.complaints.extend_from_slice(&bytes);
                }
            }
            Message::Exited(status) => {
                self.status = status.ok();
                self.over();
            }
        }
    }

    fn over(&mut self) {
        self.deadline = self
            .deadline
            .or_else(|| Instant::now().checked_add(self.grace));
    }
}

/// An action along with the command line it was configured with, if any.
struct Described<'a>(&'a Action);

impl fmt::Display for Described<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)?;

        if let Some(line) = self.0.line() {
            write!(f, " `{line}`")?;
        }

        Ok(())
    }
}

fn is_broken_pipe(error: &Error) -> bool {
    error
        .chain()
        .filter_map(|cause| cause.downcast_ref::<io::Error>())
        .any(|error| error.kind() == io::ErrorKind::BrokenPipe)
}

#[cfg(test)]
mod tests {
    use std::process::ExitStatus;
    use std::sync::mpsc::{self, Receiver};
    use std::time::Duration;

    use fanfare::Scope;
    use fanfare::testing::{DescribedNode, Outcome};

    use crate::error::Result;

    use crate::process::CommandLog;
    use crate::rstr::Secrets;
    use crate::terminal::{self, Shown};

    use super::super::events::Marker;
    use super::super::steps::{Action, Step, Steps, Why};
    use super::{Message, PassedOn, Script};

    const MARKER: &str = "kick-00000000000000000000000000000001";

    /// The messages of a script, where `@` is the marker and `*` starts
    /// something other than what it prints on stdout.
    fn messages(lines: &[&str]) -> Vec<Message> {
        lines
            .iter()
            .map(|line| match line.split_once(' ') {
                Some(("*sent", sent)) => Message::Sent(sent.parse().unwrap()),
                Some(("*stderr", line)) => Message::Stderr(format!("{line}\n").into_bytes()),
                Some(("*exit", code)) => Message::Exited(Ok(exit_status(code.parse().unwrap()))),
                _ => Message::Stdout(line.replace('@', MARKER).into_bytes()),
            })
            .collect()
    }

    #[cfg(unix)]
    fn exit_status(code: i32) -> ExitStatus {
        std::os::unix::process::ExitStatusExt::from_raw(code << 8)
    }

    #[cfg(windows)]
    fn exit_status(code: i32) -> ExitStatus {
        std::os::windows::process::ExitStatusExt::from_raw(code as u32)
    }

    fn steps() -> Steps {
        let step = |action, commands: &[&str]| Step {
            action,
            commands: commands.iter().map(|c| c.to_string()).collect(),
            on_failure: None,
            hint: None,
            lost: None,
        };

        Steps {
            steps: vec![
                step(Action::Upload { files: 1 }, &["tar -x -f - -C 'a b'"]),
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
                Step {
                    on_failure: Some(String::from("journalctl -u track")),
                    ..step(
                        Action::Check {
                            service: String::from("track"),
                        },
                        &["sleep 1", "systemctl is-active track"],
                    )
                },
            ],
            files: Vec::new(),
            installed: Vec::new(),
            unfinished: false,
            summary: String::from("done"),
        }
    }

    const UPLOADED: &[&str] = &["*sent 2000000", "@ start 0 0\n", "@ end 0 0 0\n"];
    const INSTALLED: &[&str] = &[
        "@ start 1 0\n@ end 1 0 0\n",
        "@ start 1 1\n",
        "@ end 1 1 0\n",
    ];
    const MIGRATED: &[&str] = &["@ start 2 0\nmigrated", "@ end 2 0 0\n"];
    const CHECKED: &[&str] = &[
        "@ start 3 0\n@ end 3 0 0\n",
        "@ start 3 1\n@ end 3 1 0\n",
        "@ exit 0\n",
        "*exit 0",
    ];
    /// The service isn't active, followed by its last log lines.
    const INACTIVE: &[&str] = &[
        "@ start 3 0\n@ end 3 0 0\n",
        "@ start 3 1\n@ end 3 1 3\n",
        "@ start 3 2\ntrack[1]: out of cheese\n@ end 3 2 0\n",
        "@ exit 3\n",
        "*exit 3",
    ];

    fn follow(scope: &Scope, messages: Receiver<Message>) -> Result<()> {
        follow_steps(scope, &steps(), messages)
    }

    fn follow_steps(scope: &Scope, steps: &Steps, messages: Receiver<Message>) -> Result<()> {
        scope.step("deploy").run(|deploy| {
            deploy.step("moore").run(|moore| {
                let log =
                    CommandLog::start_by_level(moore, 1, None, || String::from("ssh moore '...'"));
                let mut script = Script::new("moore", true, &Marker::new(1), log, messages);
                script.size = Some(4_000_000);
                script.follow(moore, steps)?;
                moore.result(&steps.summary);
                Ok(())
            })
        })
    }

    fn receive(streams: &[&[&str]]) -> Receiver<Message> {
        let (sender, receiver) = mpsc::channel();

        for message in messages(&streams.concat()) {
            sender.send(message).unwrap();
        }

        receiver
    }

    /// The error, and what is shown without a terminal.
    fn lines(verbose: u8, streams: &[&[&str]]) -> (Option<String>, Shown) {
        let (result, shown) = terminal::capture(verbose, |scope| follow(scope, receive(streams)));
        (result.err().map(|e| format!("{e:#}")), shown)
    }

    /// The deployment to `moore`.
    fn moore(shown: &Shown) -> DescribedNode<'_> {
        let deploy = shown.group("deploy").task("deploy");
        let moore = deploy.step("moore");
        assert_eq!(deploy.outcome(), moore.outcome(), "{shown}");
        moore
    }

    /// How each step of a deployment ended, and its result.
    fn told<'a>(moore: &DescribedNode<'a>) -> Vec<(&'a str, Outcome<'a>, Option<&'a str>)> {
        let steps = moore.steps();
        let steps = steps.iter();
        steps.map(|s| (s.name(), s.outcome(), s.result())).collect()
    }

    fn output(node: DescribedNode<'_>) -> String {
        String::from_utf8_lossy(node.output()).into_owned()
    }

    fn hide_hunter2() {
        let mut secrets = Secrets::default();
        secrets.insert("hunter2");
        terminal::add_secrets(&secrets);
    }

    #[test]
    fn secrets_are_hidden_in_what_is_printed() {
        const FAILED: &[&str] = &[
            "@ start 2 0\nmigrating hun",
            "ter2\n",
            "*stderr ssh says hunter2",
            "@ end 2 0 1\n",
            "@ exit 1\n",
            "*exit 1",
        ];

        for verbose in [0, 1] {
            let (result, shown) = terminal::capture(verbose, |scope| {
                hide_hunter2();
                follow(scope, receive(&[UPLOADED, INSTALLED, FAILED]))
            });

            result.unwrap_err();
            let shown = shown.to_string();
            assert!(!shown.contains("hunter2"), "{shown}");
            assert!(shown.contains("migrating ***"), "{shown}");
            assert!(shown.contains("ssh says ***"), "{shown}");
        }
    }

    #[test]
    fn secrets_are_hidden_in_what_is_passed_on() {
        let ((), shown) = terminal::capture(0, |scope| {
            hide_hunter2();

            let mut passed_on = PassedOn::new(scope);
            passed_on.write(b"motd hunter2\n");
            passed_on.write(b"password: ");
            passed_on.write(b"hun");
        });

        // What could have been the start of a secret isn't lost.
        assert_eq!(
            shown.to_string(),
            "nothing\nwritten\nmotd ***\npassword: \nhun\n",
            "{shown}"
        );
    }

    const UPLOADING: &str = "uploading 1 file";
    const INSTALLING: &str = "installing /etc/track.toml";
    const RUNNING: &str = "running post_install";
    const CHECKING: &str = "checking that track is active";

    #[test]
    fn success() {
        let expected = [
            (UPLOADING, Outcome::Ok, Some("4.0 MB")),
            (INSTALLING, Outcome::Ok, Some("changed")),
            (RUNNING, Outcome::Ok, Some("track migrate")),
            (CHECKING, Outcome::Ok, Some("active")),
        ];

        let streams = [UPLOADED, INSTALLED, MIGRATED, CHECKED];
        let (error, shown) = lines(0, &streams);
        assert_eq!(error, None);

        let moore = moore(&shown);
        assert_eq!(moore.outcome(), Outcome::Ok);
        assert_eq!(moore.result(), Some("done"));
        assert_eq!(told(&moore), expected);

        // The same on a terminal.
        let (result, shown) =
            terminal::capture_live(80, 0, |scope| follow(scope, receive(&streams)));
        result.unwrap();
        assert_eq!(told(&self::moore(&shown)), expected);
    }

    #[test]
    fn verbose() {
        let (error, shown) = lines(
            1,
            &[
                &["Welcome!\n"],
                UPLOADED,
                INSTALLED,
                &["*stderr debug1: hello"],
                MIGRATED,
                CHECKED,
            ],
        );

        assert_eq!(error, None);

        let moore = moore(&shown);
        assert_eq!(moore.outcome(), Outcome::Ok);

        assert_eq!(
            output(moore),
            "$ ssh moore '...'\nWelcome!\ndebug1: hello\nended with exit code 0\n"
        );
        assert_eq!(
            output(moore.step(UPLOADING)),
            "moore$ tar -x -f - -C 'a b'\nended with exit code 0\n"
        );
        assert_eq!(
            output(moore.step(INSTALLING)),
            "moore$ mkdir\nended with exit code 0\nmoore$ install\nended with exit code 0\n"
        );
        assert_eq!(
            output(moore.step(RUNNING)),
            "moore$ track migrate\nmigrated\nended with exit code 0\n"
        );
        assert_eq!(
            output(moore.step(CHECKING)),
            "moore$ sleep 1\nended with exit code 0\n\
             moore$ systemctl is-active track\nended with exit code 0\n"
        );
    }

    /// The code of `systemctl is-active` is told, along with the last log lines
    /// of the service.
    #[test]
    fn inactive_service() {
        let streams = [UPLOADED, INSTALLED, MIGRATED, INACTIVE];
        let (error, shown) = lines(0, &streams);

        assert_eq!(
            error.as_deref(),
            Some("Failed on `moore` while checking that track is active: not active, exit code 3")
        );

        let moore = moore(&shown);
        assert_eq!(moore.outcome(), Outcome::Failed);

        let checking = moore.step(CHECKING);
        assert_eq!(checking.outcome(), Outcome::Failed);
        assert_eq!(checking.result(), Some("not active, exit code 3"));
        assert_eq!(checking.error(), None, "{shown}");
        assert_eq!(output(checking), "track[1]: out of cheese\n");

        // The output isn't repeated if it has been shown.
        let (_, shown) = lines(1, &streams);
        let checking = self::moore(&shown).step(CHECKING);
        assert_eq!(checking.result(), Some("not active, exit code 3"));

        assert!(
            output(checking).ends_with(
                "\
moore$ systemctl is-active track
ended with exit code 3
moore$ journalctl -u track
track[1]: out of cheese
ended with exit code 0
"
            ),
            "{shown}"
        );
    }

    /// The shell exits on the command which fails, and what it printed is shown.
    #[test]
    fn failed_command() {
        let failed = &["@ start 2 0\nno such", " table@ exit 7\n", "*exit 7"];
        let (error, shown) = lines(0, &[UPLOADED, INSTALLED, failed]);

        assert_eq!(
            error.as_deref(),
            Some("Failed on `moore` while running post_install `track migrate`: exit code 7")
        );

        let moore = moore(&shown);
        assert_eq!(moore.outcome(), Outcome::Failed);

        let running = moore.step(RUNNING);
        assert_eq!(running.outcome(), Outcome::Failed);
        assert_eq!(running.result(), Some("exit code 7"));
        assert_eq!(output(running), "no such table\n");

        // The status is told once, with the step, and the host adds nothing.
        assert_eq!(running.error(), None, "{shown}");
        assert_eq!(moore.error(), None, "{shown}");
    }

    /// The hint is told with the step, with and without a terminal, and also if
    /// the output has already been shown.
    #[test]
    fn failed_command_with_a_hint() {
        let failed = &["@ start 2 0\nno such table@ exit 7\n", "*exit 7"];
        let streams: [&[&str]; 3] = [UPLOADED, INSTALLED, failed];

        let mut steps = steps();
        steps.steps[2].hint = Some(String::from("use `--force`"));

        let running = |shown: &Shown| {
            let running = moore(shown).step(RUNNING);
            assert_eq!(running.outcome(), Outcome::Failed, "{shown}");
            assert_eq!(running.result(), Some("exit code 7"), "{shown}");
            assert_eq!(running.hints(), ["use `--force`"], "{shown}");
            output(running)
        };

        let (_, shown) =
            terminal::capture(0, |scope| follow_steps(scope, &steps, receive(&streams)));
        assert_eq!(running(&shown), "no such table\n");

        let (_, shown) = terminal::capture_live(80, 0, |scope| {
            follow_steps(scope, &steps, receive(&streams))
        });
        assert_eq!(running(&shown), "no such table\n");

        let (_, shown) =
            terminal::capture(1, |scope| follow_steps(scope, &steps, receive(&streams)));
        assert_eq!(running(&shown).matches("no such table").count(), 1);
    }

    /// The script doesn't get to say how it ended if the connection is lost,
    /// nor if it never ran.
    #[test]
    fn lost_connection() {
        let lost = &["*stderr Broken pipe", "*exit 255"];

        let (error, shown) = lines(0, &[UPLOADED, &["@ start 1 0\n"], lost]);
        assert_eq!(
            error.as_deref(),
            Some("Failed on `moore` while installing /etc/track.toml: cut short, exit code 255")
        );

        let installing = moore(&shown).step(INSTALLING);
        assert_eq!(installing.outcome(), Outcome::Failed);
        assert_eq!(installing.result(), Some("cut short, exit code 255"));
        assert_eq!(installing.error(), None, "{shown}");
        assert_eq!(output(installing), "Broken pipe\n");

        let (error, _) = lines(0, &[lost]);
        assert_eq!(
            error.as_deref(),
            Some("Failed on `moore` while uploading 1 file: cut short, exit code 255")
        );
    }

    /// What is told if the connection is lost isn't as certain as if a command
    /// fails.
    #[test]
    fn hint_for_a_lost_connection() {
        let mut steps = steps();
        steps.steps[1].hint = Some(String::from("is"));
        steps.steps[1].lost = Some(String::from("might be"));
        steps.steps[2].hint = Some(String::from("either way"));

        let hints = |name: &str, streams: &[&[&str]]| {
            let (_, shown) =
                terminal::capture(0, |scope| follow_steps(scope, &steps, receive(streams)));
            moore(&shown).step(name).hints().join("\n")
        };

        let lost = &["*exit 255"];
        let failed = &["@ start 1 0\n@ exit 1\n", "*exit 1"];
        let early = &["@ start 1 0\n@ exit 0\n", "*exit 0"];

        assert_eq!(hints(INSTALLING, &[UPLOADED, failed]), "is");
        assert_eq!(hints(INSTALLING, &[UPLOADED, early]), "is");
        assert_eq!(
            hints(INSTALLING, &[UPLOADED, &["@ start 1 0\n"], lost]),
            "might be"
        );
        assert_eq!(
            hints(RUNNING, &[UPLOADED, INSTALLED, &["@ start 2 0\n"], lost]),
            "either way"
        );
    }

    /// A configured command which ends the script doesn't pass for a finished
    /// deployment.
    #[test]
    fn ending_early_is_an_error() {
        let early = &["@ start 2 0\n@ exit 0\n", "*exit 0"];
        let (error, _) = lines(0, &[UPLOADED, INSTALLED, early]);

        assert_eq!(
            error.as_deref(),
            Some("Failed on `moore` while running post_install `track migrate`: ended early")
        );
    }

    /// Something left running in the background can hold on to the streams, in
    /// which case there is no end to the messages.
    #[test]
    fn does_not_wait_for_the_background() {
        let (sender, receiver) = mpsc::channel();

        for message in messages(&[UPLOADED, INSTALLED, MIGRATED, &CHECKED[..3]].concat()) {
            sender.send(message).unwrap();
        }

        let (result, _) = terminal::capture(0, |scope| {
            let log = CommandLog::default();
            let mut script = Script::new("moore", true, &Marker::new(1), log, receiver);
            script.grace = Duration::ZERO;
            script.follow(scope, &steps())
        });

        result.unwrap();
        drop(sender);
    }

    #[test]
    fn payload_round_trips() {
        let dir = tempfile::TempDir::new().unwrap();

        let binary = dir.path().join("track");
        std::fs::write(&binary, b"\x7fELF binary").unwrap();

        let unit = dir.path().join("track.service");
        std::fs::write(&unit, b"[Service]\n").unwrap();

        let long = "x".repeat(150);
        let config = dir.path().join("config.toml");
        std::fs::write(&config, b"").unwrap();

        let files = vec![
            (binary, String::from("track")),
            (unit, String::from("track.service")),
            (config, long.clone()),
        ];

        let mut progress = Vec::new();
        let archive = super::write_payload(Vec::new(), &files, |sent| progress.push(sent)).unwrap();
        assert_eq!(archive.len() % 512, 0);
        assert_eq!(progress, [11, 21]);
        assert_eq!(super::upload_size(&files), Some(21));

        let mut archive = tar::Archive::new(&archive[..]);
        let mut entries = Vec::new();

        for entry in archive.entries().unwrap() {
            let mut entry = entry.unwrap();
            let header = entry.header();
            assert_eq!(header.entry_type(), tar::EntryType::Regular);
            assert_eq!(header.mode().unwrap(), 0o600);
            assert_eq!(header.uid().unwrap(), 0);
            assert_eq!(header.gid().unwrap(), 0);

            let path = entry.path().unwrap().to_string_lossy().into_owned();
            let mut contents = Vec::new();
            std::io::Read::read_to_end(&mut entry, &mut contents).unwrap();
            entries.push((path, contents));
        }

        assert_eq!(
            entries,
            [
                (String::from("track"), b"\x7fELF binary".to_vec()),
                (String::from("track.service"), b"[Service]\n".to_vec()),
                (long, Vec::new()),
            ]
        );
    }
}
