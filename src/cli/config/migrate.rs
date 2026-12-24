//! `kick config migrate`, which moves a legacy global configuration checkout
//! at the top level of the configuration directory into a configuration repo
//! under `repos.d/<name>/`.
//!
//! Everything at the top level moves, tracked or not, except the files kick
//! keeps there as machine-local state (see [`MACHINE_LOCAL`]). The entries
//! are first moved into a hidden staging directory under `repos.d/`, which
//! the loader skips, and the staging directory is then renamed into place,
//! so the repo appears whole or not at all. A failed move is rolled back.

#![allow(clippy::disallowed_methods, reason = "what is moved is a git checkout")]

use std::ffi::OsString;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use fanfare::Scope;

use crate::GITHUB_TOKEN;
use crate::error::{Context, Error, Message, Result};
use crate::global::{self, CONFIG_TOML, Global, REPOS_D, REPOS_TOML, TOP_LEVEL_ID};
use crate::tilde::Tilde;

use super::Cx;

/// The entries at the top level of the configuration directory which kick
/// writes as machine-local state, and which therefore stay where they are:
///
/// * `.github-token`, written by `kick login`.
/// * `sets/`, the persistent repo sets of the global repos, and `sets/tmp/`
///   under it where there is no state directory.
/// * `changes.gz`, staged changes as older versions of kick wrote them.
/// * `executions/`, the execution store where there is no state directory.
/// * `config.toml` (and legacy `repos.toml`), the machine-local settings.
/// * `repos.d/`, the configuration repos themselves.
pub(super) const MACHINE_LOCAL: &[&str] = &[
    GITHUB_TOKEN,
    "sets",
    "changes.gz",
    "executions",
    CONFIG_TOML,
    REPOS_TOML,
    REPOS_D,
];

/// The prefix of the hidden staging directory under `repos.d/`.
const STAGING_PREFIX: &str = ".migrate-";

pub(super) struct Options<'a> {
    pub(super) name: &'a str,
    pub(super) dry_run: bool,
    pub(super) force: bool,
}

pub(super) fn entry(ui: &Scope, cx: &Cx<'_>, opts: &Options<'_>) -> Result<()> {
    let name = opts.name;
    global::check_repo_name(name)?;

    let global = Global::new(cx.fs, cx.config, cx.home, false);
    let top = global.dir().to_owned();
    let repos_d = top.join(REPOS_D);
    let target = repos_d.join(name);
    let staging = repos_d.join(format!("{STAGING_PREFIX}{name}"));

    if !cx.config.is_file() {
        return Err(Error::new(Message::ConfigMigrateNoTopLevel {
            config: cx.config.to_owned(),
            top,
        }));
    }

    if target.symlink_metadata().is_ok() {
        return Err(Error::new(Message::ConfigMigrateTargetExists(target)));
    }

    if staging.symlink_metadata().is_ok() {
        return Err(Error::new(Message::ConfigMigrateLeftoverStaging {
            staging,
            top,
        }));
    }

    let dot_git = top.join(".git");

    match dot_git.symlink_metadata() {
        Ok(m) if m.is_dir() => {}
        Ok(..) if !opts.force => {
            return Err(Error::new(Message::ConfigMigrateLinkedWorktree(top)));
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound && !opts.force => {
            return Err(Error::new(Message::ConfigMigrateNotOwnCheckout(top)));
        }
        Ok(..) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e).with_context(|| Message::ReadingFile(dot_git.clone())),
    }

    let (moves, kept) = plan(&top)?;

    let verb = if opts.dry_run { "Would move" } else { "Moving" };

    for entry in &moves {
        println!(
            "{verb} {} to {}",
            top.join(entry).tilde(),
            target.join(entry).tilde()
        );
    }

    for entry in &kept {
        println!("Keeping {} as machine-local", top.join(entry).tilde());
    }

    if let Some(git) = cx.git
        && dot_git.exists()
    {
        for entry in &kept {
            if git.is_tracked(ui, &top, Path::new(entry))? {
                tracing::warn!(
                    "{} is tracked by the checkout but stays at the top level as machine-local state, so the migrated checkout sees it as deleted",
                    top.join(entry).tilde()
                );
            }
        }
    }

    let configured = global.configured_default()?;
    let config_toml = global::display(cx.home, &global.config_toml());

    let set_default = match configured.as_deref() {
        None | Some(TOP_LEVEL_ID) => true,
        Some(other) => {
            println!("Keeping `default = \"{other}\"` in {config_toml}");
            false
        }
    };

    if opts.dry_run {
        if set_default {
            println!("Would set `default = \"{name}\"` in {config_toml}");
        }

        return Ok(());
    }

    fs::create_dir_all(&repos_d).with_context(|| Message::CreatingDir(repos_d.clone()))?;
    fs::create_dir(&staging).with_context(|| Message::CreatingDir(staging.clone()))?;

    if let Err(error) = stage(&top, &staging, &moves) {
        return Err(error).with_context(|| Message::ConfigMigrating {
            top: top.clone(),
            target: target.clone(),
        });
    }

    if let Err(error) = fs::rename(&staging, &target) {
        let error = Error::with_source(
            Message::RenamingPath {
                from: staging.clone(),
                to: target.clone(),
            },
            error,
        );
        return Err(unstage(&top, &staging, &moves, error));
    }

    println!("Moved the configuration checkout to {}", target.tilde());

    if set_default {
        global.set_default(Some(name))?;
        println!("Set `default = \"{name}\"` in {config_toml}");
    }

    if fs::read_to_string(target.join(".gitignore"))
        .is_ok_and(|s| s.lines().any(|l| l.trim() == format!("/{REPOS_D}/")))
    {
        println!(
            "Note: {} is no longer a checkout, so the `/{REPOS_D}/` entry in {} can be removed",
            top.tilde(),
            target.join(".gitignore").tilde()
        );
    }

    Ok(())
}

