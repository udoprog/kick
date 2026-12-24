//! `kick config repos`, which manages the configuration repos under
//! `repos.d/` themselves: listing them, adding one by cloning or creating
//! it, removing one, and picking the default one which `kick config add`
//! writes to.

use std::fs;
use std::path::Path;

use clap::Subcommand;
use fanfare::Scope;
use terrarium::Filesystem;

use crate::KICK_TOML;
use crate::error::{Context, Error, Message, Result};
use crate::global::{self, Global, Location, REPOS_D, TOP_LEVEL_ID};
use crate::manifest;
use crate::system::Git;
use crate::system::git::Tracking;
use crate::tilde::Tilde;

use super::Cx;

#[derive(Debug, Subcommand)]
pub(super) enum Action {
    /// List the top-level configuration and every configuration repo under
    /// `repos.d/`, in load order, with their path, priority, git remote, and
    /// which one is the default.
    #[command(alias = "list")]
    Ls,
    /// Add a configuration repo under `repos.d/<name>/`.
    ///
    /// With a url the repo is cloned from it. Without one a new directory is
    /// created holding an empty `Kick.toml` and made a git repository.
    Add {
        /// The name of the repo, which is the name of its directory.
        name: String,
        /// The url of a git repository holding kick configuration to clone.
        url: Option<String>,
    },
    /// Remove the configuration repo `repos.d/<name>/`, deleting its
    /// directory.
    ///
    /// A repo which is not a git checkout of its own, has uncommitted changes,
    /// or has commits which are not on any remote is refused unless `--force`
    /// is given. If `config.toml` names it as the default, that setting is
    /// removed.
    #[command(alias = "remove")]
    Rm {
        /// The name of the repo.
        name: String,
        /// Remove the repo even if it has changes which exist only here.
        #[arg(long)]
        force: bool,
    },
    /// Show or set the default location `kick config add` writes to.
    ///
    /// The default is stored as `default = "<name>"` in the machine-local
    /// `config.toml` next to the global `Kick.toml`.
    Default {
        /// The name of the repo to make the default, or `.` for the top-level
        /// configuration. Without it the current default is shown.
        name: Option<String>,
        /// Remove the default from `config.toml`, falling back to picking one
        /// as described in the manual.
        #[arg(long, conflicts_with = "name")]
        clear: bool,
    },
}

pub(super) fn entry(ui: &Scope, cx: &Cx<'_>, action: &Action) -> Result<()> {
    let global = Global::new(cx.fs, cx.config, cx.home, false);

    match action {
        Action::Ls => list(ui, cx, &global),
        Action::Add { name, url } => add(ui, cx, &global, name, url.as_deref()),
        Action::Rm { name, force } => remove(ui, cx, &global, name, *force),
        Action::Default { name, clear } => default(cx, &global, name.as_deref(), *clear),
    }
}

fn list(ui: &Scope, cx: &Cx<'_>, global: &Global) -> Result<()> {
    let default = global.default_location().map(|l| l.id().to_owned());

    for location in global.locations() {
        let id = location.id();
        let marker = match &default {
            Ok(default) if default == id => " (default)",
            _ => "",
        };

        let missing = if cx.fs.is_file(location.kick_toml()) {
            ""
        } else {
            " (no Kick.toml)"
        };

        println!("{id}{marker}{missing}");
        println!("  path: {}", global::display(cx.home, location.dir()));

        if let Some(repo) = location.repo() {
            println!("  priority: {}", repo.priority);
        }

        if let Some(git) = cx.git
            && let Some(remote) = remote(ui, cx.fs, git, location)?
        {
            println!("  remote: {remote}");
        }
    }

    if let Err(error) = default {
        println!("No default: {}", error.display_chain());
    }

    Ok(())
}

/// The url of the remote the checkout of `location` tracks, or else of
/// `origin`, if it is a checkout.
fn remote(
    ui: &Scope,
    fs: &Filesystem,
    git: &Git,
    location: Location<'_>,
) -> Result<Option<String>> {
    let dir = location.dir();

    if !is_checkout(ui, fs, git, location)? {
        return Ok(None);
    }

    let remote = match git.tracking(ui, dir)? {
        Some(Tracking {
            upstream: Some((remote, _)),
            ..
        }) => remote,
        _ => String::from("origin"),
    };

    git.remote_url_raw(ui, dir, &remote)
}

/// Test if `location` is a git checkout: the top-level directory if it is
/// inside of any work tree, and a repo if it is a checkout of its own.
fn is_checkout(ui: &Scope, fs: &Filesystem, git: &Git, location: Location<'_>) -> Result<bool> {
    let dir = location.dir();

    match location.repo() {
        Some(..) => Ok(fs.exists(dir.join(".git"))),
        None => Ok(fs.is_dir(dir) && git.is_work_tree(ui, dir)?),
    }
}

