use std::borrow::Cow;
use std::ffi::{OsStr, OsString};
use std::fmt;
use std::fmt::Write;
use std::io::{self, PipeReader, PipeWriter, Read, Write as _};
use std::path::{Component, Path, PathBuf};
use std::process::{ChildStderr, ChildStdin, ChildStdout, ExitStatus, Output, Stdio};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;

use fanfare::Scope;

use crate::error::{Context, Message, Result};

use crate::rstr::{RStr, RString, Redactor, Secrets};
use crate::shell::Shell;
use crate::terminal;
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

/// How a command is shown with `--verbose`.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Shown {
    /// With `-V`.
    #[default]
    Work,
    /// With `-VV`.
    Lookup,
    /// By whoever runs it.
    Never,
}

/// A command, which is shown with `--verbose` however it is run: as it starts,
/// what it prints as it comes, and how it ended.
pub(crate) struct Command {
    pub(crate) command: OsArg,
    pub(crate) args: Vec<OsArg>,
    pub(crate) current_dir: Option<PathBuf>,
    stdin: Option<Stdio>,
    stdout: Option<Stdio>,
    stderr: Option<Stdio>,
    pub(crate) env: Vec<(OsString, OsArg)>,
    pub(crate) env_remove: Vec<OsString>,
    shown: Shown,
    secret_output: bool,
    /// What is hidden in the command, unless it is every known secret.
    secrets: Option<Arc<Secrets>>,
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
            shown: Shown::default(),
            secret_output: false,
            secrets: None,
        }
    }

    /// Mark this as something kick looks up for itself, such as `git rev-parse`
    /// or `rustc --version`, rather than the work which was asked for. It takes
    /// `-VV` to show it.
    pub(crate) fn lookup(&mut self) -> &mut Self {
        self.shown = Shown::Lookup;
        self
    }

    /// Leave it to the caller to show the command, its output and its status.
    pub(crate) fn shown_by_caller(&mut self) -> &mut Self {
        self.shown = Shown::Never;
        self
    }

    /// Never show what the command prints, since it contains secrets.
    pub(crate) fn secret_output(&mut self) -> &mut Self {
        self.secret_output = true;
        self
    }

    /// Hide `secrets` in the command itself where it is shown, such as in errors
    /// and logs, rather than those which are known.
    pub(crate) fn hide(&mut self, secrets: Arc<Secrets>) -> &mut Self {
        self.secrets = Some(secrets);
        self
    }

    fn secrets(&self) -> Arc<Secrets> {
        self.secrets.clone().unwrap_or_else(terminal::secrets)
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

    /// Set the directory to run in, where an empty path is the current one.
    pub(crate) fn current_dir<P>(&mut self, dir: P) -> &mut Self
    where
        P: AsRef<Path>,
    {
        let dir = dir.as_ref();

        // NB: The parent of a relative path like `Cargo.lock` is empty, which
        // the system refuses to run a command in as if it doesn't exist.
        let dir = if dir.as_os_str().is_empty() {
            Path::new(".")
        } else {
            dir
        };

        self.current_dir = Some(dir.to_owned());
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
            shown: self.shown,
            secret_output: self.secret_output,
            secrets: self.secrets.clone(),
        }
    }

    /// Take the configured stdin handle, if any.
    pub(crate) fn take_stdin(&mut self) -> Option<Stdio> {
        self.stdin.take()
    }

    /// How many times `--verbose` is needed to show the command, unless it
    /// isn't to be shown.
    fn level(&self) -> Option<u8> {
        match self.shown {
            Shown::Work => Some(1),
            Shown::Lookup => Some(2),
            Shown::Never => None,
        }
    }

    /// Show with `scope` that the command starts, unless it isn't to be shown
    /// with `--verbose` given `verbose` times.
    fn log_in(&self, scope: &Scope, verbose: u8) -> CommandLog {
        if self.level().is_none_or(|level| verbose < level) {
            return CommandLog::default();
        }

        let log = CommandLog::start(scope, None, &self.command_line(Shell::native()));

        if self.secret_output {
            _ = log.output().write_all(b"<secret>\n");
        }

        log
    }

    /// Where what the command prints is shown as it comes, if it is.
    fn tee(&self, log: &CommandLog) -> Option<CommandOutput> {
        (log.is_shown() && !self.secret_output).then(|| log.output())
    }

    /// Start the command, shown with `scope`.
    ///
    /// It ends once waited for. Showing what it prints in the meantime is up to
    /// whoever reads it, through [`Child::log`].
    #[tracing::instrument(skip_all, fields(command = self.display().abbreviated().to_string(), current_dir = ?self.current_dir_repr()))]
    pub(crate) fn spawn(&mut self, scope: &Scope) -> Result<Child> {
        let log = self.log_in(scope, terminal::verbose());
        let secret_output = self.secret_output;

        let child = self
            .command()
            .spawn()
            .inspect_err(|error| log.not_started(error))
            .with_context(|| Message::Spawning {
                program: self.command.to_string_lossy().into_owned(),
                command: self.display().abbreviated().to_string(),
            })?;

        Ok(Child {
            child,
            log,
            secret_output,
        })
    }

    /// Run the command, shown with `scope`. It writes straight to the terminal
    /// unless its output is redirected, so nothing is drawn while it runs.
    pub(crate) fn status(&mut self, scope: &Scope) -> Result<ExitStatus> {
        self.status_in(scope, terminal::verbose())
    }

    /// Like [`Command::status`], showing the command with `scope` if
    /// `--verbose` is given `verbose` times, as many as it takes.
    #[tracing::instrument(skip_all, fields(command = self.display().abbreviated().to_string(), current_dir = ?self.current_dir_repr()))]
    pub(crate) fn status_in(&mut self, scope: &Scope, verbose: u8) -> Result<ExitStatus> {
        let inherits = self.stdout.is_none() || self.stderr.is_none();
        let log = self.log_in(scope, verbose);
        let mut command = self.command();

        let result = {
            let _terminal = inherits.then(|| scope.interactive());
            command.status()
        };

        let status = result
            .inspect_err(|error| log.not_started(error))
            .with_context(|| Message::Executing {
                program: self.command.to_string_lossy().into_owned(),
                command: self.display().abbreviated().to_string(),
            })?;

        log.finish(status);
        tracing::trace!(status = status.to_string());
        Ok(status)
    }

    #[tracing::instrument(skip_all, fields(command = self.display().abbreviated().to_string(), current_dir = ?self.current_dir_repr()))]
    pub(crate) fn output(&mut self, scope: &Scope) -> Result<Output> {
        let log = self.log_in(scope, terminal::verbose());

        let result = match (self.tee(&log), self.tee(&log)) {
            (Some(stdout), Some(stderr)) => {
                // NB: These are the defaults of `std::process::Command::output`.
                self.stdin.get_or_insert_with(Stdio::null);
                self.stdout.get_or_insert_with(Stdio::piped);
                self.stderr.get_or_insert_with(Stdio::piped);

                self.command()
                    .spawn()
                    .and_then(|child| output_of(child, stdout, stderr))
            }
            _ => self.command().output(),
        };

        let output = result
            .inspect_err(|error| log.not_started(error))
            .with_context(|| Message::Executing {
                program: self.command.to_string_lossy().into_owned(),
                command: self.display().abbreviated().to_string(),
            })?;

        log.finish(output.status);
        tracing::trace!(status = output.status.to_string());
        Ok(output)
    }

    /// Run the command and capture its stdout and stderr merged in the order
    /// they are printed, which is also written to `tee` as it comes. Showing the
    /// command is up to the caller.
    #[tracing::instrument(skip_all, fields(command = self.display().abbreviated().to_string(), current_dir = ?self.current_dir_repr()))]
    pub(crate) fn merged_output_to(&mut self, tee: Option<CommandOutput>) -> Result<MergedOutput> {
        let output = run_merged(self.command(), tee).with_context(|| Message::Executing {
            program: self.command.to_string_lossy().into_owned(),
            command: self.display().abbreviated().to_string(),
        })?;

        tracing::trace!(status = output.status.to_string());
        Ok(output)
    }

    /// Like [`Command::merged_output_to`], showing the command by itself and
    /// returning how it was shown.
    #[tracing::instrument(skip_all, fields(command = self.display().abbreviated().to_string(), current_dir = ?self.current_dir_repr()))]
    fn merged_output(&mut self, scope: &Scope) -> Result<(MergedOutput, CommandLog)> {
        let log = self.log_in(scope, terminal::verbose());
        let tee = self.tee(&log);

        let output = run_merged(self.command(), tee)
            .inspect_err(|error| log.not_started(error))
            .with_context(|| Message::Executing {
                program: self.command.to_string_lossy().into_owned(),
                command: self.display().abbreviated().to_string(),
            })?;

        log.finish(output.status);
        tracing::trace!(status = output.status.to_string());
        Ok((output, log))
    }

    /// Run the command with what it prints captured, which `scope` shows if it
    /// fails.
    pub(crate) fn status_captured(&mut self, scope: &Scope) -> Result<ExitStatus> {
        let secret_output = self.secret_output;
        let (merged, log) = self.merged_output(scope)?;
        merged.report_failure(scope, log.is_shown() || secret_output);
        Ok(merged.status)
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
            abbreviate: false,
            quoted: false,
            label: None,
        }
    }

    /// The command as a line which can be pasted into a shell, including its
    /// directory unless it is the current one, and the environment set for it.
    /// Secrets are redacted.
    pub(crate) fn command_line(&self, shell: Shell) -> String {
        self.command_line_from(shell, std::env::current_dir().ok().as_deref())
    }

    fn command_line_from(&self, shell: Shell, current_dir: Option<&Path>) -> String {
        let env = self
            .env
            .iter()
            .map(|(key, value)| (key.to_string_lossy(), value.to_string_lossy()))
            .collect::<Vec<_>>();

        let unset = self.env_remove.iter().map(|key| key.to_string_lossy());

        let dir = self
            .current_dir
            .as_deref()
            .filter(|dir| !current_dir.is_some_and(|current| is_same_dir(current, dir)))
            .map(|dir| shell.quote(&dir.to_string_lossy()).into_owned());

        let mut out = String::new();

        match shell {
            Shell::Bash => {
                // NB: Only `env` can unset variables, or set ones which bash
                // has no syntax for.
                if !self.env_remove.is_empty() || !env.iter().all(|(key, _)| is_identifier(key)) {
                    out.push_str("env ");

                    for key in unset {
                        _ = write!(out, "-u {} ", shell.quote(&key));
                    }

                    for (key, value) in &env {
                        _ = write!(out, "{} ", shell.quote(&format!("{key}={value}")));
                    }
                } else {
                    for (key, value) in &env {
                        _ = write!(out, "{key}={} ", shell.quote(value));
                    }
                }

                _ = write!(out, "{}", self.display_with(shell).quoted());

                match dir {
                    Some(dir) => format!("(cd {dir} && {out})"),
                    None => out,
                }
            }
            Shell::Powershell => {
                if let Some(dir) = dir {
                    _ = write!(out, "cd {dir}; ");
                }

                for key in unset {
                    _ = write!(out, "${{env:{key}}} = $null; ");
                }

                for (key, value) in &env {
                    _ = write!(out, "${{env:{key}}} = {}; ", shell.escape_string(value));
                }

                _ = write!(out, "{}", self.display_with(shell).quoted());
                out
            }
        }
    }

    /// Current dir representation.
    fn current_dir_repr(&self) -> Option<Cow<'_, str>> {
        let dir = self.current_dir.as_ref()?.tilde().to_string();
        Some(Cow::Owned(self.secrets().hide(&dir).into_owned()))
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

