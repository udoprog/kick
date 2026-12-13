use std::borrow::Cow;
use std::ffi::{OsStr, OsString};
use std::fmt;
use std::fmt::Write;
use std::io::{self, PipeReader, PipeWriter, Read};
use std::path::{Path, PathBuf};
use std::process::{ChildStderr, ChildStdin, ChildStdout, ExitStatus, Output, Stdio};
use std::rc::Rc;

use anyhow::{Context, Result, anyhow};

use crate::rstr::{RStr, RString};
use crate::shell::Shell;
use crate::tilde::{self, Tilde};

#[derive(Clone)]
enum OsArgKind {
    Path(Box<Path>),
    Str(Box<str>),
    OsStr(Box<OsStr>),
    RStr(Box<RStr>),
}

/// A wrapper type that can losslessly represent many types which can be
/// converted into an `OsStr`.
#[derive(Clone)]
pub(crate) struct OsArg {
    kind: OsArgKind,
}

impl OsArg {
    pub(crate) fn to_string_lossy(&self) -> Cow<'_, str> {
        match &self.kind {
            OsArgKind::Path(p) => p.to_string_lossy(),
            OsArgKind::Str(p) => Cow::Borrowed(p.as_ref()),
            OsArgKind::OsStr(s) => s.to_string_lossy(),
            OsArgKind::RStr(s) => Cow::Owned(s.to_string()),
        }
    }

    pub(crate) fn to_exposed_lossy(&self) -> Cow<'_, str> {
        match &self.kind {
            OsArgKind::Path(p) => p.to_string_lossy(),
            OsArgKind::Str(p) => Cow::Borrowed(p.as_ref()),
            OsArgKind::OsStr(s) => s.to_string_lossy(),
            OsArgKind::RStr(s) => s.to_exposed(),
        }
    }

    /// Convert the argument into an `OsStr`.
    pub(crate) fn to_os_str(&self) -> Cow<'_, OsStr> {
        match &self.kind {
            OsArgKind::Path(value) => Cow::Borrowed(value.as_ref().as_os_str()),
            OsArgKind::Str(value) => Cow::Borrowed(OsStr::new(value.as_ref())),
            OsArgKind::OsStr(value) => Cow::Borrowed(value),
            OsArgKind::RStr(value) => match value.to_exposed() {
                Cow::Owned(value) => Cow::Owned(OsString::from(value)),
                Cow::Borrowed(value) => Cow::Borrowed(OsStr::new(value)),
            },
        }
    }
}

impl fmt::Debug for OsArg {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.kind {
            OsArgKind::Path(s) => s.fmt(f),
            OsArgKind::Str(s) => s.fmt(f),
            OsArgKind::OsStr(s) => s.fmt(f),
            OsArgKind::RStr(s) => s.fmt(f),
        }
    }
}

impl AsRef<OsArg> for OsArg {
    #[inline]
    fn as_ref(&self) -> &OsArg {
        self
    }
}

impl From<&OsArg> for OsArg {
    #[inline]
    fn from(s: &OsArg) -> Self {
        s.clone()
    }
}

macro_rules! from {
    ($variant:ident, $borrowed:ident, $owned:ty) => {
        impl From<Box<$borrowed>> for OsArg {
            #[inline]
            fn from(value: Box<$borrowed>) -> Self {
                Self {
                    kind: OsArgKind::$variant(value),
                }
            }
        }

        impl From<&Box<$borrowed>> for OsArg {
            #[inline]
            fn from(value: &Box<$borrowed>) -> Self {
                Self::from(value.clone())
            }
        }

        impl From<Rc<$borrowed>> for OsArg {
            #[inline]
            fn from(value: Rc<$borrowed>) -> Self {
                Self::from(&*value)
            }
        }

        impl From<&Rc<$borrowed>> for OsArg {
            #[inline]
            fn from(value: &Rc<$borrowed>) -> Self {
                Self::from(&**value)
            }
        }

        impl From<&$borrowed> for OsArg {
            #[inline]
            fn from(value: &$borrowed) -> Self {
                Self::from(Box::<$borrowed>::from(value))
            }
        }

        impl From<$owned> for OsArg {
            #[inline]
            fn from(value: $owned) -> Self {
                Self::from(&*value)
            }
        }

        impl From<&$owned> for OsArg {
            #[inline]
            fn from(value: &$owned) -> Self {
                Self::from(&**value)
            }
        }
    };
}