#[allow(
    clippy::disallowed_methods,
    reason = "git clones into the directory, or makes a repository of it"
)]
fn add(ui: &Scope, cx: &Cx<'_>, global: &Global, name: &str, url: Option<&str>) -> Result<()> {
    global::check_repo_name(name)?;

    let repos_d = global.dir().join(REPOS_D);
    let dir = repos_d.join(name);

    if dir.symlink_metadata().is_ok() {
        return Err(Error::new(Message::ConfigRepoAlreadyExists {
            dir,
            name: name.to_owned(),
        }));
    }

    fs::create_dir_all(&repos_d).with_context(|| Message::CreatingDir(repos_d.clone()))?;

    match url {
        Some(url) => {
            let git = cx
                .git
                .ok_or_else(|| Error::new(Message::ConfigReposMissingGit))?;

            git.clone_into(ui, &repos_d, url, &dir)
                .with_context(|| Message::CloningInto {
                    url: url.to_owned(),
                    dir: dir.clone(),
                })?;

            println!("Cloned {url} into {}", dir.tilde());

            if !dir.join(KICK_TOML).is_file() {
                tracing::warn!(
                    "{} has no {KICK_TOML} at its root, so it is not loaded as a configuration repo until it has one",
                    dir.tilde()
                );
            }
        }
        None => {
            fs::create_dir(&dir).with_context(|| Message::CreatingDir(dir.clone()))?;

            let kick_toml = dir.join(KICK_TOML);

            fs::write(&kick_toml, new_kick_toml(name))
                .with_context(|| Message::WritingFile(kick_toml.clone()))?;

            match cx.git {
                Some(git) => {
                    git.init(ui, &dir)
                        .with_context(|| Message::InitializingGitIn(dir.clone()))?;
                    println!("Created {} as a new git repository", dir.tilde());
                    println!(
                        "Commit it and add a remote with `git remote add origin <url>` to share it"
                    );
                }
                None => {
                    println!("Created {}", dir.tilde());
                    tracing::warn!("Git is not available, so it is not a git repository");
                }
            }
        }
    }

    ignore_hint(ui, cx, global, &dir)?;
    Ok(())
}

/// The `Kick.toml` of a new configuration repo named `name`.
fn new_kick_toml(name: &str) -> String {
    manifest::fix::with_version_below(&format!(
        "# The global kick configuration repo `{name}`.\n#\n# Repos are loaded by ascending priority, after the top-level configuration.\n# priority = 0\n"
    ))
}

/// Point out that the top-level checkout sees the new repo `dir` as
/// untracked, which keeps it dirty and so stops `kick config sync`, unless it
/// is ignored.
fn ignore_hint(ui: &Scope, cx: &Cx<'_>, global: &Global, dir: &Path) -> Result<()> {
    let Some(git) = cx.git else {
        return Ok(());
    };

    let top = global.dir();

    if !git.is_work_tree(ui, top)? || git.is_ignored(ui, top, dir)? {
        return Ok(());
    }

    println!(
        "Note: {} is a git checkout which doesn't ignore {}, add `/{REPOS_D}/` to its .gitignore so it stays clean",
        top.tilde(),
        dir.tilde()
    );

    Ok(())
}

#[allow(clippy::disallowed_methods, reason = "the directory is a git checkout")]
fn remove(ui: &Scope, cx: &Cx<'_>, global: &Global, name: &str, force: bool) -> Result<()> {
    if name == TOP_LEVEL_ID {
        return Err(Error::new(Message::ConfigRepoCannotRemoveTopLevel {
            repos_d: REPOS_D,
        }));
    }

    let location = global.location(name)?;
    let dir = location.dir();

    if !force && let Some(reason) = keep_reason(ui, cx, global, location)? {
        return Err(Error::new(Message::ConfigRepoNotSafeToRemove {
            dir: dir.to_owned(),
            reason,
        }));
    }

    let metadata = dir
        .symlink_metadata()
        .with_context(|| Message::ReadingFile(dir.to_owned()))?;

    if metadata.is_symlink() {
        fs::remove_file(dir).with_context(|| Message::RemovingFile(dir.to_owned()))?;
    } else {
        fs::remove_dir_all(dir).with_context(|| Message::RemovingFile(dir.to_owned()))?;
    }

    println!("Removed {}", dir.tilde());

    if global.configured_default()?.as_deref() == Some(name) {
        global.set_default(None)?;
        println!(
            "Removed `default = \"{name}\"` from {}",
            global::display(cx.home, &global.config_toml())
        );
    }

    Ok(())
}

/// Why the repo at `location` should be kept: it has changes which exist
/// only on this machine, or that can't be told.
fn keep_reason(
    ui: &Scope,
    cx: &Cx<'_>,
    global: &Global,
    location: Location<'_>,
) -> Result<Option<String>> {
    let Some(git) = cx.git else {
        return Ok(Some(String::from(
            "can't be checked for unsaved changes without git",
        )));
    };

    let dir = location.dir();

    if !is_checkout(ui, cx.fs, git, location)? {
        let top = global.dir();

        let reason = if git.is_work_tree(ui, top)? && !git.is_ignored(ui, top, dir)? {
            format!(
                "is part of the checkout {}, not one of its own",
                top.tilde()
            )
        } else {
            String::from("is not a git checkout, so its files may exist only here")
        };

        return Ok(Some(reason));
    }

    if git.is_dirty(ui, dir)? {
        return Ok(Some(String::from("has uncommitted changes")));
    }

    let unpushed = git.unpushed(ui, dir)?;

    if unpushed > 0 {
        let commits = if unpushed == 1 {
            String::from("1 commit")
        } else {
            format!("{unpushed} commits")
        };

        return Ok(Some(format!("has {commits} which are on no remote")));
    }

    Ok(None)
}

fn default(cx: &Cx<'_>, global: &Global, name: Option<&str>, clear: bool) -> Result<()> {
    let config_toml = global::display(cx.home, &global.config_toml());

    if clear {
        global.set_default(None)?;
        println!("Cleared the default in {config_toml}");
        return Ok(());
    }

    let Some(name) = name else {
        let location = global.default_location()?;

        let how = if global.configured_default()?.is_some() {
            format!("set in {config_toml}")
        } else {
            String::from("picked since none is set")
        };

        println!("{} ({how})", location.id());
        return Ok(());
    };

    let location = global.location(name)?;
    global.set_default(Some(location.id()))?;
    println!(
        "Set the default to {} in {config_toml}",
        location.describe()
    );
    Ok(())
}
