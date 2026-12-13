use std::io::Write;
use std::process::ExitStatus;

use crate::process::{Command, OsArg};
use crate::rstr::RStr;
use crate::shell::Shell;
use crate::tui::{self, CommandLog};

use super::SessionConfig;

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

    /// Show that something is not run and why.
    pub(super) fn skip(&mut self, name: &str, reason: &str) {
        tui::skip_step(name, reason);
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
    pub(super) script: Option<(Shell, String)>,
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

    /// Show that the command starts. This is regardless of `--verbose`, since
    /// it is up to the batch which commands to show.
    pub(super) fn start(&self, record: &mut Record) -> CommandLog {
        let mut log = CommandLog::default();

        for line in &self.lines {
            log = CommandLog::start(0, self.host.as_deref(), || line.clone());
            record.line(&format!("$ {line}"));
        }

        if let Some((shell, script)) = &self.script {
            let script = format!("# {shell} script:\n{script}");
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

        if let Some((shell, script)) = &self.script {
            let script = format!("# {shell} script:\n{script}");
            record.output(script.as_bytes());
        }
    }

    /// Attach the command to the current task or step so it prints below the
    /// completion line once the task finishes.
    pub(super) fn attach(&self) {
        for line in &self.lines {
            tui::attach_command(self.host.as_deref(), line.clone());
        }

        if let Some((shell, script)) = &self.script {
            let script = format!("# {shell} script:\n{script}");
            tui::attach_output(script.as_bytes());
        }
    }
}

/// Show what a command printed and how it ended, under the current step if the
/// command itself isn't shown.
///
/// The output is not shown if it already was, as given by `streamed`.
pub(super) fn finish(
    record: &mut Record,
    log: &CommandLog,
    status: ExitStatus,
    output: &[u8],
    streamed: bool,
) {
    let described = tui::describe_status(status);
    record.output(output);

    if !log.is_shown() {
        if !status.success() {
            tui::command_failed(described, output);
        }

        return;
    }

    if !streamed {
        _ = log.output().write_all(output);
    }

    log.finish(status);
    record.line(&format!("└ {described}"));

    if !status.success() {
        tui::command_failed(described, &[]);
    }
}

/// Attach what a command printed and how it ended to the current task or step
/// so its completion line and merged output are printed atomically together.
pub(super) fn finish_attached(
    record: &mut Record,
    command: Option<&Presented>,
    host: Option<&str>,
    status: ExitStatus,
    output: &[u8],
) {
    let described = tui::describe_status(status);
    record.output(output);
    record.line(&format!("└ {described}"));

    if let Some(command) = command {
        command.attach();
    }

    tui::attach_output(output);

    let outcome = match host {
        Some(host) => format!("{host} · {described}"),
        None => described,
    };

    tui::set_completion(Some(outcome));
}

/// Attach a command-start failure to the current task or step so it prints
/// atomically on completion.
pub(super) fn not_started_attached(
    record: &mut Record,
    command: Option<&Presented>,
    error: &crate::error::Error,
) {
    let reason = format!("not started: {}", error.root_cause());
    record.line(&format!("└ {reason}"));

    if let Some(command) = command {
        command.attach();
    }

    tui::set_completion(Some(reason));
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
pub(super) fn text(value: &RStr, exposed: bool) -> String {
    if exposed {
        value.to_exposed().into_owned()
    } else {
        value.to_string()
    }
}

/// The command as a line for a shell. Its directory and environment are only
/// part of it if `full` is set.
pub(super) fn command_line(c: &SessionConfig<'_, '_>, command: &Command, full: bool) -> String {
    let expose = |arg: &OsArg| {
        if c.exposed {
            OsArg::from(arg.to_exposed_lossy().into_owned())
        } else {
            arg.clone()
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

    let line = shown.command_line(c.shell);

    if c.exposed {
        return line;
    }

    // What isn't kept as text which can be redacted, such as directories.
    c.secrets.redact(&line).to_string()
}