from!(Path, Path, PathBuf);
from!(Str, str, String);
from!(RStr, RStr, RString);
from!(OsStr, OsStr, OsString);

pub(crate) struct Command {
    pub(crate) command: OsArg,
    pub(crate) args: Vec<OsArg>,
    current_dir: Option<PathBuf>,
    stdin: Option<Stdio>,
    stdout: Option<Stdio>,
    stderr: Option<Stdio>,
    pub(crate) env: Vec<(OsString, OsArg)>,
    pub(crate) env_remove: Vec<OsString>,
}

impl Command {
    pub(crate) fn new<S>(command: S) -> Self
    where
        S: Into<OsArg>,
    {
        Self {
            command: command.into(),
            args: Vec::new(),
            current_dir: None,
            stdin: None,
            stdout: None,
            stderr: None,
            env: Vec::new(),
            env_remove: Vec::new(),
        }
    }

    /// Add an argument to the command.
    pub(crate) fn arg<S>(&mut self, arg: S) -> &mut Self
    where
        S: Into<OsArg>,
    {
        self.args.push(arg.into());
        self
    }

    /// Add arguments to the command.
    pub(crate) fn args<I>(&mut self, args: I) -> &mut Self
    where
        I: IntoIterator<Item: Into<OsArg>>,
    {
        for arg in args {
            self.args.push(arg.into());
        }

        self
    }

    /// Add an environment variable to the command.
    pub(crate) fn env<K, V>(&mut self, key: K, value: V) -> &mut Self
    where
        K: AsRef<OsStr>,
        V: Into<OsArg>,
    {
        self.env.push((key.as_ref().to_owned(), value.into()));
        self
    }

    /// Mark an environment variable to be removed.
    pub(crate) fn env_remove<K>(&mut self, key: K) -> &mut Self
    where
        K: AsRef<OsStr>,
    {
        self.env_remove.push(key.as_ref().to_owned());
        self
    }

    pub(crate) fn current_dir<P>(&mut self, dir: P) -> &mut Self
    where
        P: AsRef<Path>,
    {
        self.current_dir = Some(dir.as_ref().to_owned());
        self
    }

    /// Clone the command's program, arguments, working directory, and
    /// environment variables, leaving stdio handles unset.
    pub(crate) fn clone_config(&self) -> Self {
        Self {
            command: self.command.clone(),
            args: self.args.clone(),
            current_dir: self.current_dir.clone(),
            stdin: None,
            stdout: None,
            stderr: None,
            env: self.env.clone(),
            env_remove: self.env_remove.clone(),
        }
    }

    /// Take the configured stdin handle, if any.
    pub(crate) fn take_stdin(&mut self) -> Option<Stdio> {
        self.stdin.take()
    }

    #[tracing::instrument(skip_all, fields(command = self.display().abbreviated().to_string(), current_dir = ?self.current_dir_repr()))]
    pub(crate) fn spawn(&mut self) -> Result<Child> {
        let mut command = self.command();
        let result = command.spawn();
        let child =
            result.with_context(|| anyhow!("Spawning `{}`", self.display().abbreviated()))?;
        Ok(Child { child })
    }

    #[tracing::instrument(skip_all, fields(command = self.display().abbreviated().to_string(), current_dir = ?self.current_dir_repr()))]
    pub(crate) fn status(&mut self) -> Result<ExitStatus> {
        let mut command = self.command();
        let result = command.status();
        let status =
            result.with_context(|| anyhow!("Executing `{}`", self.display().abbreviated()))?;
        tracing::trace!(status = status.to_string());
        Ok(status)
    }

    #[tracing::instrument(skip_all, fields(command = self.display().abbreviated().to_string(), current_dir = ?self.current_dir_repr()))]
    pub(crate) fn output(&mut self) -> Result<Output> {
        let mut command = self.command();
        let output = command.output();
        let output =
            output.with_context(|| anyhow!("Executing `{}`", self.display().abbreviated()))?;
        tracing::trace!(status = output.status.to_string());
        Ok(output)
    }

