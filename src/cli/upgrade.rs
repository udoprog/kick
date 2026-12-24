use std::io;
use std::path::{Path, PathBuf};

use clap::Parser;
use fanfare::Scope;
use relative_path::RelativePathBuf;
use terrarium::Filesystem;

use crate::changes::{Change, UpgradedFile};
use crate::cli::WithRepos;
use crate::ctxt::Ctxt;
use crate::error::{Context, Error, Message, Result};
use crate::model::Repo;
use crate::overlay::{self, Overlay};
use crate::process::{self, Command};
use crate::tilde::Tilde;
use crate::workspace::{self, CARGO_TOML};

const CARGO_LOCK: &str = "Cargo.lock";

#[derive(Default, Debug, Parser)]
pub(crate) struct Opts {
    /// Pass `--workspace` to `cargo upgrade`.
    #[arg(long)]
    workspace: bool,
    /// Pass `--exclude <package>` to `cargo upgrade`.
    #[arg(long)]
    exclude: Vec<String>,
    /// Extra arguments to pass to `cargo upgrade`.
    extra: Vec<String>,
}

pub(crate) fn entry<'repo>(with_repos: &mut WithRepos<'repo>, opts: &Opts) -> Result<()> {
    with_repos.run(
        "upgrade",
        format_args!("upgrade: {opts:?}"),
        |scope, cx, repo| {
            upgrade(scope, cx, opts, repo, |scope, command| {
                let status = crate::cargo::runner::run(scope, command)?.status;

                // The step shows what cargo printed.
                if !status.success() {
                    return Err(Error::new(Message::ReportedStatus {
                        status: process::describe_status(status),
                    }));
                }

                Ok(())
            })
        },
    )
}

/// Stage what `cargo upgrade` changes, which is run through `run`.
#[tracing::instrument(skip_all)]
fn upgrade(
    scope: &Scope,
    cx: &Ctxt<'_>,
    opts: &Opts,
    repo: &Repo,
    run: impl FnOnce(&Scope, &mut Command) -> Result<()>,
) -> Result<()> {
    let upgrade = cx.config.upgrade(repo);

    let files = scope.step("reading manifests").run(|_| {
        let mut files = Vec::<RelativePathBuf>::new();

        for manifest in repo.workspace(cx)?.manifests() {
            for path in [
                manifest.dir().join(CARGO_TOML),
                manifest.dir().join(CARGO_LOCK),
            ] {
                if !files.contains(&path) {
                    files.push(path);
                }
            }
        }

        Ok::<_, Error>(files)
    })?;

    let paths = files.iter().map(|p| cx.to_path(p)).collect::<Vec<_>>();

    let mut command = Command::new("cargo");
    command.arg("upgrade");

    for exclude in upgrade.exclude.iter().chain(&opts.exclude) {
        command.args(["--exclude", exclude]);
    }

    if opts.workspace {
        command.arg("--workspace");
    }

    for arg in &opts.extra {
        command.arg(arg);
    }

    command.current_dir(workspace::manifest_dir(cx, repo));

    let upgraded = scope.step("cargo upgrade").run(|step| {
        let upgraded = run_staged(cx.fs, &cx.overlay, &paths, || run(step, &mut command))?;

        step.result(match upgraded.len() {
            0 => String::from("nothing to upgrade"),
            1 => String::from("1 file changed"),
            n => format!("{n} files changed"),
        });

        Ok::<_, Error>(upgraded)
    })?;

    if upgraded.is_empty() {
        return Ok(());
    }

    let files = upgraded
        .into_iter()
        .filter_map(|(index, content)| {
            Some(UpgradedFile {
                path: files.get(index)?.clone(),
                content,
            })
        })
        .collect();

    cx.change(Change::Upgrade {
        path: repo.path().to_owned(),
        files,
    })
}

/// Run something which writes to the given files directly, then restore the
/// files and return the index and new content of each file it changed, so
/// that the changes can be staged instead.
///
/// The files are restored even if `run` fails or panics. Fails without
/// running anything if any of the files has a pending write in the overlay,
/// or differs from what was read through it earlier.
fn run_staged(
    fs: &Filesystem,
    overlay: &Overlay,
    paths: &[PathBuf],
    run: impl FnOnce() -> Result<()>,
) -> Result<Vec<(usize, Vec<u8>)>> {
    let mut snapshot = Snapshot {
        fs,
        files: Vec::new(),
    };

    for path in paths {
        if overlay.is_pending(path) {
            return Err(Error::new(Message::UpgradeUnsavedChanges(path.clone())));
        }

        let seen = overlay
            .read(path)
            .with_context(|| Message::Path(path.clone()))?;
        let original = read(fs, path)?;

        if seen != original {
            return Err(Error::new(Message::UpgradeFileChanged(path.clone())));
        }

        snapshot.files.push((path.clone(), original));
    }

    let result = run();

    let mut changed = Vec::new();
    let mut read_error = None;

    for (index, (path, original)) in snapshot.files.iter().enumerate() {
        match read(fs, path) {
            Ok(current) if current == *original => {}
            Ok(Some(current)) => changed.push((index, current)),
            Ok(None) => {
                tracing::warn!("{}: Removed by the upgrade, keeping it", path.tilde());
            }
            Err(error) => {
                read_error.get_or_insert(error);
            }
        }
    }

    snapshot.restore()?;
    result?;

    if let Some(error) = read_error {
        return Err(error);
    }

    Ok(changed)
}

/// Files with their original content, put back when dropped.
struct Snapshot<'a> {
    fs: &'a Filesystem,
    files: Vec<(PathBuf, Option<Vec<u8>>)>,
}

impl Snapshot<'_> {
    fn restore(&mut self) -> Result<()> {
        let mut first = None;

        for (path, original) in self.files.drain(..) {
            if let Err(error) = restore(self.fs, &path, original.as_deref()) {
                tracing::error!(
                    "{}: Failed to restore: {}",
                    path.tilde(),
                    error.display_chain()
                );
                first.get_or_insert(error);
            }
        }

        match first {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }
}

impl Drop for Snapshot<'_> {
    fn drop(&mut self) {
        _ = self.restore();
    }
}

fn restore(fs: &Filesystem, path: &Path, original: Option<&[u8]>) -> Result<()> {
    if read(fs, path)?.as_deref() == original {
        return Ok(());
    }

    match original {
        Some(original) => overlay::write_atomic(fs, path, original),
        None => match fs.remove_file(path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e).with_context(|| Message::Path(path.to_owned())),
        },
    }
    .with_context(|| Message::Path(path.to_owned()))
}

fn read(fs: &Filesystem, path: &Path) -> Result<Option<Vec<u8>>> {
    overlay::read_original(fs, path).with_context(|| Message::Path(path.to_owned()))
}

#[cfg(test)]
mod tests;
