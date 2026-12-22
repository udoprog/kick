use std::io::Write;
use std::process::ExitStatus;
use std::sync::Arc;

use fanfare::Scope;

use crate::process::{self, Command, CommandLog, OsArg};
use crate::rstr::{RStr, Secrets};

use super::{Interpreter, SessionConfig};

/// What was shown of the commands run for a repo, which is kept for `kick
/// execution show`.
#[derive(Default)]
pub(crate) struct Record(Vec<u8>);

impl Record {
    pub(crate) fn into_bytes(self) -> Vec<u8> {
        self.0
    }

    fn line(&mut self, line: &str) {
        self.0.extend_from_slice(line.as_bytes());
        self.0.push(b'\n');
    }

    pub(crate) fn output(&mut self, output: &[u8]) {
        self.0.extend_from_slice(output);

        if !output.is_empty() && !output.ends_with(b"\n") {
            self.0.push(b'\n');
        }
    }

    /// Show with `scope` that something is not run and why.
    pub(super) fn skip(&mut self, scope: &Scope, name: &str, reason: &str) {
        scope.step(name).skip(reason);
        self.line(&format!("○ {name} · skipped: {reason}"));
    }
}

/// How a command of a batch is presented.
pub(super) struct Presented {
    /// Where it runs, unless it is on this system.
    pub(super) host: Option<String>,
    /// The command, or every line of a script.
    pub(super) lines: Vec<String>,
    /// A script which is shown in addition to the command which runs it.
    pub(super) script: Option<(Interpreter, String)>,
}

impl Presented {
    pub(super) fn command(command: String) -> Self {
        Self {
            host: None,
            lines: vec![command],
            script: None,
        }
    }

    pub(super) fn script(script: &str) -> Self {
        Self {
            host: None,
            lines: script_lines(script),
            script: None,
        }
    }

    /// Show with `scope` that the command starts. This is regardless of
    /// `--verbose`, since it is up to the batch which commands to show.
    ///
    /// `hidden` is hidden in what the command prints.
    pub(super) fn start(
        &self,
        scope: &Scope,
        record: &mut Record,
        hidden: &Arc<Secrets>,
    ) -> CommandLog {
        let mut log = CommandLog::default();

        for line in &self.lines {
            log = CommandLog::start_hiding(scope, self.host.as_deref(), line, hidden.clone());
            record.line(&format!("$ {line}"));
        }

        if let Some((interpreter, script)) = &self.script {
            let script = format!("# {interpreter} script:\n{script}");
            // NB: Writing to the output of a command never fails.
            _ = log.output().write_all(script.as_bytes());
            record.output(script.as_bytes());
        }

        log
    }

    /// Record the command in `record` without printing it immediately.
    pub(super) fn record(&self, record: &mut Record) {
        for line in &self.lines {
            record.line(&format!("$ {line}"));
        }

        if let Some((interpreter, script)) = &self.script {
            let script = format!("# {interpreter} script:\n{script}");
            record.output(script.as_bytes());
        }
    }

    /// Show the command with `scope` once it is over, without telling that it
    /// starts or ends.
    pub(super) fn attach(&self, scope: &Scope) {
        for line in &self.lines {
            match &self.host {
                Some(host) => scope.output(format!("{host}$ {line}\n")),
                None => scope.output(format!("$ {line}\n")),
            }
        }

        if let Some((interpreter, script)) = &self.script {
            let mut script = format!("# {interpreter} script:\n{script}");

            if !script.ends_with('\n') {
                script.push('\n');
            }

            scope.output(script);
        }
    }
}

/// Show what a command printed and how it ended, with `scope` if the command
/// itself isn't shown.
///
/// The output is not shown if it already was, as given by `streamed`.
pub(super) fn finish(
    scope: &Scope,
    record: &mut Record,
    log: &CommandLog,
    status: ExitStatus,
    output: &[u8],
    streamed: bool,
) {
    let described = process::describe_status(status);
    record.output(output);

    if !log.is_shown() {
        if !status.success() {
            // NB: Any secrets in this are only there if they are asked for.
            if !output.is_empty() {
                scope.output(output);
            }

            scope.result(described);
        }

        return;
    }

    if !streamed {
        _ = log.output().write_all(output);
    }

    log.finish(status);
    record.line(&format!("└ {described}"));

    if !status.success() {
        process::command_failed(scope, described, &[]);
    }
}

/// Tell with `scope` what a command printed and how it ended, which is shown
/// together once it is over.
pub(super) fn finish_attached(
    scope: &Scope,
    record: &mut Record,
    command: Option<&Presented>,
    host: Option<&str>,
    status: ExitStatus,
    output: &[u8],
) {
    let described = process::describe_status(status);
    record.output(output);
    record.line(&format!("└ {described}"));

    if let Some(command) = command {
        command.attach(scope);
    }

    if !output.is_empty() {
        scope.output(output);
    }

    match host {
        Some(host) => scope.result(format_args!("{host} · {described}")),
        None => scope.result(described),
    }
}

/// Tell with `scope` that a command could not be started, which is shown once
/// it is over.
pub(super) fn not_started_attached(
    scope: &Scope,
    record: &mut Record,
    command: Option<&Presented>,
    error: &crate::error::Error,
) {
    let reason = format!("not started: {}", error.root_cause());
    record.line(&format!("└ {reason}"));

    if let Some(command) = command {
        command.attach(scope);
    }

    scope.result(reason);
}

/// The lines of a script, ready to be shown.
fn script_lines(script: &str) -> Vec<String> {
    script
        .lines()
        .map(str::trim_end)
        .filter(|line| !line.is_empty())
        .map(|line| {
            line.chars()
                .map(|c| if c.is_control() && c != '\t' { ' ' } else { c })
                .collect()
        })
        .collect()
}

/// The text of something which may contain secrets.
pub(super) fn text(c: &SessionConfig<'_, '_>, value: &RStr) -> String {
    if c.exposed {
        value.to_exposed().into_owned()
    } else {
        c.secrets.hide(&value.to_string()).into_owned()
    }
}

/// The command as a line for a shell. Its directory and environment are only
/// part of it if `full` is set.
pub(super) fn command_line(c: &SessionConfig<'_, '_>, command: &Command, full: bool) -> String {
    let expose = |arg: &OsArg| {
        if c.exposed {
            OsArg::from(arg.to_exposed_lossy().into_owned())
        } else {
            // NB: Before it is quoted, which might change how a secret looks.
            OsArg::from(c.secrets.hide(&arg.to_string_lossy()).into_owned())
        }
    };

    let mut shown = if full {
        command.clone_config()
    } else {
        Command::new(command.command.clone())
    };

    shown.command = expose(&command.command);
    shown.args = command.args.iter().map(expose).collect();

    for (_, value) in &mut shown.env {
        *value = expose(value);
    }

    shown.hide(c.hidden());
    let line = shown.command_line(c.shell);

    if c.exposed {
        return line;
    }

    // What isn't kept as text which can be redacted, such as directories.
    c.secrets.hide(&line).into_owned()
}