    /// Run the command and capture its stdout and stderr merged into a single
    /// byte stream in chronological order.
    #[tracing::instrument(skip_all, fields(command = self.display().abbreviated().to_string(), current_dir = ?self.current_dir_repr()))]
    pub(crate) async fn merged_output_async(&mut self) -> Result<MergedOutput> {
        let command = self.command();
        let display = self.display().abbreviated().to_string();
        let output = tokio::task::spawn_blocking(move || run_merged(command))
            .await
            .context("Command worker panicked")?
            .with_context(|| anyhow!("Executing `{display}`"))?;
        tracing::trace!(status = output.status.to_string());
        Ok(output)
    }

    /// Run the command and capture its stdout and stderr merged into a single
    /// byte stream in chronological order.
    #[tracing::instrument(skip_all, fields(command = self.display().abbreviated().to_string(), current_dir = ?self.current_dir_repr()))]
    pub(crate) fn merged_output(&mut self) -> Result<MergedOutput> {
        let command = self.command();
        let output = run_merged(command)
            .with_context(|| anyhow!("Executing `{}`", self.display().abbreviated()))?;
        tracing::trace!(status = output.status.to_string());
        Ok(output)
    }

    /// Run the command like [`Command::status`] without disturbing a live TUI
    /// progress display.
    ///
    /// While one is shown the output of the command is captured, and only
    /// printed if the command fails. Otherwise it is passed through as is.
    pub(crate) fn status_in_tui(&mut self) -> Result<ExitStatus> {
        self.status_captured_if(crate::tui::is_active(), crate::tui::write_stderr)
    }

    /// Run the command, capturing its output if `capture` is set and handing
    /// it to `on_failure` if the command fails.
    fn status_captured_if(
        &mut self,
        capture: bool,
        on_failure: impl FnOnce(&[u8]),
    ) -> Result<ExitStatus> {
        if !capture {
            return self.status();
        }

        Ok(self.merged_output()?.report_failure(on_failure))
    }

    pub(crate) fn stdin<T>(&mut self, stdin: T) -> &mut Self
    where
        T: Into<Stdio>,
    {
        self.stdin = Some(stdin.into());
        self
    }

    /// Test if stdin has been configured, otherwise it is inherited.
    #[cfg(all(test, unix))]
    pub(crate) fn has_stdin(&self) -> bool {
        self.stdin.is_some()
    }

    pub(crate) fn stdout<T>(&mut self, stdout: T) -> &mut Self
    where
        T: Into<Stdio>,
    {
        self.stdout = Some(stdout.into());
        self
    }

    pub(crate) fn stderr<T>(&mut self, stderr: T) -> &mut Self
    where
        T: Into<Stdio>,
    {
        self.stderr = Some(stderr.into());
        self
    }

    fn command(&mut self) -> std::process::Command {
        let mut command = std::process::Command::new(self.command.to_os_str());

        for arg in &self.args {
            command.arg(arg.to_os_str());
        }

        if let Some(current_dir) = &self.current_dir {
            command.current_dir(current_dir);
        }

        if let Some(stdin) = self.stdin.take() {
            command.stdin(stdin);
        }

        if let Some(stdout) = self.stdout.take() {
            command.stdout(stdout);
        }

        if let Some(stderr) = self.stderr.take() {
            command.stderr(stderr);
        }

        for (key, value) in &self.env {
            command.env(key, value.to_os_str());
        }

        for key in &self.env_remove {
            command.env_remove(key);
        }

        command
    }

    /// Display the current command as a bash command.
    #[inline]
    pub(crate) fn display(&self) -> Display<'_> {
        self.display_with(Shell::Bash)
    }

    /// Build a command representation.
    pub(crate) fn display_with(&self, shell: Shell) -> Display<'_> {
        Display {
            inner: self,
            shell,
            exposed: false,
            abbreviate: false,
            label: None,
        }
    }

    /// Current dir representation.
    fn current_dir_repr(&self) -> Option<Cow<'_, str>> {
        Some(Cow::Owned(self.current_dir.as_ref()?.tilde().to_string()))
    }
}

