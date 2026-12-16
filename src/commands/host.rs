use std::fs::{self, File};
use std::io;
use std::path::Path;
use std::process::ExitStatus;

use fanfare::Scope;

use crate::error::{Context, Message, Result};
use crate::process::{Command, CommandOutput, MergedOutput};
use crate::rstr::RStr;

use super::Run;

/// How a batch runs its commands.
pub(super) trait Host: Send + Sync {
    /// Set up the files and directories used by a run, and write the script
    /// which it runs if there is one.
    fn prepare(&self, run: &Run, script: Option<(&Path, &RStr)>) -> Result<()>;

    /// Run a command which uses the terminal, which `scope` leaves to it.
    fn status(&self, scope: &Scope, command: &mut Command) -> Result<ExitStatus>;

    /// Run a command and capture what it prints to stdout and stderr in the
    /// order it is printed, which is also written to `tee` as it comes.
    fn output(&self, command: &mut Command, tee: Option<CommandOutput>) -> Result<MergedOutput>;

    /// Read a file set up by [`Host::prepare`], if it is still there.
    fn read(&self, path: &Path) -> Option<Vec<u8>>;

    /// Remove a directory and everything in it, if it is there.
    fn remove(&self, path: &Path) -> Result<()>;
}

/// Runs commands as processes.
pub(super) struct System;

impl Host for System {
    fn prepare(&self, run: &Run, script: Option<(&Path, &RStr)>) -> Result<()> {
        for path in run.files() {
            if let Some(parent) = path.parent() {
                make_dir(parent)?;
            }

            File::create(path).with_context(|| Message::TruncatingTempFile(path.to_owned()))?;
        }

        for path in run.dirs() {
            make_dir(path)?;
        }

        if let Some((path, contents)) = script {
            if let Some(parent) = path.parent() {
                make_dir(parent)?;
            }

            tracing::trace!(?path, "Writing temporary script");

            fs::write(path, contents.to_exposed().as_bytes())
                .with_context(|| Message::WritingScriptFile(path.to_owned()))?;
        }

        Ok(())
    }

    fn status(&self, scope: &Scope, command: &mut Command) -> Result<ExitStatus> {
        // NB: The command is shown by the batch.
        command.status_in(scope, 0)
    }

    fn output(&self, command: &mut Command, tee: Option<CommandOutput>) -> Result<MergedOutput> {
        command.merged_output_to(tee)
    }

    fn read(&self, path: &Path) -> Option<Vec<u8>> {
        fs::read(path).ok()
    }

    fn remove(&self, path: &Path) -> Result<()> {
        match fs::remove_dir_all(path) {
            Ok(()) => {
                tracing::debug!(?path, "Removed directory");
                Ok(())
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error).with_context(|| Message::RemovingDir(path.to_owned())),
        }
    }
}

fn make_dir(path: &Path) -> Result<()> {
    fs::create_dir_all(path).with_context(|| Message::CreatingDir(path.to_owned()))
}