/// The entries at the top of `top` to move, and the machine-local ones to
/// keep, each sorted by name.
fn plan(top: &Path) -> Result<(Vec<OsString>, Vec<OsString>)> {
    let mut moves = Vec::new();
    let mut kept = Vec::new();

    for entry in fs::read_dir(top).with_context(|| Message::ReadingFile(top.to_owned()))? {
        let entry = entry.with_context(|| Message::ReadingFile(top.to_owned()))?;
        let name = entry.file_name();

        if MACHINE_LOCAL.iter().any(|m| name == *m) {
            kept.push(name);
        } else {
            moves.push(name);
        }
    }

    moves.sort();
    kept.sort();

    Ok((moves, kept))
}

/// Move every entry in `moves` from `top` into `staging`, moving them back
/// and removing `staging` if any move fails.
fn stage(top: &Path, staging: &Path, moves: &[OsString]) -> Result<()> {
    let mut moved = Vec::with_capacity(moves.len());

    for entry in moves {
        let from = top.join(entry);
        let to = staging.join(entry);

        if let Err(error) = fs::rename(&from, &to) {
            let error = Error::with_source(Message::MovingFile { from, to }, error);
            return Err(unstage(top, staging, &moved, error));
        }

        moved.push(entry.clone());
    }

    Ok(())
}

/// Move the entries in `moved` back from `staging` to `top` after `error`,
/// then remove the then empty `staging`. Whatever can't be moved back is
/// named in the returned error.
fn unstage(top: &Path, staging: &Path, moved: &[OsString], error: Error) -> Error {
    let mut stuck = Vec::<PathBuf>::new();

    for entry in moved.iter().rev() {
        if fs::rename(staging.join(entry), top.join(entry)).is_err() {
            stuck.push(staging.join(entry));
        }
    }

    if stuck.is_empty() {
        let _ = fs::remove_dir(staging);
        return Error::with_source(Message::ConfigMigrateNothingMoved, error);
    }

    let stuck = stuck
        .iter()
        .map(|p| p.tilde().to_string())
        .collect::<Vec<_>>();

    Error::with_source(
        Message::ConfigMigrateUnstageFailed {
            top: top.to_owned(),
            stuck: stuck.join(", "),
        },
        error,
    )
}