impl fmt::Debug for Command {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Command")
            .field("command", &self.command)
            .field("args", &self.args)
            .field("current_dir", &self.current_dir)
            .finish()
    }
}

pub(crate) struct Child {
    child: std::process::Child,
}

impl Child {
    pub(crate) fn stdin(&mut self) -> Result<ChildStdin> {
        self.child.stdin.take().context("Missing stdin")
    }

    pub(crate) fn stdout(&mut self) -> Result<ChildStdout> {
        self.child.stdout.take().context("Missing stdout")
    }

    pub(crate) fn stderr(&mut self) -> Result<ChildStderr> {
        self.child.stderr.take().context("Missing stderr")
    }

    pub(crate) fn wait(&mut self) -> Result<ExitStatus> {
        let status = self.child.wait()?;
        tracing::trace!(?status);
        Ok(status)
    }

    pub(crate) fn wait_with_output(self) -> Result<Output> {
        let output = self.child.wait_with_output()?;
        tracing::trace!(?output.status);
        Ok(output)
    }
}

/// Arguments longer than this many bytes are abbreviated by
/// [`Display::abbreviated`].
const ABBREVIATE_LEN: usize = 100;

pub(crate) struct Display<'a> {
    inner: &'a Command,
    shell: Shell,
    exposed: bool,
    abbreviate: bool,
    label: Option<&'a str>,
}

impl<'a> Display<'a> {
    /// Configure display to be exposed.
    pub(crate) fn with_exposed(self, exposed: bool) -> Self {
        Self { exposed, ..self }
    }

    /// Abbreviate long arguments, such as scripts, as a placeholder like
    /// `<1234 bytes>`.
    ///
    /// An argument is abbreviated if it spans multiple lines or is longer
    /// than [`ABBREVIATE_LEN`] bytes. The result is meant for logs and errors,
    /// so it is not a command which can be copied and run.
    pub(crate) fn abbreviated(self) -> Self {
        Self {
            abbreviate: true,
            ..self
        }
    }

    /// Abbreviate long arguments with a label describing them, as a
    /// placeholder like `<script, 1234 bytes>`.
    pub(crate) fn abbreviated_as(self, label: &'a str) -> Self {
        Self {
            abbreviate: true,
            label: Some(label),
            ..self
        }
    }
}

impl fmt::Display for Display<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let lossy = if self.exposed {
            self.inner.command.to_exposed_lossy()
        } else {
            self.inner.command.to_string_lossy()
        };

        let lossy = if self.abbreviate {
            tilde::abbreviate_str(lossy.as_ref())
        } else {
            lossy
        };

        let escaped = self.shell.escape(lossy.as_ref());

        if let (Shell::Powershell, Cow::Owned(..)) = (self.shell, &escaped) {
            "& ".fmt(f)?;
        }

        f.write_str(&escaped)?;

        for arg in &self.inner.args {
            f.write_char(' ')?;

            let lossy = if self.exposed {
                arg.to_exposed_lossy()
            } else {
                arg.to_string_lossy()
            };

            if self.abbreviate && (lossy.len() > ABBREVIATE_LEN || lossy.contains('\n')) {
                match self.label {
                    Some(label) => write!(f, "<{label}, {} bytes>", lossy.len())?,
                    None => write!(f, "<{} bytes>", lossy.len())?,
                }

                continue;
            }

            let lossy = if self.abbreviate {
                tilde::abbreviate_str(lossy.as_ref())
            } else {
                lossy
            };

            let escaped = self.shell.escape(lossy.as_ref());
            f.write_str(&escaped)?;
        }

        Ok(())
    }
}

/// Captured exit status and merged stdout+stderr output of a process.
pub(crate) struct MergedOutput {
    pub(crate) status: ExitStatus,
    pub(crate) output: Vec<u8>,
}

