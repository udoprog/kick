#![allow(
    clippy::disallowed_methods,
    reason = "the programs of a session use its files"
)]

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::process::ExitStatus;

use fanfare::Scope;

use crate::error::{Context, Message, Result};
use crate::process::{Command, CommandOutput, MergedOutput};
use crate::rstr::RStr;

use super::Run;
use super::sessions::{self, Claim};

/// How a batch runs its commands.
pub(super) trait Host: Send + Sync {
    /// Make the directory of a session, which other runs of kick leave alone
    /// until the claim is dropped, or for good if it is to be kept.
    fn claim(&self, dir: &Path, keep: bool) -> Result<Claim>;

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
    fn claim(&self, dir: &Path, keep: bool) -> Result<Claim> {
        sessions::claim(dir, keep)
    }

    fn prepare(&self, run: &Run, script: Option<(&Path, &RStr)>) -> Result<()> {
        for path in run.files() {
            if let Some(parent) = path.parent() {
                make_dir(parent)?;
            }

            create_file(path).with_context(|| Message::TruncatingTempFile(path.to_owned()))?;
        }

        for path in run.dirs() {
            make_dir(path)?;
        }

        if let Some((path, contents)) = script {
            if let Some(parent) = path.parent() {
                make_dir(parent)?;
            }

            tracing::trace!(?path, "Writing temporary script");

            create_file(path)
                .and_then(|mut file| file.write_all(contents.to_exposed().as_bytes()))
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

pub(super) fn make_dir(path: &Path) -> Result<()> {
    fs::create_dir_all(path).with_context(|| Message::CreatingDir(path.to_owned()))
}

/// Create an empty file which only its owner can access, since scripts and what
/// steps write can have secrets.
pub(super) fn create_file(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.write(true).create(true).truncate(true);

    #[cfg(unix)]
    options.mode(0o600);

    options.open(path)
}

#[cfg(all(test, unix))]
mod tests {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::rc::Rc;

    use crate::rstr::RStr;

    use super::super::Interpreter;
    use super::{Host, Run, System};

    #[test]
    fn files_are_only_accessible_by_their_owner() {
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("session/script");
        let env = dir.path().join("session/env");

        let run = Run::script("echo", Interpreter::Bash { pipefail: false });
        let run = run.with_env_file(Some(Rc::from(env.as_path())));

        System
            .prepare(&run, Some((&script, RStr::new("echo"))))
            .unwrap();

        for (path, contents) in [(script, "echo"), (env, "")] {
            let mode = fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600, "{}", path.display());
            assert_eq!(fs::read_to_string(&path).unwrap(), contents);
        }
    }
}
