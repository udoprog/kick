use std::fmt;

use fanfare::Scope;

use crate::error::{Message, Result};
use crate::process::{Command, CommandLog};

use super::SessionConfig;

/// Suggestions that might arise from a preparation.
#[derive(Default)]
pub(crate) struct Remediations {
    remediations: Vec<Remediation>,
}

impl Remediations {
    /// Test if suggestions are empty.
    pub(crate) fn is_empty(&self) -> bool {
        self.remediations.is_empty()
    }

    pub(crate) fn command(&mut self, title: impl fmt::Display, command: Command) {
        self.remediations.push(Remediation::Command {
            title: title.to_string(),
            command,
        });
    }

    /// Apply remediations, showing them with `scope`.
    pub(crate) fn apply(self, scope: &Scope, c: &SessionConfig<'_, '_>) -> Result<()> {
        for remediation in self.remediations {
            match remediation {
                Remediation::Command { mut command, .. } => {
                    let log = CommandLog::start(scope, None, &command.command_line(c.shell));

                    let status = command
                        .shown_by_caller()
                        .status_in(scope, c.verbose)
                        .inspect_err(|error| log.not_started(error.root_cause()))?;

                    log.finish(status);
                    if !status.success() {
                        return Err(Message::RemediationFailed {
                            status: status.to_string(),
                        }
                        .into());
                    }
                }
            }
        }

        Ok(())
    }

    /// Warn with `scope` about what needs to be remediated, and how.
    pub(crate) fn print(&self, scope: &Scope, c: &SessionConfig<'_, '_>) {
        for remediation in &self.remediations {
            match remediation {
                Remediation::Command { title, command } => {
                    let command = command.command_line(c.shell);
                    scope.warning(title).hint(format_args!("run: {command}"));
                }
            }
        }
    }
}

enum Remediation {
    Command { title: String, command: Command },
}