impl MergedOutput {
    /// Hand any output to `on_failure` if the process failed, ending it with a
    /// newline.
    fn report_failure(mut self, on_failure: impl FnOnce(&[u8])) -> ExitStatus {
        if !self.status.success() && !self.output.is_empty() {
            if !self.output.ends_with(b"\n") {
                self.output.push(b'\n');
            }

            on_failure(&self.output);
        }

        self.status
    }
}

/// A pipe with one write end for stdout and one for stderr.
fn merged_pipe() -> io::Result<(PipeReader, PipeWriter, PipeWriter)> {
    let (reader, stdout) = io::pipe()?;
    let stderr = stdout.try_clone()?;
    Ok((reader, stdout, stderr))
}

fn run_merged(mut command: std::process::Command) -> io::Result<MergedOutput> {
    let (reader, stdout, stderr) = merged_pipe()?;

    command.stdout(Stdio::from(stdout));
    command.stderr(Stdio::from(stderr));

    let mut child = command.spawn()?;
    // Drop the parent's copies of the pipe write ends so `read_to_end` observes
    // EOF once the child exits.
    drop(command);

    read_merged(reader, || child.wait())
}

fn read_merged(
    mut reader: impl Read,
    wait: impl FnOnce() -> io::Result<ExitStatus>,
) -> io::Result<MergedOutput> {
    let mut output = Vec::new();
    reader.read_to_end(&mut output)?;
    let status = wait()?;

    Ok(MergedOutput { status, output })
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    use std::io::Write;
    #[cfg(unix)]
    use std::os::unix::process::ExitStatusExt;
    #[cfg(unix)]
    use std::process::ExitStatus;

    use super::Command;
    #[cfg(unix)]
    use super::{MergedOutput, merged_pipe, read_merged};
    use crate::shell::Shell;

    #[cfg(unix)]
    fn exit(code: i32) -> ExitStatus {
        ExitStatus::from_raw(code << 8)
    }

    #[cfg(unix)]
    #[test]
    fn captured_output_is_reported_only_on_failure() {
        let report = |code, output: &[u8]| {
            let mut printed = None;

            let status = MergedOutput {
                status: exit(code),
                output: output.to_vec(),
            }
            .report_failure(|bytes| printed = Some(bytes.to_vec()));

            assert_eq!(status.code(), Some(code));
            printed
        };

        assert_eq!(report(0, b"   Compiling demo v0.1.0\ndone\n"), None);
        assert_eq!(report(3, b""), None);
        assert_eq!(
            report(3, b"out\nerr\ntail").as_deref(),
            Some(&b"out\nerr\ntail\n"[..])
        );
        assert_eq!(report(3, b"out\n").as_deref(), Some(&b"out\n"[..]));
    }

    #[test]
    fn abbreviate_long_arguments() {
        let script = "set -e\necho hello\n";
        let long = "x".repeat(101);

        let mut command = Command::new("ssh");
        command
            .arg("host")
            .arg(script)
            .arg(&long)
            .arg("x".repeat(100));

        let literal = command.display_with(Shell::Bash).to_string();
        assert!(literal.contains("echo hello"));
        assert!(literal.contains(&long));

        assert_eq!(
            command.display_with(Shell::Bash).abbreviated().to_string(),
            format!("ssh host <18 bytes> <101 bytes> {}", "x".repeat(100))
        );

        assert_eq!(
            command
                .display_with(Shell::Bash)
                .abbreviated_as("remote script")
                .to_string(),
            format!(
                "ssh host <remote script, 18 bytes> <remote script, 101 bytes> {}",
                "x".repeat(100)
            )
        );
    }

    #[cfg(unix)]
    #[test]
    fn merged_output_combines_stdout_and_stderr() {
        let (reader, mut stdout, mut stderr) = merged_pipe().unwrap();

        stdout.write_all(b"out1\n").unwrap();
        stderr.write_all(b"err1\n").unwrap();
        stdout.write_all(b"out2\n").unwrap();
        drop((stdout, stderr));

        let merged = read_merged(reader, || Ok(exit(3))).unwrap();
        assert_eq!(merged.status.code(), Some(3));
        assert_eq!(
            String::from_utf8(merged.output).unwrap(),
            "out1\nerr1\nout2\n"
        );
    }
}
