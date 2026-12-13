use std::fs::{self, File};
use std::io;
use std::path::Path;
use std::process::ExitStatus;

use anyhow::{Context, Result, anyhow};

use crate::process::{Command, MergedOutput};
use crate::rstr::RStr;
use crate::tilde::Tilde;
use crate::tui::CommandOutput;

use super::Run;

/// How a batch runs its commands.
pub(super) trait Host: Send + Sync {
    /// Set up the files and directories used by a run, and write the script
    /// which it runs if there is one.
    fn prepare(&self, run: &Run, script: Option<(&Path, &RStr)>) -> Result<()>;

    /// Run a command which uses the terminal.
    fn status(&self, command: &mut Command) -> Result<ExitStatus>;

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

            File::create(path)
                .with_context(|| anyhow!("Failed to truncate temporary file: {}", path.tilde()))?;
        }

        for path in run.purge_dirs() {
            self.remove(path)?;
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
                .with_context(|| anyhow!("Failed to write script file: {}", path.tilde()))?;
        }

        Ok(())
    }

    fn status(&self, command: &mut Command) -> Result<ExitStatus> {
        command.status()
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
            Err(error) => {
                Err(error).with_context(|| anyhow!("Failed to remove directory: {}", path.tilde()))
            }
        }
    }
}

fn make_dir(path: &Path) -> Result<()> {
    fs::create_dir_all(path)
        .with_context(|| anyhow!("Failed to create directory: {}", path.tilde()))
}