/// Whether `dir`, which might be relative to `current`, is the same directory.
fn is_same_dir(current: &Path, dir: &Path) -> bool {
    fn components(path: &Path) -> impl Iterator<Item = Component<'_>> {
        path.components().filter(|c| *c != Component::CurDir)
    }

    components(&current.join(dir)).eq(components(current))
}

fn is_identifier(name: &str) -> bool {
    !name.starts_with(|c: char| c.is_ascii_digit())
        && !name.is_empty()
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

pub(crate) struct Child {
    child: std::process::Child,
    log: CommandLog,
    secret_output: bool,
}

impl Child {
    /// How the command is shown, through which a reader of its output shows it.
    pub(crate) fn log(&self) -> &CommandLog {
        &self.log
    }

    pub(crate) fn stdin(&mut self) -> Result<ChildStdin> {
        self.child.stdin.take().context(Message::MissingStdin)
    }

    pub(crate) fn stdout(&mut self) -> Result<ChildStdout> {
        self.child.stdout.take().context(Message::MissingStdout)
    }

    pub(crate) fn stderr(&mut self) -> Result<ChildStderr> {
        self.child.stderr.take().context(Message::MissingStderr)
    }

    pub(crate) fn wait(&mut self) -> Result<ExitStatus> {
        let status = self.child.wait().context(Message::WaitingForCommand)?;
        self.log.finish(status);
        tracing::trace!(?status);
        Ok(status)
    }

    pub(crate) fn wait_with_output(self) -> Result<Output> {
        let output = if self.log.is_shown() && !self.secret_output {
            output_of(self.child, self.log.output(), self.log.output())
                .context(Message::WaitingForCommand)?
        } else {
            self.child
                .wait_with_output()
                .context(Message::WaitingForCommand)?
        };

        self.log.finish(output.status);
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
    abbreviate: bool,
    quoted: bool,
    label: Option<&'a str>,
}

impl<'a> Display<'a> {
    /// Quote control characters too, so that the command can be printed as it is.
    fn quoted(self) -> Self {
        Self {
            quoted: true,
            ..self
        }
    }

    fn escape<'b>(&self, source: &'b str) -> Cow<'b, str> {
        if self.quoted {
            self.shell.quote(source)
        } else {
            self.shell.escape(source)
        }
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
        let secrets = self.inner.secrets();
        let lossy = self.inner.command.to_string_lossy();
        let lossy = secrets.hide(&lossy);

        let lossy = if self.abbreviate {
            tilde::abbreviate_str(lossy.as_ref())
        } else {
            lossy
        };

        let escaped = self.escape(lossy.as_ref());

        if let (Shell::Powershell, Cow::Owned(..)) = (self.shell, &escaped) {
            "& ".fmt(f)?;
        }

        f.write_str(&escaped)?;

        for arg in &self.inner.args {
            f.write_char(' ')?;

            let lossy = arg.to_string_lossy();
            let lossy = secrets.hide(&lossy);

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

            let escaped = self.escape(lossy.as_ref());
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
    /// Have `scope` show why the command failed, if it did, along with its
    /// output unless that is `shown` already or never to be.
    fn report_failure(&self, scope: &Scope, shown: bool) {
        if !self.status.success() {
            let output = if shown { &[][..] } else { &self.output };
            command_failed(scope, describe_status(self.status), output);
        }
    }
}

/// How a status is told, which unlike its `Display` is the same everywhere.
pub(crate) fn describe_status(status: ExitStatus) -> String {
    match status.code() {
        Some(code) => format!("exit code {code}"),
        None => status.to_string(),
    }
}

/// Show with `scope` what a command printed with secrets hidden, since the
/// command failed with `status`. Leave `output` empty if it was already shown.
pub(crate) fn command_failed(scope: &Scope, status: impl fmt::Display, output: &[u8]) {
    if !output.is_empty() {
        scope.output(terminal::secrets().hide_bytes(output));
    }

    scope.result(status);
}

/// How a command is shown with a task or step: as it starts, what it prints and
/// how it ends. Clones are of the same command.
///
/// It is shown if the task or step fails, or with `--verbose`.
#[derive(Clone, Default)]
pub(crate) struct CommandLog {
    /// Not set if the command isn't shown.
    inner: Option<Arc<CommandLogInner>>,
}

struct CommandLogInner {
    scope: Scope,
    /// What is hidden in what the command prints.
    secrets: Arc<Secrets>,
    ended: AtomicBool,
}

impl CommandLog {
    /// Show with `scope` that a command starts, on `host` unless it is this
    /// system. It should be quoted. Every known secret is hidden in it and in
    /// what it prints.
    ///
    /// What it prints goes to [`output`], and [`finish`] ends it.
    ///
    /// [`output`]: Self::output
    /// [`finish`]: Self::finish
    pub(crate) fn start(scope: &Scope, host: Option<&str>, command: &str) -> Self {
        Self::start_hiding(scope, host, command, terminal::secrets())
    }

    /// Like [`CommandLog::start`], hiding `secrets` rather than those which are
    /// known.
    pub(crate) fn start_hiding(
        scope: &Scope,
        host: Option<&str>,
        command: &str,
        secrets: Arc<Secrets>,
    ) -> Self {
        scope.output(command_line(host, &secrets.hide(command)));

        Self {
            inner: Some(Arc::new(CommandLogInner {
                scope: scope.clone(),
                secrets,
                ended: AtomicBool::new(false),
            })),
        }
    }

    /// Like [`CommandLog::start`], if `--verbose` is given `level` times.
    pub(crate) fn start_by_level(
        scope: &Scope,
        level: u8,
        host: Option<&str>,
        command: impl FnOnce() -> String,
    ) -> Self {
        if terminal::verbose() < level {
            return Self::default();
        }

        Self::start(scope, host, &command())
    }

    /// Whether the command is shown, in which case so is what it prints.
    pub(crate) fn is_shown(&self) -> bool {
        self.inner.is_some()
    }

    /// Where to write what the command prints, one for each stream so that
    /// their lines stay whole.
    pub(crate) fn output(&self) -> CommandOutput {
        CommandOutput {
            log: self.clone(),
            redactor: self.inner.as_ref().map(|inner| inner.secrets.redactor()),
            partial: Vec::new(),
        }
    }

    /// Show how the command ended.
    pub(crate) fn finish(&self, status: ExitStatus) {
        self.end(&describe_status(status));
    }

    /// Show how the command ended, by its exit code.
    pub(crate) fn finish_code(&self, code: i32) {
        self.end(&format!("exit code {code}"));
    }

    /// Show that the command could not be started.
    pub(crate) fn not_started(&self, error: impl fmt::Display) {
        self.end(&format!("not started: {error}"));
    }

    fn end(&self, status: &str) {
        if let Some(inner) = &self.inner
            && !inner.ended.swap(true, Ordering::Relaxed)
        {
            inner.scope.output(format!("ended with {status}\n"));
        }
    }
}

fn command_line(host: Option<&str>, command: &str) -> String {
    match host {
        Some(host) => format!("{host}$ {command}\n"),
        None => format!("$ {command}\n"),
    }
}

/// Shows what is written to it as printed by a command, see
/// [`CommandLog::output`].
pub(crate) struct CommandOutput {
    log: CommandLog,
    redactor: Option<Redactor>,
    /// What is written after the last whole line.
    partial: Vec<u8>,
}

impl CommandOutput {
    fn show(&mut self, bytes: &[u8]) {
        if let Some(log) = &self.log.inner {
            self.partial.extend_from_slice(bytes);

            if let Some(end) = self.partial.iter().rposition(|&b| b == b'\n') {
                let end = end.saturating_add(1);
                let rest = self.partial.get(end..).unwrap_or_default().to_vec();
                self.partial.truncate(end);
                log.scope.output(std::mem::replace(&mut self.partial, rest));
            }
        }
    }
}

impl io::Write for CommandOutput {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        match &mut self.redactor {
            Some(redactor) => {
                let redacted = redactor.push(bytes);
                self.show(&redacted);
            }
            None => self.show(bytes),
        }

        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Drop for CommandOutput {
    fn drop(&mut self) {
        if let Some(redactor) = &mut self.redactor {
            let rest = redactor.finish();
            self.show(&rest);
        }

        if let Some(log) = &self.log.inner
            && !self.partial.is_empty()
        {
            let mut partial = std::mem::take(&mut self.partial);
            partial.push(b'\n');
            log.scope.output(partial);
        }
    }
}

/// A pipe with one write end for stdout and one for stderr.
fn merged_pipe() -> io::Result<(PipeReader, PipeWriter, PipeWriter)> {
    let (reader, stdout) = io::pipe()?;
    let stderr = stdout.try_clone()?;
    Ok((reader, stdout, stderr))
}

fn run_merged(
    mut command: std::process::Command,
    tee: Option<impl io::Write>,
) -> io::Result<MergedOutput> {
    let (reader, stdout, stderr) = merged_pipe()?;

    command.stdout(Stdio::from(stdout));
    command.stderr(Stdio::from(stderr));

    let mut child = command.spawn()?;
    // Drop the parent's copies of the pipe write ends so that reading observes
    // EOF once the child exits.
    drop(command);

    read_merged(reader, tee, || child.wait())
}

fn read_merged(
    reader: impl Read,
    tee: Option<impl io::Write>,
    wait: impl FnOnce() -> io::Result<ExitStatus>,
) -> io::Result<MergedOutput> {
    let output = read_tee(reader, tee)?;
    let status = wait()?;

    Ok(MergedOutput { status, output })
}

/// Read to the end, writing to `tee` as it comes.
fn read_tee(mut reader: impl Read, tee: Option<impl io::Write>) -> io::Result<Vec<u8>> {
    let mut output = Vec::new();

    let Some(mut tee) = tee else {
        reader.read_to_end(&mut output)?;
        return Ok(output);
    };

    let mut buf = vec![0; 8192];

    loop {
        let n = match reader.read(&mut buf) {
            Ok(0) => return Ok(output),
            Ok(n) => n,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        };

        let read = buf.get(..n).unwrap_or_default();
        tee.write_all(read)?;
        output.extend_from_slice(read);
    }
}

/// Wait for a process, reading whichever of its streams are piped at the same
/// time and writing them to `stdout` and `stderr` as they come.
fn output_of(
    mut child: std::process::Child,
    stdout: impl io::Write,
    stderr: impl io::Write + Send,
) -> io::Result<Output> {
    drop(child.stdin.take());

    let (child_stdout, child_stderr) = (child.stdout.take(), child.stderr.take());

    let (stdout, stderr) = thread::scope(|scope| {
        let stderr = scope.spawn(|| child_stderr.map(|r| read_tee(r, Some(stderr))).transpose());
        let stdout = child_stdout.map(|r| read_tee(r, Some(stdout))).transpose();

        let stderr = stderr
            .join()
            .unwrap_or_else(|_| Err(io::Error::other("stderr reader panicked")));

        (stdout, stderr)
    });

    let status = child.wait()?;

    Ok(Output {
        status,
        stdout: stdout?.unwrap_or_default(),
        stderr: stderr?.unwrap_or_default(),
    })
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::io::{self, Read, Write};
    #[cfg(unix)]
    use std::os::unix::process::ExitStatusExt;
    use std::path::Path;
    #[cfg(unix)]
    use std::process::ExitStatus;
    use std::sync::Arc;

    #[cfg(unix)]
    use fanfare::testing::Outcome;

    use super::{Command, CommandLog, command_failed, read_tee};
    #[cfg(unix)]
    use super::{MergedOutput, merged_pipe, read_merged};
    use crate::rstr::{RString, Secrets};
    use crate::shell::Shell;
    use crate::terminal;

    #[cfg(unix)]
    fn exit(code: i32) -> ExitStatus {
        ExitStatus::from_raw(code << 8)
    }

    #[test]
    fn commands_are_shown_by_level() {
        let ((), shown) = terminal::capture(1, |scope| {
            let group = scope.group("build", 1);
            let task = group.task("a");

            let log = CommandLog::start(&task, Some("host"), "cargo build");
            _ = std::io::Write::write_all(&mut log.output(), b"compiling\npartial");
            log.end("exit code 0");

            assert!(Command::new("cargo").log_in(&task, 1).is_shown());
            assert!(!Command::new("git").lookup().log_in(&task, 1).is_shown());
            assert!(
                !Command::new("ssh")
                    .shown_by_caller()
                    .log_in(&task, 2)
                    .is_shown()
            );

            task.ok();
        });

        let output = shown.group("build").task("a").output();

        assert_eq!(
            String::from_utf8_lossy(output),
            "host$ cargo build\ncompiling\npartial\nended with exit code 0\n$ cargo\n"
        );
    }

    #[test]
    fn secrets_in_output_are_hidden_as_it_comes() {
        let mut secrets = Secrets::default();
        secrets.insert("hunter2");

        let ((), shown) = terminal::capture(1, |scope| {
            terminal::add_secrets(&secrets);
            let task = scope.step("a");
            let log = CommandLog::start(&task, None, "env hunter2");
            let mut output = log.output();

            for piece in [&b"a hun"[..], b"ter2\nb hunter2", b"\nc hunt"] {
                output.write_all(piece).unwrap();
            }

            drop(output);
            log.end("exit code 0");
            task.ok();
        });

        let output = shown.group("a").task("a").output();

        assert_eq!(
            String::from_utf8_lossy(output),
            "$ env ***\na ***\nb ***\nc hunt\nended with exit code 0\n"
        );
    }

    #[test]
    fn secrets_which_are_known_are_hidden_in_every_command() {
        let mut secrets = Secrets::default();
        secrets.insert("hunter2");

        let ((), shown) = terminal::capture(1, |scope| {
            let mut command = Command::new("curl");
            command.arg("hunter2");
            assert_eq!(command.display().to_string(), "curl hunter2");

            terminal::add_secrets(&secrets);
            assert_eq!(command.display().to_string(), "curl '***'");

            // What is hidden in a command can be chosen for it.
            command.hide(Arc::default());
            assert_eq!(command.display().to_string(), "curl hunter2");

            let step = scope.step("a");
            command_failed(&step, "exit code 1", b"\xff hunter2\n");
            step.fail();
        });

        let task = shown.group("a").task("a");
        assert_eq!(task.output(), b"\xff ***\n");
        assert_eq!(task.result(), Some("exit code 1"));
    }

    #[test]
    fn secrets_in_errors_and_logs_are_hidden() {
        let mut secrets = Secrets::default();
        secrets.insert("sn\u{f6}storm");

        let mut command = Command::new("curl");
        command.arg("sn\u{f6}storm").current_dir("/sn\u{f6}storm");
        assert!(command.display().to_string().contains("storm"));

        command.hide(Arc::new(secrets));
        let command = command.clone_config();
        assert_eq!(command.display().abbreviated().to_string(), "curl '***'");
        assert_eq!(command.current_dir_repr().as_deref(), Some("/***"));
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

    fn line(command: &Command) -> String {
        command.command_line_from(Shell::Bash, Some(Path::new("/work/repo")))
    }

    #[test]
    fn command_lines_can_be_pasted() {
        let mut command = Command::new("git");
        command.args(["commit", "-m", "it's $HOME", ""]);
        assert_eq!(line(&command), r"git commit -m 'it'\''s $HOME' ''");

        for dir in ["/work/repo", "/work/repo/", "", ".", "./"] {
            command.current_dir(dir);
            assert!(line(&command).starts_with("git "), "{dir}");
        }

        let mut command = Command::new("cargo");
        command.arg("build").current_dir("/work/other repo");
        command.env("RUSTFLAGS", "-C debuginfo=0").env("JOBS", "4");
        assert_eq!(
            line(&command),
            "(cd '/work/other repo' && RUSTFLAGS='-C debuginfo=0' JOBS=4 cargo build)"
        );

        command.env_remove("RUSTC").current_dir(".");
        assert_eq!(
            line(&command),
            "env -u RUSTC 'RUSTFLAGS=-C debuginfo=0' JOBS=4 cargo build"
        );

        let mut command = Command::new("node");
        command.env("INPUT_WHO-TO-GREET", "you").arg("\x1b[1m'\\");
        assert_eq!(
            line(&command),
            r"env INPUT_WHO-TO-GREET=you node $'\u001b[1m\'\\'"
        );
    }

    #[test]
    fn command_lines_for_powershell() {
        let mut command = Command::new(r"C:\Program Files\git.exe");
        command.arg("status").current_dir(r"C:\repo").env("A", "b");

        assert_eq!(
            command.command_line_from(Shell::Powershell, None),
            r#"cd C:\repo; ${env:A} = "b"; & "C:\Program Files\git.exe" status"#
        );
    }

    #[test]
    fn command_lines_are_redacted() {
        let mut command = Command::new("curl");
        command.arg(RString::redacted("hunter2").unwrap());
        command.env("TOKEN", RString::redacted("hunter3").unwrap());

        let line = line(&command);
        assert!(!line.contains("hunter"), "{line}");
        assert!(line.contains("TOKEN="), "{line}");
    }

    #[test]
    fn output_is_passed_on_as_it_comes() {
        struct Chunks<'a>(Vec<&'a [u8]>, &'a RefCell<Vec<u8>>, usize);

        impl Read for Chunks<'_> {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                // Everything read before is already passed on.
                assert_eq!(self.1.borrow().len(), self.2);

                if self.0.is_empty() {
                    return Ok(0);
                }

                let chunk = self.0.remove(0);
                buf[..chunk.len()].copy_from_slice(chunk);
                self.2 += chunk.len();
                Ok(chunk.len())
            }
        }

        struct Tee<'a>(&'a RefCell<Vec<u8>>);

        impl Write for Tee<'_> {
            fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                self.0.borrow_mut().extend_from_slice(buf);
                Ok(buf.len())
            }

            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let seen = RefCell::new(Vec::new());
        let chunks = Chunks(vec![b"on", b"e\n", b"two"], &seen, 0);
        let output = read_tee(chunks, Some(Tee(&seen))).unwrap();

        assert_eq!(output, b"one\ntwo");
        assert_eq!(*seen.borrow(), output);
    }

    #[cfg(unix)]
    #[test]
    fn captured_output_is_reported_only_on_failure() {
        let report = |code, output: &[u8], shown, result: Option<&str>, told: &[u8]| {
            let merged = MergedOutput {
                status: exit(code),
                output: output.to_vec(),
            };

            let ((), shown) = terminal::capture(0, |scope| {
                let step = scope.step("install");
                merged.report_failure(&step, shown);

                if merged.status.success() {
                    step.ok();
                } else {
                    step.fail();
                }
            });

            let task = shown.group("install").task("install");
            let outcome = if code == 0 {
                Outcome::Ok
            } else {
                Outcome::Failed
            };
            assert_eq!(task.outcome(), outcome, "{shown}");
            assert_eq!(task.result(), result, "{shown}");
            assert_eq!(task.output(), told, "{shown}");
        };

        let failed = Some("exit code 3");
        report(0, b"   Compiling demo v0.1.0\ndone\n", false, None, b"");
        report(3, b"", false, failed, b"");
        report(3, b"out\nerr\ntail", false, failed, b"out\nerr\ntail");
        report(3, b"already\n", true, failed, b"");
    }

    #[cfg(unix)]
    #[test]
    fn merged_output_combines_stdout_and_stderr() {
        let (reader, mut stdout, mut stderr) = merged_pipe().unwrap();

        stdout.write_all(b"out1\n").unwrap();
        stderr.write_all(b"err1\n").unwrap();
        stdout.write_all(b"out2\n").unwrap();
        drop((stdout, stderr));

        let merged = read_merged(reader, None::<Vec<u8>>, || Ok(exit(3))).unwrap();
        assert_eq!(merged.status.code(), Some(3));
        assert_eq!(
            String::from_utf8(merged.output).unwrap(),
            "out1\nerr1\nout2\n"
        );
    }
}
