use std::fs::{self, File};
use std::io::{self, Read, Write as _};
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
        let (reader, stdout) = io::pipe()?;
        let stderr = stdout.try_clone()?;
        let mut child = command.stdout(stdout).stderr(stderr).spawn()?;
        let output = read(reader, tee)?;
        let status = child.wait()?;
        Ok(MergedOutput { status, output })
    }
}

fn read(mut reader: impl Read, mut tee: Option<CommandOutput>) -> io::Result<Vec<u8>> {
    let mut output = Vec::new();
    let mut buf = vec![0; 8192];

    loop {
        let n = match reader.read(&mut buf) {
            Ok(0) => return Ok(output),
            Ok(n) => n,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        };

        let read = buf.get(..n).unwrap_or_default();

        if let Some(tee) = &mut tee {
            tee.write_all(read)?;
        }

        output.extend_from_slice(read);
    }
}

fn make_dir(path: &Path) -> Result<()> {
    fs::create_dir_all(path)
        .with_context(|| anyhow!("Failed to create directory: {}", path.tilde()))
}
