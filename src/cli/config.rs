//! The `kick config` command, which manages the projects registered in the
//! global configuration: the global `Kick.toml` and the files under `user.d/`
//! next to it, and those of each configuration repo under `repos.d/`.
//!
//! `--id <name>` scopes the command to one configuration repo, or to the
//! top-level configuration with `--id .`. Without it projects are looked up
//! in every location, and added to the default one (see
//! [`Global::default_location`]).
//!
//! When a location is a git checkout, every file changed by this command is
//! committed, and `kick config sync` synchronizes it with its upstream.

use std::ffi::OsString;
use std::fmt;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::thread;

use clap::{Parser, Subcommand};
use fanfare::{List, Scope};
use terrarium::Filesystem;

use crate::config;
use crate::error::{Context, Error, Message, Result};
use crate::global::{self, Global, Location, Project, Projects, REPOS_D, USER_D};
use crate::manifest;
use crate::process::Command;
use crate::system::Git;
use crate::system::git::strip_git_suffix;
use crate::terminal;
use crate::tilde::Tilde;

mod fix;
mod migrate;
mod repos;

#[derive(Debug, Parser)]
pub(crate) struct Opts {
    /// The configuration repo under `repos.d/` to act on, or `.` for the
    /// top-level global configuration. Defaults to every location, and to
    /// the default one when adding a project.
    #[arg(long, global = true, value_name = "NAME")]
    id: Option<String>,
    #[command(subcommand)]
    action: Action,
}

#[derive(Debug, Subcommand)]
enum Action {
    /// List the projects registered in every global configuration file, or
    /// in those of the repo given with `--id`, and the ones their `discover`
    /// settings find.
    #[command(alias = "list")]
    Ls,
    /// Register a project directory in the global configuration.
    ///
    /// Directories inside of the home directory are stored with a `~/`
    /// prefix, and other directories by their absolute path. A relative key
    /// written by hand is resolved against the directory set with `kick config
    /// root`.
    Add {
        /// The directory to register. Defaults to the git checkout containing
        /// the current directory, or the current directory itself.
        path: Option<PathBuf>,
        /// The url of the project. Defaults to the url of the `origin` remote
        /// of the git checkout.
        #[arg(long)]
        url: Option<String>,
        /// The global configuration file to register the project in, a
        /// `Kick.toml` or a `*.toml` file under the `user.d/` next to it.
        /// Defaults to the `Kick.toml` of the repo given with `--id`, or of the
        /// default one.
        #[arg(long, value_name = "PATH")]
        config: Option<PathBuf>,
    },
    /// Remove a project from the global configuration file which declares it.
    #[command(alias = "remove")]
    Rm {
        /// The directory of the project, or the key it is registered under.
        path: String,
        /// The global configuration file to remove the project from, needed if
        /// more than one declares it.
        #[arg(long, value_name = "PATH")]
        config: Option<PathBuf>,
    },
    /// Change the directory a project is registered at.
    ///
    /// The project keeps its settings and its place in the global
    /// configuration file which declares it. The directory itself is not
    /// moved.
    #[command(alias = "move")]
    Mv {
        /// The directory of the project, or the key it is registered under.
        old: String,
        /// The new directory of the project.
        new: PathBuf,
        /// The global configuration file to move the project in, needed if
        /// more than one declares it.
        #[arg(long, value_name = "PATH")]
        config: Option<PathBuf>,
    },
    /// Transfer a project's configuration from one configuration repo to
    /// another.
    ///
    /// The `[repo."<key>"]` table and all of its settings and comments are
    /// moved from `<old-id>` to `<new-id>`. Use `.` for the top-level global
    /// configuration.
    Transfer {
        /// The id of the configuration repo to transfer the project from, or
        /// `.` for the top-level configuration.
        old_id: String,
        /// The id of the configuration repo to transfer the project to, or `.`
        /// for the top-level configuration.
        new_id: String,
        /// The directory of the project, or the key it is registered under.
        /// Defaults to the git checkout containing the current directory.
        path: Option<String>,
        /// The configuration file in `<old-id>` to transfer the project from,
        /// needed if more than one file in `<old-id>` declares it.
        #[arg(long, value_name = "PATH")]
        from_config: Option<PathBuf>,
        /// The configuration file in `<new-id>` to transfer the project into.
        /// Defaults to the `Kick.toml` of `<new-id>`.
        #[arg(long, value_name = "PATH")]
        to_config: Option<PathBuf>,
    },
    /// Edit the settings of a project in the global configuration.
    ///
    /// The `[repo."<key>"]` table of the project is written to a temporary
    /// file and opened in `$VISUAL`, `$EDITOR`, or a default editor. Once the
    /// editor exits, the edited settings are validated and replace the
    /// table, leaving the rest of the configuration untouched. If they are
    /// invalid nothing is changed and the temporary file is kept.
    Edit {
        /// The directory of the project, or the key it is registered under.
        /// Defaults to the git checkout containing the current directory.
        path: Option<String>,
        /// The global configuration file to edit the project in, needed if
        /// more than one declares it.
        #[arg(long, value_name = "PATH")]
        config: Option<PathBuf>,
    },
    /// Update outdated configuration files to the latest version.
    ///
    /// This is every file which is loaded from the current directory, which
    /// inside of a project is the `Kick.toml` of the project and of its repos
    /// along with the global configuration. With `--id` it is only the files of
    /// that configuration repo.
    ///
    /// The version is added to the top of each file as `kick = "<version>"`,
    /// and the templates in it and the ones it refers to are converted to the
    /// syntax of that version. Changes to the global configuration are
    /// committed, the ones to projects are not.
    Fix {
        /// Show what would be changed without changing anything.
        #[arg(long)]
        dry_run: bool,
    },
    /// Synchronize the global configuration directory with its upstream.
    ///
    /// Without `--id`, the top-level directory if it is a git checkout and
    /// every repo under `repos.d/` which is a git checkout of its own are
    /// synchronized. A directory must be a git checkout without uncommitted
    /// changes, on a branch which tracks an upstream branch. After fetching
    /// it, a branch which is behind is fast-forwarded, one which is ahead is
    /// pushed, and one which has diverged has its local commits rebased onto
    /// the upstream branch and is then pushed. If the rebase conflicts it is
    /// aborted, leaving the branch as it was.
    Sync,
    /// Show or set the root directory relative repository paths resolve
    /// against.
    ///
    /// Stored as `root = "<path>"` in the machine-local `config.toml` next to
    /// the global `Kick.toml`. Relative `[repo."<path>"]` keys in global
    /// configuration files resolve against this directory and error if it is
    /// not configured.
    Root {
        /// The directory relative repository paths resolve against. Without it
        /// the current root is shown.
        path: Option<PathBuf>,
        /// Remove `root` from `config.toml`.
        #[arg(long, conflicts_with = "path")]
        clear: bool,
    },
    /// Manage the configuration repos under `repos.d/` themselves: list, add,
    /// remove, and pick the default one.
    #[command(subcommand)]
    Repos(repos::Action),
    /// Move a legacy configuration checkout at the top level of the global
    /// configuration directory into the configuration repo
    /// `repos.d/<name>/`.
    ///
    /// Everything at the top level moves, including `.git` with its history
    /// and any uncommitted or untracked files, except what kick keeps there
    /// as machine-local state: `.github-token`, `sets/`, `changes.gz`,
    /// `executions/`, `config.toml` and `repos.d/`. Unless `config.toml` names
    /// another repo as the default, `default = "<name>"` is set in it so
    /// projects keep being added to the same place.
    ///
    /// The top level must hold a `Kick.toml` and, unless `--force` is given,
    /// be a git checkout of its own. Nothing is moved if `repos.d/<name>/`
    /// exists.
    Migrate {
        /// The name of the repo to move the configuration into.
        #[arg(default_value = "default")]
        name: String,
        /// Print what would be moved without changing anything.
        #[arg(long)]
        dry_run: bool,
        /// Migrate a top level which is not a git checkout of its own.
        #[arg(long)]
        force: bool,
    },
}

/// What the `config` command needs to run.
pub(crate) struct Cx<'a> {
    pub(crate) fs: &'a Filesystem,
    /// The path of the global `Kick.toml`.
    pub(crate) config: &'a Path,
    /// The home directory.
    pub(crate) home: &'a Path,
    /// The current directory, which relative paths are resolved against.
    pub(crate) current_dir: &'a Path,
    /// Git, used to detect the url of a project and to commit and sync the
    /// global configuration.
    pub(crate) git: Option<&'a Git>,
}

pub(crate) fn entry(ui: &Scope, cx: &Cx<'_>, opts: &Opts) -> Result<()> {
    if let Action::Repos(action) = &opts.action {
        if opts.id.is_some() {
            return Err(Error::new(Message::ConfigIdNotApplicable {
                subcommand: "repos",
                hint: Some("name the repo after the command instead"),
            }));
        }

        return repos::entry(ui, cx, action);
    }

    if let Action::Migrate {
        name,
        dry_run,
        force,
    } = &opts.action
    {
        if opts.id.is_some() {
            return Err(Error::new(Message::ConfigIdNotApplicable {
                subcommand: "migrate",
                hint: Some("name the repo after the command instead"),
            }));
        }

        return migrate::entry(
            ui,
            cx,
            &migrate::Options {
                name,
                dry_run: *dry_run,
                force: *force,
            },
        );
    }

    let global = Global::new(cx.fs, cx.config, cx.home, false);

    let scope = match &opts.id {
        Some(id) => Some(global.location(id)?),
        None => None,
    };

    let files = match scope {
        Some(location) => location.files(),
        None => global.files().collect(),
    };

    match &opts.action {
        Action::Fix { dry_run } => {
            fix::entry(ui, cx, &global, scope, *dry_run)?;
        }
        Action::Ls => {
            let mut out = Vec::new();
            ls(cx, &global, scope, &files, &mut out)?;
            ui.print(List::new(String::from_utf8_lossy(&out).lines()));
        }
        Action::Add { path, url, config } => {
            let dir = match path {
                Some(path) => resolve_arg(cx, &path.to_string_lossy()),
                None => checkout_root(cx.fs, cx.current_dir),
            };

            let url = match url {
                Some(url) => url.clone(),
                None => detect_url(ui, cx.git, &dir)?,
            };

            let file = match config {
                Some(config) => config_file(cx, &global, scope, config)?,
                None => match scope {
                    Some(location) => location.kick_toml().to_owned(),
                    None => global.default_location()?.kick_toml().to_owned(),
                },
            };

            for path in global.files().filter(|path| *path != file) {
                if let Some(existing) = Projects::open_global(path, &global)?.find(None, &dir) {
                    return Err(Error::new(Message::ProjectAlreadyRegistered {
                        path: dir,
                        key: existing.key,
                        config: path.to_owned(),
                    }));
                }
            }

            let mut projects = Projects::open_global(&file, &global)?;
            let key = projects.add(&dir, &url)?;
            projects.save()?;
            commit(ui, cx, &file, &format!("kick config add {key}"))?;
            println!(
                "Registered {key} ({url}) in {}",
                global::display(cx.home, &file)
            );
        }
        Action::Rm { path, config } => {
            let dir = resolve_arg(cx, path);
            let (mut projects, project) = declaring(
                cx,
                &global,
                scope,
                &files,
                config.as_deref(),
                Some(path),
                &dir,
            )?;
            let removed = projects.remove(&project.key, &dir)?;
            projects.save()?;
            commit(
                ui,
                cx,
                projects.path(),
                &format!("kick config rm {}", removed.key),
            )?;
            println!(
                "Removed {} from {}",
                removed.key,
                global::display(cx.home, projects.path())
            );
        }
        Action::Mv { old, new, config } => {
            let old_dir = resolve_arg(cx, old);
            let new_dir = resolve_arg(cx, &new.to_string_lossy());

            let (mut projects, project) = declaring(
                cx,
                &global,
                scope,
                &files,
                config.as_deref(),
                Some(old),
                &old_dir,
            )?;

            for path in global.files() {
                if let Some(existing) = Projects::open_global(path, &global)?.find(None, &new_dir) {
                    return Err(Error::new(Message::ProjectAlreadyRegistered {
                        path: new_dir,
                        key: existing.key,
                        config: path.to_owned(),
                    }));
                }
            }

            let key = projects.rename(&project.key, &new_dir)?;
            projects.save()?;
            commit(
                ui,
                cx,
                projects.path(),
                &format!("kick config mv {} {key}", project.key),
            )?;
            println!(
                "Moved {} to {key} in {}",
                project.key,
                global::display(cx.home, projects.path())
            );
        }
        Action::Edit { path, config } => {
            let (raw, dir) = match path {
                Some(path) => (Some(path.as_str()), resolve_arg(cx, path)),
                None => (None, checkout_root(cx.fs, cx.current_dir)),
            };

            let (projects, project) =
                declaring(cx, &global, scope, &files, config.as_deref(), raw, &dir)?;
            edit(ui, cx, &global, projects, project)?;
        }
        Action::Sync => {
            sync_locations(ui, cx, &global, scope)?;
        }
        Action::Transfer {
            old_id,
            new_id,
            path,
            from_config,
            to_config,
        } => {
            if opts.id.is_some() {
                return Err(Error::new(Message::ConfigIdNotApplicable {
                    subcommand: "transfer",
                    hint: Some("pass the source and destination ids as arguments instead"),
                }));
            }

            transfer(
                ui,
                cx,
                &global,
                old_id,
                new_id,
                path.as_deref(),
                from_config.as_deref(),
                to_config.as_deref(),
            )?;
        }
        Action::Root { path, clear } => {
            if opts.id.is_some() {
                return Err(Error::new(Message::ConfigIdNotApplicable {
                    subcommand: "root",
                    hint: None,
                }));
            }

            root(cx, &global, path.as_deref(), *clear)?;
        }
        Action::Repos(..) | Action::Migrate { .. } => {
            return Err(Error::new(Message::Bug {
                what: "`kick config` did not handle a command early",
            }));
        }
    }

    Ok(())
}

/// List the projects registered in `files`, followed by the ones which are only
/// discovered by them.
fn ls(
    cx: &Cx<'_>,
    global: &Global,
    scope: Option<Location<'_>>,
    files: &[&Path],
    o: &mut impl Write,
) -> Result<()> {
    let mut list = Vec::new();

    for &path in files {
        let projects = Projects::open_global(path, global)?;
        list.extend(projects.list().into_iter().map(|p| (path, p)));
    }

    let discovered = global
        .discovered
        .iter()
        .filter(|d| !d.has_section && files.contains(&d.file.as_path()))
        .collect::<Vec<_>>();

    let write = || -> io::Result<()> {
        if list.is_empty() && discovered.is_empty() {
            writeln!(o, "No projects registered in {}", searched(global, scope))?;
            writeln!(o, "Register one with `kick config add <path>`")?;
            return Ok(());
        }

        for (file, project) in list {
            let mut found = None;

            match &project.path {
                Ok(path) => {
                    let exists = if cx.fs.is_dir(path) { "" } else { " (missing)" };

                    writeln!(o, "{}{exists}", project.key)?;

                    if project.key != global::display(cx.home, path) {
                        writeln!(o, "  path: {}", path.tilde())?;
                    }

                    found = global.discovered_at(path);
                }
                Err(error) => {
                    writeln!(o, "{} (error)", project.key)?;
                    writeln!(o, "  error: {error}")?;
                }
            }

            match (&project.url, found) {
                (Some(url), _) => writeln!(o, "  url: {url}")?,
                (None, Some(..)) => writeln!(o, "  url: none, the one of `origin` is used")?,
                (None, None) => writeln!(o, "  url: none, kick ignores projects without a url")?,
            }

            if let Some(found) = found {
                writeln!(o, "  discovered by: {}", found.describe(cx.home))?;
            }

            if let Some(repo) = global.location_of(file).and_then(|l| l.repo()) {
                writeln!(o, "  repo: {}", repo.name)?;
            }

            if file != cx.config {
                writeln!(o, "  config: {}", global::display(cx.home, file))?;
            }
        }

        for project in discovered {
            writeln!(o, "{}", global::display(cx.home, &project.dir))?;
            writeln!(o, "  discovered by: {}", project.describe(cx.home))?;

            if let Some(repo) = global.location_of(&project.file).and_then(|l| l.repo()) {
                writeln!(o, "  repo: {}", repo.name)?;
            }
        }

        Ok(())
    };

    write().context(Message::WritingOutput)
}

/// Describe the locations searched for projects: the one in `scope`, or every
/// location.
fn searched(global: &Global, scope: Option<Location<'_>>) -> String {
    match scope {
        Some(location) => location.describe(),
        None => global
            .locations()
            .map(|l| l.describe())
            .collect::<Vec<_>>()
            .join(", "),
    }
}

/// Resolve the `--config` argument `config` to the global configuration file
/// it names, which must be one kick loads, and one of the location in `scope`
/// if given.
fn config_file(
    cx: &Cx<'_>,
    global: &Global,
    scope: Option<Location<'_>>,
    config: &Path,
) -> Result<PathBuf> {
    let path = resolve_arg(cx, &config.to_string_lossy());

    if !global.loads(&path) {
        return Err(Error::new(Message::ConfigNotGlobalFile {
            path,
            kick_toml: cx.config.to_owned(),
            user_d: global.dir().join(USER_D),
            repos_d: global.dir().join(REPOS_D),
        }));
    }

    if let Some(location) = scope
        && !location.owns(&path)
    {
        return Err(Error::new(Message::ConfigFileNotInScope {
            path,
            location: location.describe(),
        }));
    }

    Ok(path)
}

/// Open the global configuration file among `files` which declares the
/// project registered under the key `raw` or at `dir`, or the file `config`
/// if it is given.
fn declaring(
    cx: &Cx<'_>,
    global: &Global,
    scope: Option<Location<'_>>,
    files: &[&Path],
    config: Option<&Path>,
    raw: Option<&str>,
    dir: &Path,
) -> Result<(Projects, Project)> {
    if let Some(config) = config {
        let projects = Projects::open_global(&config_file(cx, global, scope, config)?, global)?;

        if projects.find(raw, dir).is_none() {
            refuse_discovered(cx, global, dir)?;
        }

        let project = projects.get(raw, dir)?;
        return Ok((projects, project));
    }

    let mut found = Vec::new();

    for &path in files {
        let projects = Projects::open_global(path, global)?;

        if let Some(project) = projects.find(raw, dir) {
            found.push((projects, project));
        }
    }

    if found.len() > 1 {
        let files = found
            .iter()
            .map(|(projects, _)| global::display(cx.home, projects.path()))
            .collect::<Vec<_>>();

        return Err(Error::new(Message::ConfigRegisteredInMultipleFiles {
            dir: dir.to_owned(),
            files: files.join(", "),
        }));
    }

    match found.pop() {
        Some(found) => Ok(found),
        None => {
            refuse_discovered(cx, global, dir)?;

            Err(Error::new(Message::ConfigProjectNotRegistered {
                dir: dir.to_owned(),
                searched: searched(global, scope),
            }))
        }
    }
}

/// Fail if the project at `dir` is only known by being discovered, so there is
/// no section of it to change.
fn refuse_discovered(cx: &Cx<'_>, global: &Global, dir: &Path) -> Result<()> {
    if let Some(discovered) = global.discovered_at(dir)
        && !discovered.has_section
    {
        return Err(Error::new(Message::ConfigProjectDiscoveredOnly {
            dir: dir.to_owned(),
            source: discovered.describe(cx.home),
        }));
    }

    Ok(())
}

/// Edit the settings of `project` in an editor, saving them to the global
/// configuration file `projects` which declares it.
#[allow(clippy::disallowed_methods, reason = "the editor opens the file")]
fn edit(
    ui: &Scope,
    cx: &Cx<'_>,
    global: &Global,
    mut projects: Projects,
    project: Project,
) -> Result<()> {
    let original = projects.settings(&project.key)?;

    let file = tempfile::Builder::new()
        .prefix("kick-config-")
        .suffix(".toml")
        .tempfile()
        .context(Message::CreatingTempFilePlain)?
        .into_temp_path();

    fs::write(&file, &original).with_context(|| Message::WritingFile(file.to_path_buf()))?;

    run_editor(ui, &file)?;

    let edited =
        fs::read_to_string(&file).with_context(|| Message::ReadingFile(file.to_path_buf()))?;

    if edited == original {
        println!("No changes made to {}", project.key);
        return Ok(());
    }

    let discovered = project
        .path
        .as_ref()
        .is_ok_and(|path| global.discovered_at(path).is_some());

    let global = global.layer(projects.path());

    if let Err(error) = apply(cx.fs, &mut projects, &global, &project.key, &edited) {
        let kept = file.keep().context(Message::KeepingTempFile)?;

        return Err(error).with_context(|| Message::ConfigEditsNotSaved {
            key: project.key.clone(),
            kept,
        });
    }

    projects.save()?;
    commit(
        ui,
        cx,
        projects.path(),
        &format!("kick config edit {}", project.key),
    )?;

    println!(
        "Updated {} in {}",
        project.key,
        global::display(cx.home, projects.path())
    );

    if !discovered
        && !projects
            .list()
            .iter()
            .any(|p| p.key == project.key && p.url.is_some())
    {
        println!(
            "Note: {} has no url, kick ignores projects without a url",
            project.key
        );
    }

    Ok(())
}

/// Transfer a project's `[repo."<key>"]` configuration from `old_id` to
/// `new_id`, preserving its settings and comments and committing both files
/// if they are in git checkouts.
fn transfer(
    ui: &Scope,
    cx: &Cx<'_>,
    global: &Global,
    old_id: &str,
    new_id: &str,
    path: Option<&str>,
    from_config: Option<&Path>,
    to_config: Option<&Path>,
) -> Result<()> {
    let old_loc = global.location(old_id)?;
    let new_loc = global.location(new_id)?;

    let (raw, dir) = match path {
        Some(path) => (Some(path), resolve_arg(cx, path)),
        None => (None, checkout_root(cx.fs, cx.current_dir)),
    };

    let old_files = old_loc.files();
    let (mut src_projects, project) = declaring(
        cx,
        global,
        Some(old_loc),
        &old_files,
        from_config,
        raw,
        &dir,
    )?;

    let dest_file = match to_config {
        Some(config) => config_file(cx, global, Some(new_loc), config)?,
        None => new_loc.kick_toml().to_owned(),
    };

    if global::normalize(src_projects.path()) == global::normalize(&dest_file) {
        return Err(Error::new(Message::ConfigAlreadyInDest {
            key: project.key,
            dest: global::display(cx.home, &dest_file),
        }));
    }

    let target_dir = project.path.as_deref().unwrap_or(&dir);

    for &existing_file in &new_loc.files() {
        if let Some(existing) =
            Projects::open_global(existing_file, global)?.find(Some(&project.key), target_dir)
        {
            return Err(Error::new(Message::ProjectAlreadyRegistered {
                path: target_dir.to_owned(),
                key: existing.key,
                config: existing_file.to_owned(),
            }));
        }
    }

    let depends_on_version = src_projects.depends_on_version(&project.key);
    let entry = src_projects.take_entry(&project.key)?;
    let mut dst_projects = Projects::open_global(&dest_file, global)?;
    dst_projects.version_if_empty()?;

    if depends_on_version && src_projects.version()? != dst_projects.version()? {
        return Err(Error::new(Message::ConfigTransferVersions {
            from: src_projects.path().to_owned(),
            to: dest_file,
        }));
    }

    dst_projects.insert_entry(&project.key, &entry)?;

    // Save the destination first so a failure doesn't lose the entry.
    dst_projects.save()?;
    src_projects.save()?;

    let message = format!(
        "kick config transfer {} {} {}",
        old_loc.id(),
        new_loc.id(),
        project.key
    );
    commit(ui, cx, dst_projects.path(), &message)?;
    commit(ui, cx, src_projects.path(), &message)?;

    println!(
        "Transferred {} from {} ({}) to {} ({})",
        project.key,
        old_loc.id(),
        global::display(cx.home, src_projects.path()),
        new_loc.id(),
        global::display(cx.home, dst_projects.path()),
    );

    Ok(())
}

/// Show, set, or clear the sync `root` in `config.toml`.
fn root(cx: &Cx<'_>, global: &Global, path: Option<&Path>, clear: bool) -> Result<()> {
    let config_toml = global::display(cx.home, &global.config_toml());

    if clear {
        global.set_root(None)?;
        println!("Cleared `root` in {config_toml}");
        return Ok(());
    }

    let Some(path) = path else {
        match global.configured_root()? {
            Some(root) => println!("{root} (set in {config_toml})"),
            None => println!(
                "No root configured in {config_toml}, set one with `kick config root <path>`"
            ),
        }

        return Ok(());
    };

    let resolved = resolve_arg(cx, &path.to_string_lossy());
    let stored = global::storage_key(cx.home, &resolved);
    global.set_root(Some(&stored))?;
    println!("Set `root = \"{stored}\"` in {config_toml}");
    Ok(())
}

/// Commit the global configuration file `file`, see [`commit_files`].
fn commit(ui: &Scope, cx: &Cx<'_>, file: &Path, command: &str) -> Result<()> {
    commit_files(ui, cx, file, &[], command)
}

/// Commit the global configuration file `file` along with the `others` it
/// refers to, just written by `command`, if they are inside of a git work tree
/// and not ignored.
///
/// Only these are committed, anything else which is staged is left alone.
fn commit_files(
    ui: &Scope,
    cx: &Cx<'_>,
    file: &Path,
    others: &[&Path],
    command: &str,
) -> Result<()> {
    let (Some(git), Some(dir)) = (cx.git, file.parent()) else {
        return Ok(());
    };

    let committed = (|| {
        if !git.is_work_tree(ui, dir)? || git.is_ignored(ui, dir, file)? {
            return Ok(false);
        }

        let mut files = vec![file];

        for other in others {
            if !git.is_ignored(ui, dir, other)? {
                files.push(other);
            }
        }

        git.commit_paths(ui, dir, &files, command)
    })();

    match committed {
        Ok(true) => {
            println!("Committed {} ({command})", global::display(cx.home, file));
            Ok(())
        }
        Ok(false) => Ok(()),
        Err(error) => {
            Err(error).with_context(|| Message::ConfigWrittenNotCommitted(file.to_owned()))
        }
    }
}

/// The result of synchronizing a single configuration checkout.
enum SyncOutcome {
    UpToDate {
        upstream: String,
    },
    Empty {
        upstream: String,
    },
    FastForwarded {
        upstream: String,
        behind: usize,
    },
    Pushed {
        upstream: String,
        ahead: usize,
    },
    Rebased {
        upstream: String,
        ahead: usize,
        behind: usize,
    },
}

/// Synchronize the location in `scope`, or else every location which is a
/// git checkout, with its upstream branch.
///
/// A repo under `repos.d/` is only synchronized on its own if it is a
/// checkout of its own, otherwise it is part of the top-level checkout.
fn sync_locations(
    ui: &Scope,
    cx: &Cx<'_>,
    global: &Global,
    scope: Option<Location<'_>>,
) -> Result<()> {
    let git = cx
        .git
        .ok_or_else(|| Error::new(Message::ConfigSyncMissingGit))?;

    let targets: Vec<(String, PathBuf)> = if let Some(location) = scope {
        vec![(location.id().to_owned(), location.dir().to_owned())]
    } else if global.repos.is_empty() {
        vec![(global::TOP_LEVEL_ID.to_owned(), global.dir().to_owned())]
    } else {
        let mut dirs = Vec::new();

        for location in global.locations() {
            let dir = location.dir();

            let checkout = match location.repo() {
                Some(..) => cx.fs.exists(dir.join(".git")),
                None => cx.fs.is_dir(dir) && git.is_work_tree(ui, dir)?,
            };

            if checkout {
                dirs.push((location.id().to_owned(), dir.to_owned()));
            }
        }

        if dirs.is_empty() {
            return Err(Error::new(Message::ConfigSyncNoCheckouts {
                searched: searched(global, None),
            }));
        }

        dirs
    };

    let single = targets.len() == 1;
    let group = ui.group("config sync", targets.len());

    let results: Vec<Result<()>> = thread::scope(|s| {
        let handles: Vec<_> = targets
            .into_iter()
            .map(|(id, dir)| {
                let task = group.task(&id);
                s.spawn(terminal::thread(ui, move || {
                    let result = sync_checkout(&task, cx.fs, git, &dir);

                    match result {
                        Ok(outcome) => {
                            let path = global::display(cx.home, &dir);
                            task.result(format_args!("{outcome} ({path})"));
                            task.ok();
                            Ok(())
                        }
                        // A single error is returned as it is, and told there.
                        Err(error) if single => {
                            task.fail();
                            Err(error)
                        }
                        Err(error) => {
                            task.fail_with(&error);
                            Err(error)
                        }
                    }
                }))
            })
            .collect();

        handles
            .into_iter()
            .map(|h| {
                h.join()
                    .unwrap_or_else(|_| Err(Error::new(Message::ConfigSyncWorkerPanicked)))
            })
            .collect()
    });

    if single {
        return results.into_iter().next().unwrap_or(Ok(()));
    }

    let failed = results.iter().filter(|r| r.is_err()).count();

    if failed > 0 {
        return Err(Error::new(Message::ConfigSyncPartialFailure {
            failed,
            total: results.len(),
        }));
    }

    Ok(())
}

impl fmt::Display for SyncOutcome {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SyncOutcome::UpToDate { upstream } => write!(f, "up to date with {upstream}"),
            SyncOutcome::Empty { upstream } => {
                write!(f, "up to date with {upstream} (no commits yet)")
            }
            SyncOutcome::FastForwarded { upstream, behind } => {
                write!(f, "fast-forwarded {} from {upstream}", commits(*behind))
            }
            SyncOutcome::Pushed { upstream, ahead } => {
                write!(f, "pushed {} to {upstream}", commits(*ahead))
            }
            SyncOutcome::Rebased {
                upstream,
                ahead,
                behind,
            } => write!(
                f,
                "rebased {} onto {} from {upstream} and pushed",
                commits(*ahead),
                commits(*behind),
            ),
        }
    }
}

/// Synchronize the git checkout `dir` holding global configuration with its
/// upstream branch.
fn sync_checkout(scope: &Scope, fs: &Filesystem, git: &Git, dir: &Path) -> Result<SyncOutcome> {
    if !fs.is_dir(dir) || !git.is_work_tree(scope, dir)? {
        return Err(Error::new(Message::ConfigNotGitCheckout(dir.to_owned())));
    }

    if git.is_dirty(scope, dir)? {
        return Err(Error::new(Message::ConfigDirtyCheckout(dir.to_owned())));
    }

    let Some(tracking) = git.tracking(scope, dir)? else {
        return Err(Error::new(Message::ConfigDetachedHead(dir.to_owned())));
    };

    let (remote, merge, already_fetched, set_upstream) = match tracking.upstream {
        Some((remote, merge)) => (remote, merge, false, false),
        None => {
            // If the branch has no upstream configured yet, check if there is
            // an empty remote (such as a newly added `origin` with no commits)
            // so the initial push can set up tracking automatically.
            let remotes = git.remotes(scope, dir)?;
            let candidate = match &remotes[..] {
                [remote] => Some(remote),
                remotes => remotes.iter().find(|r| r.as_str() == "origin"),
            };

            let Some(remote) = candidate else {
                return Err(Error::new(Message::ConfigNoUpstreamBranch {
                    branch: tracking.branch,
                    dir: dir.to_owned(),
                }));
            };

            step(scope, format_args!("fetching {remote}"), |scope| {
                git.fetch_remote(scope, dir, remote)
            })
            .with_context(|| Message::GitFetching {
                remote: remote.clone(),
            })?;

            if git.has_remote_refs(scope, dir, remote)? {
                return Err(Error::new(Message::ConfigNoUpstreamBranch {
                    branch: tracking.branch,
                    dir: dir.to_owned(),
                }));
            }

            (
                remote.clone(),
                format!("refs/heads/{}", tracking.branch),
                true,
                true,
            )
        }
    };

    let upstream = format!(
        "{remote}/{}",
        merge.strip_prefix("refs/heads/").unwrap_or(&merge)
    );

    if !already_fetched {
        step(scope, format_args!("fetching {upstream}"), |scope| {
            git.fetch_remote(scope, dir, &remote)
        })
        .with_context(|| Message::GitFetching {
            remote: upstream.clone(),
        })?;
    }

    let has_head = git.rev_exists(scope, dir, "HEAD")?;
    let has_upstream = !set_upstream && git.rev_exists(scope, dir, "@{upstream}")?;

    let fast_forward = || {
        step(
            scope,
            format_args!("fast-forwarding to {upstream}"),
            |scope| git.fast_forward_upstream(scope, dir),
        )
        .with_context(|| Message::GitFastForwarding {
            upstream: upstream.clone(),
        })
    };

    match (has_head, has_upstream) {
        (false, false) => Ok(SyncOutcome::Empty { upstream }),
        (true, false) => {
            let ahead = git.commit_count(scope, dir, "HEAD").with_context(|| {
                Message::GitCountingCommits {
                    ref_name: tracking.branch.clone(),
                }
            })?;
            step(
                scope,
                format_args!("pushing {} to {upstream}", commits(ahead)),
                |scope| git.push_head_set_upstream(scope, dir, &remote, &merge),
            )
            .with_context(|| Message::GitPushing {
                branch: tracking.branch.clone(),
                upstream: upstream.clone(),
            })?;
            Ok(SyncOutcome::Pushed { upstream, ahead })
        }
        (false, true) => {
            let behind = git
                .commit_count(scope, dir, "@{upstream}")
                .with_context(|| Message::GitCountingCommits {
                    ref_name: upstream.clone(),
                })?;
            fast_forward()?;
            Ok(SyncOutcome::FastForwarded { upstream, behind })
        }
        (true, true) => {
            let (ahead, behind) =
                git.ahead_behind(scope, dir)
                    .with_context(|| Message::GitComparing {
                        branch: tracking.branch.clone(),
                        upstream: upstream.clone(),
                    })?;

            let push = || {
                step(
                    scope,
                    format_args!("pushing {} to {upstream}", commits(ahead)),
                    |scope| git.push_head(scope, dir, &remote, &merge),
                )
                .with_context(|| Message::GitPushing {
                    branch: tracking.branch.clone(),
                    upstream: upstream.clone(),
                })
            };

            match (ahead, behind) {
                (0, 0) => Ok(SyncOutcome::UpToDate { upstream }),
                (0, behind) => {
                    fast_forward()?;
                    Ok(SyncOutcome::FastForwarded { upstream, behind })
                }
                (ahead, 0) => {
                    push()?;
                    Ok(SyncOutcome::Pushed { upstream, ahead })
                }
                (ahead, behind) => {
                    step(scope, format_args!("rebasing onto {upstream}"), |scope| {
                        if let Some(output) = git.rebase_upstream(scope, dir)? {
                            return Err(Error::new(Message::ConfigRebaseConflict {
                                commits: commits(ahead),
                                dir: dir.to_owned(),
                                upstream: upstream.clone(),
                                output,
                            }));
                        }

                        Ok(())
                    })?;

                    push()?;
                    Ok(SyncOutcome::Rebased {
                        upstream,
                        ahead,
                        behind,
                    })
                }
            }
        }
    }
}

/// Run `f` as the step `name` of `scope`.
fn step<T>(
    scope: &Scope,
    name: impl fmt::Display,
    f: impl FnOnce(&Scope) -> Result<T>,
) -> Result<T> {
    scope.step(name).run(f)
}

/// Describe a number of commits.
pub(super) fn commits(n: usize) -> String {
    if n == 1 {
        String::from("1 commit")
    } else {
        format!("{n} commits")
    }
}

/// Validate the edited settings of the project registered under `key` and
/// replace its settings with them.
fn apply(
    fs: &Filesystem,
    projects: &mut Projects,
    global: &Global,
    key: &str,
    edited: &str,
) -> Result<()> {
    let doc = manifest::parse(edited).context(Message::InvalidToml)?;
    let table = manifest::settings(&doc).context(Message::InvalidToml)?;
    let errors = config::validate_global_repo(fs, global, projects.version()?, table)?;

    if !errors.is_empty() {
        let mut details = String::new();

        for error in errors {
            details.push_str("\n  ");
            details.push_str(&error);
        }

        return Err(Error::new(Message::ConfigInvalidSettings { details }));
    }

    projects
        .set_settings(key, edited)
        .context(Message::InvalidToml)?;
    Ok(())
}

/// Open `path` in the editor of the user, which is taken from `$VISUAL` or
/// `$EDITOR` and may include arguments, such as `code --wait`.
pub(crate) fn run_editor(scope: &Scope, path: &Path) -> Result<()> {
    let editor = ["VISUAL", "EDITOR"]
        .into_iter()
        .filter_map(std::env::var_os)
        .find(|value| !value.is_empty());

    let (mut command, display) = match editor {
        Some(editor) => (
            editor_command(&editor),
            editor.to_string_lossy().into_owned(),
        ),
        None => {
            let editor = if cfg!(windows) { "notepad" } else { "vi" };
            (Command::new(editor), editor.to_owned())
        }
    };

    let status = command
        .arg(path)
        .status(scope)
        .with_context(|| Message::RunningEditor {
            editor: display.clone(),
        })?;

    if !status.success() {
        return Err(Error::new(Message::EditorFailed {
            editor: display,
            status: status.to_string(),
        }));
    }

    Ok(())
}

/// Build the command for an editor specified by the user, which may include
/// arguments.
///
/// Like git, the editor is run through the shell so that it may quote its
/// arguments, with the file to edit passed as an argument to it.
#[cfg(not(windows))]
fn editor_command(editor: &OsString) -> Command {
    let mut script = editor.clone();
    script.push(" \"$@\"");

    let mut command = Command::new("sh");
    command.arg("-c").arg(script).arg(editor);
    command
}

/// Build the command for an editor specified by the user, which may include
/// arguments separated by whitespace.
#[cfg(windows)]
fn editor_command(editor: &OsString) -> Command {
    let editor = editor.to_string_lossy();
    let mut parts = editor.split_whitespace();
    let mut command = Command::new(parts.next().unwrap_or("notepad"));
    command.args(parts);
    command
}

/// Resolve a path given on the command line, which is relative to the
/// current directory unless it starts with `~/` or is absolute.
fn resolve_arg(cx: &Cx<'_>, value: &str) -> PathBuf {
    global::resolve(cx.home, cx.current_dir, value)
}

/// Find the git checkout containing `dir`, or `dir` itself if there is none.
fn checkout_root(fs: &Filesystem, dir: &Path) -> PathBuf {
    let dir = global::normalize(dir);

    dir.ancestors()
        .find(|p| fs.exists(p.join(".git")))
        .map(Path::to_path_buf)
        .unwrap_or(dir)
}

fn detect_url(ui: &Scope, git: Option<&Git>, dir: &Path) -> Result<String> {
    let git = git.ok_or_else(|| Error::new(Message::ConfigNoUrlNoGit))?;

    let mut url = git
        .get_url(ui, dir, "origin")
        .with_context(|| Message::ConfigDetectingOriginUrl(dir.to_owned()))?;

    // The registered url is also used for fetching, and other hosts might need
    // the suffix.
    if url.domain() == Some("github.com") {
        strip_git_suffix(&mut url);
    }

    Ok(url.to_string())
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::{Path, PathBuf};

    use fanfare::Scope;
    use fanfare::testing::Recorder;

    use super::{Action, Cx, Opts, entry, repos};
    use crate::global::Global;
    use crate::system::Git;
    use crate::testing::real;
    use crate::worktree::tests::git;

    struct Fixture {
        _dir: tempfile::TempDir,
        home: PathBuf,
        config: PathBuf,
    }

    impl Fixture {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let home = dir.path().join("home");
            let config = dir.path().join("config/kick/Kick.toml");
            fs::create_dir_all(config.parent().unwrap().join("user.d")).unwrap();
            fs::create_dir_all(&home).unwrap();

            Self {
                _dir: dir,
                home,
                config,
            }
        }

        fn user_d(&self, name: &str) -> PathBuf {
            self.config.parent().unwrap().join("user.d").join(name)
        }

        fn dir(&self) -> &Path {
            self.config.parent().unwrap()
        }

        fn run(&self, git: Option<&Git>, action: Action) -> crate::error::Result<()> {
            self.run_in(&Recorder::new(), git, action)
        }

        fn run_in(
            &self,
            scope: &Scope,
            git: Option<&Git>,
            action: Action,
        ) -> crate::error::Result<()> {
            let cx = Cx {
                fs: &real(),
                config: &self.config,
                home: &self.home,
                current_dir: &self.home,
                git,
            };

            entry(scope, &cx, &Opts { id: None, action })
        }

        fn mv(&self, old: &str, new: &str) -> crate::error::Result<()> {
            self.run(None, mv(old, new))
        }

        fn run_id(&self, git: Option<&Git>, id: &str, action: Action) -> crate::error::Result<()> {
            let cx = Cx {
                fs: &real(),
                config: &self.config,
                home: &self.home,
                current_dir: &self.home,
                git,
            };

            entry(
                &Recorder::new(),
                &cx,
                &Opts {
                    id: Some(id.to_owned()),
                    action,
                },
            )
        }

        /// Create the configuration repo `name` under `repos.d/` with the
        /// given `Kick.toml`, returning its path.
        fn repo(&self, name: &str, kick: &str) -> PathBuf {
            let path = self.dir().join("repos.d").join(name).join("Kick.toml");
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, kick).unwrap();
            path
        }
    }

    fn add(path: &str) -> Action {
        Action::Add {
            path: Some(PathBuf::from(path)),
            url: Some(format!("https://example.com/{path}")),
            config: None,
        }
    }

    fn remove(path: &str) -> Action {
        Action::Rm {
            path: path.to_owned(),
            config: None,
        }
    }

    fn read(path: &Path) -> String {
        fs::read_to_string(path).unwrap()
    }

    fn mv(old: &str, new: &str) -> Action {
        Action::Mv {
            old: old.to_owned(),
            new: PathBuf::from(new),
            config: None,
        }
    }

    /// Run git in `dir` and return what it printed, trimmed.
    fn output(dir: &Path, args: &[&str]) -> String {
        let output = std::process::Command::new("git")
            .args(args)
            .current_dir(dir)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    }

    /// Configure a checkout so that commits made by kick, which don't pass
    /// any `-c` options, work regardless of the user's git configuration.
    fn configure(dir: &Path) {
        for (key, value) in [
            ("user.name", "test"),
            ("user.email", "test@example.com"),
            ("core.hooksPath", "/dev/null"),
            ("commit.gpgsign", "false"),
        ] {
            git(dir, &["config", key, value]);
        }
    }

    fn commit_all(dir: &Path, message: &str) {
        git(dir, &["add", "--all"]);
        git(dir, &["commit", "-q", "-m", message]);
    }

    /// A global configuration directory cloned from a bare remote, and
    /// another clone of the same remote standing in for another machine.
    struct Synced {
        f: Fixture,
        other: PathBuf,
        git: Git,
    }

    impl Synced {
        fn new() -> Self {
            let f = Fixture::new();
            let base = f._dir.path();
            let remote = base.join("remote.git");
            let other = base.join("other");

            git(base, &["init", "-q", "--bare", remote.to_str().unwrap()]);
            git(base, &["init", "-q", f.dir().to_str().unwrap()]);
            configure(f.dir());
            fs::write(
                &f.config,
                "[repo.\"~/a\"]\nurl = \"https://example.com/a\"\n",
            )
            .unwrap();
            commit_all(f.dir(), "initial");
            git(
                f.dir(),
                &["remote", "add", "origin", remote.to_str().unwrap()],
            );
            git(f.dir(), &["push", "-q", "-u", "origin", "main"]);

            git(
                base,
                &[
                    "clone",
                    "-q",
                    remote.to_str().unwrap(),
                    other.to_str().unwrap(),
                ],
            );
            configure(&other);

            Self {
                f,
                other,
                git: Git::new("git".into()),
            }
        }

        fn sync(&self) -> crate::error::Result<()> {
            self.sync_in(&Recorder::new())
        }

        fn sync_in(&self, scope: &Scope) -> crate::error::Result<()> {
            self.f.run_in(scope, Some(&self.git), Action::Sync)
        }

        fn commit_other(&self, name: &str, content: &str) {
            let path = self.other.join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, content).unwrap();
            commit_all(&self.other, name);
            git(&self.other, &["push", "-q", "origin", "main"]);
        }

        fn commit_local(&self, name: &str, content: &str) {
            fs::write(self.f.dir().join(name), content).unwrap();
            commit_all(self.f.dir(), name);
        }

        fn head(&self, dir: &Path) -> String {
            output(dir, &["rev-parse", "HEAD"])
        }

        fn remote_head(&self) -> String {
            output(&self.other, &["ls-remote", "origin", "refs/heads/main"])
                .split_whitespace()
                .next()
                .unwrap()
                .to_owned()
        }
    }

    #[test]
    fn commits_only_the_edited_file() {
        let f = Fixture::new();
        let g = Git::new("git".into());
        let dir = f.dir();

        git(dir, &["init", "-q"]);
        configure(dir);
        fs::write(
            &f.config,
            "[repo.\"~/a\"]\nurl = \"https://example.com/a\"\n",
        )
        .unwrap();
        commit_all(dir, "initial");

        // Something unrelated which is staged stays staged.
        fs::write(dir.join("notes.txt"), "notes").unwrap();
        git(dir, &["add", "notes.txt"]);

        f.run(Some(&g), mv("~/a", "~/moved/a")).unwrap();

        assert_eq!(
            output(dir, &["log", "-1", "--format=%s"]),
            "kick config mv ~/a ~/moved/a"
        );
        assert_eq!(
            output(dir, &["show", "--name-only", "--format=", "HEAD"]),
            "Kick.toml"
        );
        assert_eq!(output(dir, &["status", "--porcelain"]), "A  notes.txt");

        // A new file under `user.d/` is added and committed.
        f.run(
            Some(&g),
            Action::Add {
                path: Some(PathBuf::from("~/b")),
                url: Some("https://example.com/b".into()),
                config: Some(f.user_d("work.toml")),
            },
        )
        .unwrap();

        assert_eq!(
            output(dir, &["log", "-1", "--format=%s"]),
            "kick config add ~/b"
        );
        assert_eq!(
            output(dir, &["show", "--name-only", "--format=", "HEAD"]),
            "user.d/work.toml"
        );
        assert_eq!(output(dir, &["status", "--porcelain"]), "A  notes.txt");
    }

    #[test]
    fn add_strips_git_suffix_from_detected_github_url() {
        for (origin, url, expected) in [
            (
                "git@github.com:owner/a.git",
                None,
                "https://github.com/owner/a",
            ),
            (
                "https://github.com/owner/a.git",
                None,
                "https://github.com/owner/a",
            ),
            (
                "git@example.com:owner/a.git",
                None,
                "https://example.com/owner/a.git",
            ),
            (
                "git@github.com:owner/a.git",
                Some("https://github.com/owner/a.git"),
                "https://github.com/owner/a.git",
            ),
        ] {
            let f = Fixture::new();
            let g = Git::new("git".into());
            let dir = f.home.join("a");

            git(&f.home, &["init", "-q", dir.to_str().unwrap()]);
            git(&dir, &["remote", "add", "origin", origin]);

            f.run(
                Some(&g),
                Action::Add {
                    path: Some(PathBuf::from("~/a")),
                    url: url.map(str::to_owned),
                    config: None,
                },
            )
            .unwrap();

            assert_eq!(
                read(&f.config),
                format!("kick = \"1.0\"\n\n[repo.\"~/a\"]\nurl = \"{expected}\"\n"),
                "origin {origin:?}, url {url:?}"
            );
        }
    }

    #[test]
    fn leaves_ignored_and_untracked_directories_alone() {
        let f = Fixture::new();
        let g = Git::new("git".into());
        let kick = "[repo.\"~/a\"]\nurl = \"https://example.com/a\"\n";
        fs::write(&f.config, kick).unwrap();

        // Not a git checkout.
        f.run(Some(&g), mv("~/a", "~/b")).unwrap();
        assert!(read(&f.config).contains("~/b"));

        // An ignored file.
        let dir = f.dir();
        git(dir, &["init", "-q"]);
        configure(dir);
        fs::write(dir.join(".gitignore"), "Kick.toml\n").unwrap();
        git(dir, &["add", ".gitignore"]);
        git(dir, &["commit", "-q", "-m", "initial"]);

        f.run(Some(&g), mv("~/b", "~/c")).unwrap();
        assert!(read(&f.config).contains("~/c"));
        assert_eq!(output(dir, &["log", "--format=%s"]), "initial");
    }

    #[test]
    fn sync_is_up_to_date() {
        let s = Synced::new();
        let head = s.head(s.f.dir());
        s.sync().unwrap();
        assert_eq!(s.head(s.f.dir()), head);
    }

    #[test]
    fn sync_fast_forwards() {
        let s = Synced::new();
        s.commit_other("user.d/other.toml", "");
        s.sync().unwrap();
        assert_eq!(s.head(s.f.dir()), s.head(&s.other));
    }

    #[test]
    fn sync_pushes() {
        let s = Synced::new();
        s.commit_local("user.d/local.toml", "");
        s.sync().unwrap();
        assert_eq!(s.remote_head(), s.head(s.f.dir()));
    }

    #[test]
    fn sync_rebases_and_pushes() {
        let s = Synced::new();
        s.commit_other("user.d/other.toml", "");
        s.commit_local("user.d/local.toml", "");
        let other = s.head(&s.other);

        let (result, shown) = crate::terminal::capture(1, |scope| s.sync_in(scope));
        result.unwrap();
        let shown = shown.to_string();

        for command in ["fetch --quiet origin", "rebase --quiet", "push --quiet"] {
            assert!(shown.contains(&format!("git {command}")), "{shown}");
        }

        let dir = s.f.dir();
        assert_eq!(s.remote_head(), s.head(dir));
        assert_eq!(output(dir, &["rev-parse", "HEAD~1"]), other);
        assert_eq!(
            output(dir, &["log", "-1", "--format=%s"]),
            "user.d/local.toml"
        );
    }

    #[test]
    fn sync_aborts_conflicting_rebase() {
        let s = Synced::new();
        s.commit_other("Kick.toml", "# other\n");
        s.commit_local("Kick.toml", "# local\n");
        let local = s.head(s.f.dir());
        let remote = s.remote_head();

        let error = s.sync().unwrap_err().display_chain().to_string();
        assert!(error.contains("conflicts"), "{error}");

        let dir = s.f.dir();
        assert_eq!(s.head(dir), local);
        assert_eq!(s.remote_head(), remote);
        assert_eq!(output(dir, &["status", "--porcelain"]), "");
        assert!(!dir.join(".git/rebase-merge").exists());
        assert!(!dir.join(".git/rebase-apply").exists());
    }

    #[test]
    fn sync_refuses() {
        let s = Synced::new();
        let dir = s.f.dir();

        // Dirty.
        fs::write(dir.join("Kick.toml"), "# dirty\n").unwrap();
        let error = s.sync().unwrap_err().display_chain().to_string();
        assert!(error.contains("uncommitted changes"), "{error}");
        git(dir, &["checkout", "--", "Kick.toml"]);

        // No upstream.
        git(dir, &["checkout", "-q", "-b", "local"]);
        let error = s.sync().unwrap_err().display_chain().to_string();
        assert!(error.contains("Branch `local`"), "{error}");
        assert!(error.contains("no upstream"), "{error}");

        // Not a git checkout.
        let f = Fixture::new();
        let error = f
            .run(Some(&s.git), Action::Sync)
            .unwrap_err()
            .display_chain()
            .to_string();
        assert!(error.contains("not a git checkout"), "{error}");
    }

    #[test]
    fn moves_project_in_kick_toml() {
        let f = Fixture::new();

        fs::write(
            &f.config,
            "# Global\n\n[repo.\"~/a\"]\n# the a project\nurl = \"https://example.com/a\"\nos = [\"linux\"]\n\n[repo.\"~/a\".env]\nX = \"1\"\n\n[repo.\"~/b\"]\nurl = \"https://example.com/b\"\n",
        )
        .unwrap();

        f.mv("~/a", "~/moved/a").unwrap();

        assert_eq!(
            read(&f.config),
            "# Global\n\n[repo.\"~/moved/a\"]\n# the a project\nurl = \"https://example.com/a\"\nos = [\"linux\"]\n\n[repo.\"~/moved/a\".env]\nX = \"1\"\n\n[repo.\"~/b\"]\nurl = \"https://example.com/b\"\n",
        );

        // By resolved path rather than key, and out of the home directory.
        f.mv(&f.home.join("b").to_string_lossy(), "/opt/b").unwrap();
        assert!(read(&f.config).ends_with("[repo.\"/opt/b\"]\nurl = \"https://example.com/b\"\n"));
    }

    #[test]
    fn moves_project_in_user_d() {
        let f = Fixture::new();
        let file = f.user_d("work.toml");
        let kick = "[repo.\"~/a\"]\nurl = \"https://example.com/a\"\n";

        fs::write(&f.config, kick).unwrap();
        fs::write(
            &file,
            "[repo]\n\"~/b\" = { url = \"https://example.com/b\" } # b\n\"~/c\" = { url = \"https://example.com/c\" }\n",
        )
        .unwrap();

        f.mv("~/b", "~/work/b").unwrap();

        assert_eq!(
            read(&file),
            "[repo]\n\"~/work/b\" = { url = \"https://example.com/b\" } # b\n\"~/c\" = { url = \"https://example.com/c\" }\n",
        );
        assert_eq!(read(&f.config), kick);
    }

    #[test]
    fn refuses_unregistered_project() {
        let f = Fixture::new();
        let kick = "[repo.\"~/a\"]\nurl = \"https://example.com/a\"\n";
        fs::write(&f.config, kick).unwrap();

        let error = f.mv("~/missing", "~/b").unwrap_err();
        assert!(
            error.to_string().contains("No project registered"),
            "{error}"
        );
        assert_eq!(read(&f.config), kick);
    }

    #[test]
    fn adds_lists_and_removes_path_with_dollar() {
        let f = Fixture::new();
        let name = "a$KICK_TEST_UNSET";
        let new = "b$KICK_TEST_UNSET";
        fs::create_dir(f.home.join(name)).unwrap();
        fs::create_dir(f.home.join(new)).unwrap();

        let ls = || {
            let global = Global::new(&real(), &f.config, &f.home, false);
            let cx = Cx {
                fs: &real(),
                config: &f.config,
                home: &f.home,
                current_dir: &f.home,
                git: None,
            };
            let mut out = Vec::new();
            super::ls(&cx, &global, None, &[&f.config], &mut out).unwrap();
            String::from_utf8(out).unwrap()
        };

        f.run(None, add(name)).unwrap();
        let kick = read(&f.config);
        assert!(kick.contains("[repo.\"~/a$$KICK_TEST_UNSET\"]"), "{kick}");

        let out = ls();
        assert!(out.starts_with("~/a$$KICK_TEST_UNSET\n  path: "), "{out}");
        assert!(!out.contains("error"), "{out}");

        let e = error(f.run(None, add(name)));
        assert!(e.contains("already registered"), "{e}");

        f.mv(name, new).unwrap();
        let out = ls();
        assert!(out.starts_with("~/b$$KICK_TEST_UNSET\n  path: "), "{out}");

        f.run(None, remove(new)).unwrap();
        assert!(ls().contains("No projects registered"));
    }

    #[test]
    fn lists_discovered_projects() {
        let f = Fixture::new();

        for name in ["plain", "section", "url"] {
            let dir = f.home.join("repo").join(name);
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("Kick.toml"), "").unwrap();
        }

        fs::write(
            &f.config,
            "[repo.\"~/repo/section\"]\nbranch = \"main\"\n\n[repo.\"~/repo/url\"]\nurl = \"https://example.com/url\"\n",
        )
        .unwrap();
        let a = f.repo("a", "discover = [\"~/repo\"]\n");

        let cx = Cx {
            fs: &real(),
            config: &f.config,
            home: &f.home,
            current_dir: &f.home,
            git: None,
        };

        let global = Global::new(&real(), &f.config, &f.home, false);

        let ls = |id: Option<&str>| {
            let scope = id.map(|id| global.location(id).unwrap());

            let files = match scope {
                Some(scope) => scope.files(),
                None => global.files().collect(),
            };

            let mut out = Vec::new();
            super::ls(&cx, &global, scope, &files, &mut out).unwrap();
            String::from_utf8(out).unwrap()
        };

        let by = format!(
            "  discovered by: `discover = [\"~/repo\"]` in {}\n",
            a.display()
        );
        let registered = format!(
            "~/repo/section\n  url: none, the one of `origin` is used\n{by}~/repo/url\n  url: https://example.com/url\n{by}"
        );
        let discovered = format!("~/repo/plain\n{by}  repo: a\n");

        assert_eq!(ls(None), format!("{registered}{discovered}"));
        assert_eq!(ls(Some(".")), registered);
        assert_eq!(ls(Some("a")), discovered);
    }

    #[test]
    fn refuses_to_change_discovered_project() {
        let f = Fixture::new();
        let dir = f.home.join("repo/plain");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("Kick.toml"), "").unwrap();
        let kick = "discover = [\"~/repo\"]\n";
        fs::write(&f.config, kick).unwrap();
        f.repo("a", "");

        let path = || Some(String::from("~/repo/plain"));

        let actions = [
            remove("~/repo/plain"),
            Action::Rm {
                path: String::from("~/repo/plain"),
                config: Some(f.config.clone()),
            },
            mv("~/repo/plain", "~/repo/other"),
            Action::Edit {
                path: path(),
                config: None,
            },
            Action::Transfer {
                old_id: String::from("."),
                new_id: String::from("a"),
                path: path(),
                from_config: None,
                to_config: None,
            },
        ];

        let expected = format!(
            "is discovered by `discover = [\"~/repo\"]` in {}, and has no [repo] section",
            f.config.display()
        );

        for action in actions {
            let error = f.run(None, action).unwrap_err().to_string();
            assert!(error.contains(&expected), "{error}");
        }

        assert_eq!(read(&f.config), kick);
    }

    #[test]
    fn refuses_registered_destination() {
        let f = Fixture::new();
        let kick = "[repo.\"~/a\"]\nurl = \"https://example.com/a\"\n\n[repo.\"~/b\"]\nurl = \"https://example.com/b\"\n";
        let user = "[repo.\"~/c\"]\nurl = \"https://example.com/c\"\n";
        fs::write(&f.config, kick).unwrap();
        fs::write(f.user_d("work.toml"), user).unwrap();

        // Registered in the same file.
        let error = f.mv("~/a", "~/b").unwrap_err();
        assert!(error.to_string().contains("already registered"), "{error}");

        // Registered in another global file.
        let error = f.mv("~/a", "~/c").unwrap_err();
        assert!(error.to_string().contains("already registered"), "{error}");

        assert_eq!(read(&f.config), kick);
        assert_eq!(read(&f.user_d("work.toml")), user);
    }

    #[test]
    fn adds_to_scoped_and_default_repo() {
        let f = Fixture::new();
        let work = f.repo("work", "");
        let private = f.repo("private", "");

        // Several repos and no top-level Kick.toml: no default.
        let error = f.run(None, add("~/a")).unwrap_err();
        let hints = error
            .chain()
            .find_map(|e| e.downcast_ref::<crate::error::Error>())
            .map(crate::error::Error::hints)
            .unwrap_or_default();
        assert!(
            hints.iter().any(|h| h.contains("--id")),
            "{error:#} (hints: {hints:?})"
        );
        assert!(!f.config.exists());

        f.run_id(None, "work", add("~/a")).unwrap();
        assert!(read(&work).contains("[repo.\"~/a\"]"));

        // A duplicate in any location is refused.
        let error = f.run_id(None, "private", add("~/a")).unwrap_err();
        assert!(error.to_string().contains("already registered"), "{error}");

        fs::write(f.dir().join("repos.toml"), "default = \"private\"\n").unwrap();
        f.run(None, add("~/b")).unwrap();
        assert!(read(&private).contains("[repo.\"~/b\"]"));

        // The top-level configuration.
        f.run_id(None, ".", add("~/c")).unwrap();
        assert!(read(&f.config).contains("[repo.\"~/c\"]"));

        let error = f
            .run_id(None, "missing", add("~/d"))
            .unwrap_err()
            .display_chain()
            .to_string();
        assert!(
            error.contains("No configuration repo named `missing`"),
            "{error}"
        );
        assert!(error.contains("., private, work"), "{error}");

        // A --config outside of the --id location.
        let error = f
            .run_id(
                None,
                "work",
                Action::Add {
                    path: Some(PathBuf::from("~/e")),
                    url: Some("https://example.com/e".into()),
                    config: Some(private.clone()),
                },
            )
            .unwrap_err();
        assert!(error.to_string().contains("given with --id"), "{error}");

        // A file under the repo's own user.d/.
        let user_d = work.parent().unwrap().join("user.d/extra.toml");
        f.run_id(
            None,
            "work",
            Action::Add {
                path: Some(PathBuf::from("~/e")),
                url: Some("https://example.com/e".into()),
                config: Some(user_d.clone()),
            },
        )
        .unwrap();
        assert!(read(&user_d).contains("[repo.\"~/e\"]"));
    }

    #[test]
    fn finds_declaring_repo() {
        let f = Fixture::new();
        let a = "[repo.\"~/a\"]\nurl = \"https://example.com/a\"\n";
        fs::write(&f.config, a).unwrap();
        let work = f.repo("work", a);
        let private = f.repo(
            "private",
            "[repo.\"~/b\"]\nurl = \"https://example.com/b\"\n",
        );

        // Declared in the top-level and a repo.
        let error = f.run(None, remove("~/a")).unwrap_err();
        assert!(
            error.hints().iter().any(|h| h.contains("--id")),
            "{:?}",
            error.hints()
        );

        f.run_id(None, "work", remove("~/a")).unwrap();
        assert_eq!(read(&work), "");
        assert_eq!(read(&f.config), a);

        // Found in a repo without --id.
        f.mv("~/b", "~/moved/b").unwrap();
        assert!(read(&private).contains("~/moved/b"));

        // Not in the scoped repo.
        let error = f.run_id(None, "work", mv("~/moved/b", "~/c")).unwrap_err();
        let error = error.to_string();
        assert!(error.contains("No project registered"), "{error}");
        assert!(error.contains("repo `work`"), "{error}");
        assert!(!error.contains("private"), "{error}");
    }

    #[test]
    fn commits_to_repo_checkout() {
        let f = Fixture::new();
        let g = Git::new("git".into());
        let work = f.repo("work", "");
        let repo = work.parent().unwrap();

        git(repo, &["init", "-q"]);
        configure(repo);
        commit_all(repo, "initial");

        f.run_id(Some(&g), "work", add("~/a")).unwrap();

        assert_eq!(
            output(repo, &["log", "-1", "--format=%s"]),
            "kick config add ~/a"
        );
        assert_eq!(output(repo, &["status", "--porcelain"]), "");
    }

    #[test]
    fn syncs_every_checkout() {
        let s = Synced::new();
        let base = s.f._dir.path();

        // A repo with its own checkout, cloned from its own remote.
        let remote = base.join("work.git");
        let other = base.join("work-other");
        git(base, &["init", "-q", "--bare", remote.to_str().unwrap()]);
        git(
            base,
            &[
                "clone",
                "-q",
                remote.to_str().unwrap(),
                other.to_str().unwrap(),
            ],
        );
        configure(&other);
        fs::write(other.join("Kick.toml"), "").unwrap();
        commit_all(&other, "initial");
        git(&other, &["push", "-q", "origin", "HEAD:main"]);

        let repo = s.f.dir().join("repos.d/work");
        git(
            base,
            &[
                "clone",
                "-q",
                remote.to_str().unwrap(),
                repo.to_str().unwrap(),
            ],
        );
        configure(&repo);
        fs::write(s.f.dir().join(".gitignore"), "repos.d/\n").unwrap();
        s.commit_local(".gitignore", "repos.d/\n");

        fs::write(other.join("Kick.toml"), "# other\n").unwrap();
        commit_all(&other, "other");
        git(&other, &["push", "-q", "origin", "HEAD:main"]);

        // Only the scoped repo.
        s.f.run_id(Some(&s.git), "work", Action::Sync).unwrap();
        assert_eq!(read(&repo.join("Kick.toml")), "# other\n");
        assert_ne!(s.remote_head(), s.head(s.f.dir()));

        // Every checkout.
        fs::write(other.join("Kick.toml"), "# again\n").unwrap();
        commit_all(&other, "again");
        git(&other, &["push", "-q", "origin", "HEAD:main"]);

        s.sync().unwrap();
        assert_eq!(read(&repo.join("Kick.toml")), "# again\n");
        assert_eq!(s.remote_head(), s.head(s.f.dir()));
    }

    fn repos_add(name: &str, url: Option<&str>) -> Action {
        Action::Repos(repos::Action::Add {
            name: name.to_owned(),
            url: url.map(str::to_owned),
        })
    }

    fn repos_remove(name: &str, force: bool) -> Action {
        Action::Repos(repos::Action::Rm {
            name: name.to_owned(),
            force,
        })
    }

    fn repos_default(name: Option<&str>, clear: bool) -> Action {
        Action::Repos(repos::Action::Default {
            name: name.map(str::to_owned),
            clear,
        })
    }

    fn error(result: crate::error::Result<()>) -> String {
        result.unwrap_err().display_chain().to_string()
    }

    #[test]
    fn repos_add_creates_new_repo() {
        let f = Fixture::new();
        let g = Git::new("git".into());

        f.run(Some(&g), repos_add("work", None)).unwrap();

        let repo = f.dir().join("repos.d/work");
        assert!(read(&repo.join("Kick.toml")).contains("priority"));
        assert!(repo.join(".git").is_dir());

        // It is loaded as a repo and listed.
        let global = crate::global::Global::new(&real(), &f.config, &f.home, false);
        assert_eq!(global.repos.len(), 1);
        f.run(Some(&g), Action::Repos(repos::Action::Ls)).unwrap();

        let e = error(f.run(Some(&g), repos_add("work", None)));
        assert!(e.contains("already exists"), "{e}");

        for name in [".hidden", "a/b", "..", ""] {
            let e = error(f.run(Some(&g), repos_add(name, None)));
            assert!(e.contains("can't name a configuration repo"), "{name}: {e}");
        }

        assert!(!f.dir().join("repos.d/a").exists());
    }

    #[test]
    fn projects_in_new_repo_are_not_outdated() {
        let is_outdated = |path: &Path| {
            let updated = crate::manifest::fix::update(&real(), path, None).unwrap();
            !updated.is_empty()
        };

        let f = Fixture::new();
        f.run(None, repos_add("work", None)).unwrap();

        let work = f.dir().join("repos.d/work/Kick.toml");
        assert!(!is_outdated(&work), "{}", read(&work));

        f.run_id(None, "work", add("a")).unwrap();
        let written = read(&work);
        assert!(!is_outdated(&work), "{written}");
        // The comments stay above, so that `priority` is not in the table of the
        // project if it is uncommented.
        assert!(
            written.ends_with("\n# priority = 0\n\nkick = \"1.0\"\n\n[repo.\"~/a\"]\nurl = \"https://example.com/a\"\n"),
            "{written}"
        );

        // Only has comments, so that there is nothing which depends on the
        // version.
        let old = f.repo("old", "# Comment.\n# priority = 0\n");
        f.run_id(None, "old", add("b")).unwrap();
        let written = read(&old);
        assert!(
            written.starts_with("# Comment.\n# priority = 0\n\nkick = \"1.0\"\n\n[repo.\"~/b\"]\n"),
            "{written}"
        );
        assert!(!is_outdated(&old), "{written}");

        // Has a setting, so it is left to `kick config fix`.
        let unversioned = f.repo("unversioned", "priority = 1\n");
        f.run_id(None, "unversioned", add("c")).unwrap();
        let written = read(&unversioned);
        assert!(written.starts_with("priority = 1\n"), "{written}");
        assert!(is_outdated(&unversioned), "{written}");
    }

    #[test]
    fn repos_add_clones_and_remove_checks_changes() {
        let f = Fixture::new();
        let g = Git::new("git".into());
        let base = f._dir.path();
        let remote = base.join("shared.git");
        let seed = base.join("seed");

        git(base, &["init", "-q", "--bare", remote.to_str().unwrap()]);
        git(base, &["init", "-q", seed.to_str().unwrap()]);
        configure(&seed);
        fs::write(seed.join("Kick.toml"), "priority = 5\n").unwrap();
        commit_all(&seed, "initial");
        git(
            &seed,
            &["push", "-q", remote.to_str().unwrap(), "HEAD:main"],
        );

        f.run(
            Some(&g),
            repos_add("shared", Some(remote.to_str().unwrap())),
        )
        .unwrap();

        let repo = f.dir().join("repos.d/shared");
        assert_eq!(read(&repo.join("Kick.toml")), "priority = 5\n");
        configure(&repo);

        // Uncommitted changes.
        fs::write(repo.join("Kick.toml"), "priority = 6\n").unwrap();
        let err = f.run(Some(&g), repos_remove("shared", false)).unwrap_err();
        let e = err.display_chain().to_string();
        assert!(e.contains("uncommitted changes"), "{e}");
        assert!(
            err.hints().iter().any(|h| h.contains("--force")),
            "{:?}",
            err.hints()
        );

        // Unpushed commits.
        commit_all(&repo, "local");
        let e = error(f.run(Some(&g), repos_remove("shared", false)));
        assert!(e.contains("1 commit which are on no remote"), "{e}");
        assert!(repo.is_dir());

        // Pushed.
        git(&repo, &["push", "-q", "origin", "HEAD:main"]);
        f.run(Some(&g), repos_default(Some("shared"), false))
            .unwrap();
        f.run(Some(&g), repos_remove("shared", false)).unwrap();
        assert!(!repo.exists());

        // The default named it, so it is cleared.
        let config_toml = f.dir().join("config.toml");
        assert!(
            !read(&config_toml).contains("default"),
            "{}",
            read(&config_toml)
        );
    }

    #[test]
    fn repos_remove_refuses_local_only_repos() {
        let f = Fixture::new();
        let g = Git::new("git".into());

        // Not a checkout of its own.
        f.repo("plain", "");
        let e = error(f.run(Some(&g), repos_remove("plain", false)));
        assert!(e.contains("not a git checkout"), "{e}");
        f.run(Some(&g), repos_remove("plain", true)).unwrap();
        assert!(!f.dir().join("repos.d/plain").exists());

        // A new repo whose commits were never pushed anywhere.
        f.run(Some(&g), repos_add("work", None)).unwrap();
        let repo = f.dir().join("repos.d/work");
        configure(&repo);
        let e = error(f.run(Some(&g), repos_remove("work", false)));
        assert!(e.contains("uncommitted changes"), "{e}");
        commit_all(&repo, "initial");
        let e = error(f.run(Some(&g), repos_remove("work", false)));
        assert!(e.contains("on no remote"), "{e}");

        let e = error(f.run(Some(&g), repos_remove(".", true)));
        assert!(e.contains("can't be removed"), "{e}");

        let e = error(f.run(Some(&g), repos_remove("missing", true)));
        assert!(e.contains("No configuration repo named `missing`"), "{e}");
    }

    #[test]
    fn repos_sets_default() {
        let f = Fixture::new();
        let config_toml = f.dir().join("config.toml");
        f.repo("work", "");
        f.repo("private", "");

        fs::write(&config_toml, "# machine-local\n").unwrap();
        f.run(None, repos_default(Some("work"), false)).unwrap();
        let has = |text: &str| read(&config_toml).contains(text);
        assert!(
            has("version = \"1.0\"\n") && has("default = \"work\"\n") && has("# machine-local")
        );

        f.run(None, repos_default(Some("."), false)).unwrap();
        assert!(has("default = \".\"\n") && !has("work") && has("# machine-local"));

        let e = error(f.run(None, repos_default(Some("missing"), false)));
        assert!(e.contains("No configuration repo named `missing`"), "{e}");

        f.run(None, repos_default(None, false)).unwrap();
        f.run(None, repos_default(None, true)).unwrap();
        assert!(!has("default") && has("# machine-local"));

        // Adding a project now goes to the repo set as the default.
        f.run(None, repos_default(Some("private"), false)).unwrap();
        f.run(None, add("~/a")).unwrap();
        assert!(read(&f.dir().join("repos.d/private/Kick.toml")).contains("~/a"));

        let e = error(f.run_id(None, "work", Action::Repos(repos::Action::Ls)));
        assert!(e.contains("--id doesn't apply"), "{e}");
    }

    #[test]
    fn root_sets_and_stores_relative_keys() {
        let f = Fixture::new();
        let config_toml = f.dir().join("config.toml");

        // Set root to `~/repo`.
        f.run(
            None,
            Action::Root {
                path: Some(PathBuf::from("~/repo")),
                clear: false,
            },
        )
        .unwrap();

        let text = read(&config_toml);
        assert!(text.contains("version = \"1.0\""), "{text}");
        assert!(text.contains("root = \"~/repo\""), "{text}");

        // Adding a project inside `~/repo` stores a relative key.
        f.run(None, add("~/repo/kick")).unwrap();
        assert!(
            read(&f.config).contains("[repo.kick]"),
            "{}",
            read(&f.config)
        );

        // Adding a project outside `~/repo` still uses `~/...`.
        f.run(None, add("~/other/app")).unwrap();
        assert!(
            read(&f.config).contains("[repo.\"~/other/app\"]"),
            "{}",
            read(&f.config)
        );

        // Clearing root removes it from `config.toml`.
        f.run(
            None,
            Action::Root {
                path: None,
                clear: true,
            },
        )
        .unwrap();
        assert!(!read(&config_toml).contains("root"));
    }

    fn migrate(name: &str, dry_run: bool, force: bool) -> Action {
        Action::Migrate {
            name: name.to_owned(),
            dry_run,
            force,
        }
    }

    /// Every path under `dir`, relative to it, with the content of files,
    /// skipping `.git`.
    fn tree(dir: &Path) -> Vec<(PathBuf, Option<String>)> {
        let mut out = Vec::new();
        let mut queue = vec![dir.to_owned()];

        while let Some(current) = queue.pop() {
            for e in fs::read_dir(&current).unwrap() {
                let path = e.unwrap().path();
                let rel = path.strip_prefix(dir).unwrap().to_owned();

                if rel.starts_with(".git") && path.is_dir() {
                    out.push((rel, None));
                } else if path.is_dir() {
                    out.push((rel, None));
                    queue.push(path);
                } else {
                    out.push((rel, Some(read(&path))));
                }
            }
        }

        out.sort();
        out
    }

    #[test]
    fn migrate_moves_checkout_into_repo() {
        let s = Synced::new();
        let top = s.f.dir();
        let g = &s.git;

        fs::write(top.join(".gitignore"), "/repos.d/\n/sets/\n").unwrap();
        fs::write(
            s.f.user_d("work.toml"),
            "[repo.\"~/b\"]\nurl = \"https://example.com/b\"\n",
        )
        .unwrap();
        commit_all(top, "user.d");
        let head = s.head(top);

        // Uncommitted and untracked changes.
        fs::write(&s.f.config, "# changed\n").unwrap();
        fs::write(top.join("notes.txt"), "untracked\n").unwrap();

        // Machine-local state.
        fs::write(top.join(".github-token"), "secret\n").unwrap();
        fs::create_dir_all(top.join("sets/tmp")).unwrap();
        fs::write(top.join("sets/good"), "a\n").unwrap();
        fs::write(top.join("changes.gz"), "").unwrap();
        fs::write(top.join("config.toml"), "# machine-local\n").unwrap();
        s.f.repo("other", "priority = 1\n");

        // A dry run changes nothing.
        let before = tree(top);
        s.f.run(Some(g), migrate("main", true, false)).unwrap();
        assert_eq!(tree(top), before);

        let e = error(s.f.run_id(Some(g), "other", migrate("main", false, false)));
        assert!(e.contains("--id doesn't apply"), "{e}");

        s.f.run(Some(g), migrate("main", false, false)).unwrap();

        let repo = top.join("repos.d/main");
        assert_eq!(read(&repo.join("Kick.toml")), "# changed\n");
        assert_eq!(read(&repo.join("notes.txt")), "untracked\n");
        assert!(repo.join("user.d/work.toml").is_file());
        assert!(repo.join(".gitignore").is_file());

        // History and the remote are kept, and the changes are still
        // uncommitted.
        assert_eq!(s.head(&repo), head);
        assert_eq!(
            output(&repo, &["remote", "get-url", "origin"]),
            output(&s.other, &["remote", "get-url", "origin"])
        );
        let status = output(&repo, &["status", "--porcelain"]);
        assert!(status.contains("M Kick.toml"), "{status}");
        assert!(status.contains("?? notes.txt"), "{status}");

        // Machine-local state stays at the top level, and nothing else does.
        let mut left = fs::read_dir(top)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect::<Vec<_>>();
        left.sort();
        assert_eq!(
            left,
            [
                ".github-token",
                "changes.gz",
                "config.toml",
                "repos.d",
                "sets"
            ]
        );
        assert_eq!(read(&top.join("sets/good")), "a\n");

        // The repo is the default, so projects are still added to it.
        let config_toml = read(&top.join("config.toml"));
        assert!(
            config_toml.contains("# machine-local") && config_toml.contains("default = \"main\""),
            "{config_toml}"
        );
        let global = crate::global::Global::new(&real(), &s.f.config, &s.f.home, false);
        assert_eq!(global.default_location().unwrap().id(), "main");
        assert_eq!(global.repos.len(), 2);

        // Migrating again finds nothing to migrate.
        let e = error(s.f.run(Some(g), migrate("main", false, false)));
        assert!(e.contains("no top-level"), "{e}");
    }

    #[test]
    fn migrate_refuses() {
        let f = Fixture::new();
        let g = Git::new("git".into());

        // Nothing to migrate.
        let e = error(f.run(Some(&g), migrate("default", false, false)));
        assert!(e.contains("no top-level"), "{e}");

        // Not a checkout.
        fs::write(&f.config, "# top\n").unwrap();
        let err = f
            .run(Some(&g), migrate("default", false, false))
            .unwrap_err();
        let e = err.display_chain().to_string();
        assert!(e.contains("not a git checkout"), "{e}");
        assert!(
            err.hints().iter().any(|h| h.contains("--force")),
            "{:?}",
            err.hints()
        );

        // The repo exists.
        f.repo("default", "");
        let e = error(f.run(Some(&g), migrate("default", false, true)));
        assert!(e.contains("already exists"), "{e}");

        let e = error(f.run(Some(&g), migrate(".hidden", false, true)));
        assert!(e.contains("can't name a configuration repo"), "{e}");

        // A default naming another repo is kept.
        fs::write(f.dir().join("repos.toml"), "default = \"default\"\n").unwrap();
        f.run(Some(&g), migrate("plain", false, true)).unwrap();
        assert_eq!(read(&f.dir().join("repos.d/plain/Kick.toml")), "# top\n");
        assert!(f.dir().join("repos.d/plain/user.d").is_dir());
        assert_eq!(read(&f.dir().join("repos.toml")), "default = \"default\"\n");
        assert!(!f.config.exists());
    }

    #[test]
    fn sync_empty_remote() {
        let f = Fixture::new();
        let g = Git::new("git".into());
        let base = f._dir.path();

        // 1. Cloned from an empty bare remote.
        let remote = base.join("empty.git");
        git(base, &["init", "-q", "--bare", remote.to_str().unwrap()]);

        let repo_a = f.dir().join("repos.d/a");
        let repo_b = f.dir().join("repos.d/b");
        fs::create_dir_all(f.dir().join("repos.d")).unwrap();

        git(
            base,
            &[
                "clone",
                "-q",
                remote.to_str().unwrap(),
                repo_a.to_str().unwrap(),
            ],
        );
        configure(&repo_a);
        git(
            base,
            &[
                "clone",
                "-q",
                remote.to_str().unwrap(),
                repo_b.to_str().unwrap(),
            ],
        );
        configure(&repo_b);

        // Both repos have unborn HEAD and empty remote; sync_checkout reports Empty.
        let outcome =
            super::sync_checkout(&fanfare::testing::Recorder::new(), &real(), &g, &repo_a).unwrap();
        assert!(matches!(outcome, super::SyncOutcome::Empty { .. }));

        // Commit Kick.toml in repo_a and sync: pushes initial commit to empty remote.
        fs::write(repo_a.join("Kick.toml"), "# a\n").unwrap();
        commit_all(&repo_a, "initial");
        f.run_id(Some(&g), "a", Action::Sync).unwrap();

        // Subsequent sync is up to date.
        let outcome =
            super::sync_checkout(&fanfare::testing::Recorder::new(), &real(), &g, &repo_a).unwrap();
        assert!(matches!(outcome, super::SyncOutcome::UpToDate { .. }));

        // repo_b still has unborn HEAD while remote now has commits: fast-forwards.
        let outcome =
            super::sync_checkout(&fanfare::testing::Recorder::new(), &real(), &g, &repo_b).unwrap();
        assert!(matches!(
            outcome,
            super::SyncOutcome::FastForwarded { behind: 1, .. }
        ));
        assert_eq!(read(&repo_b.join("Kick.toml")), "# a\n");

        // 2. Local repo initialized with `git init`, then `git remote add origin <empty>`.
        let remote_c = base.join("empty-c.git");
        git(base, &["init", "-q", "--bare", remote_c.to_str().unwrap()]);
        let kick_c = f.repo("c", "# c\n");
        let repo_c = kick_c.parent().unwrap();
        git(repo_c, &["init", "-q"]);
        configure(repo_c);
        commit_all(repo_c, "initial");
        git(
            repo_c,
            &["remote", "add", "origin", remote_c.to_str().unwrap()],
        );

        // Sync detects the empty remote, pushes, and sets up upstream tracking.
        f.run_id(Some(&g), "c", Action::Sync).unwrap();
        assert!(
            g.tracking(&Recorder::new(), repo_c)
                .unwrap()
                .unwrap()
                .upstream
                .is_some()
        );

        // Subsequent sync works normally.
        let outcome =
            super::sync_checkout(&fanfare::testing::Recorder::new(), &real(), &g, repo_c).unwrap();
        assert!(matches!(outcome, super::SyncOutcome::UpToDate { .. }));
    }

    fn transfer_action(old_id: &str, new_id: &str, path: Option<&str>) -> Action {
        Action::Transfer {
            old_id: old_id.to_owned(),
            new_id: new_id.to_owned(),
            path: path.map(str::to_owned),
            from_config: None,
            to_config: None,
        }
    }

    /// An outdated configuration with a template which is shared by two repos.
    const OUTDATED: &str = "# Defaults.\n\
        documentation = \"{{literal docs}}\"\n\
        \n\
        [repo.\"~/a\"]\n\
        lib = \"lib.md\"\n\
        [repo.\"~/b\"]\n\
        lib = \"lib.md\"\n";

    #[test]
    fn fix_updates_and_commits() {
        let f = Fixture::new();
        let g = Git::new("git".into());
        let dir = f.config.parent().unwrap();
        let lib = dir.join("lib.md");

        fs::create_dir_all(dir).unwrap();
        git(dir, &["init", "-q", "."]);
        configure(dir);
        fs::write(&f.config, OUTDATED).unwrap();
        fs::write(&lib, "{{literal body}}\n").unwrap();
        fs::write(dir.join("other.md"), "other\n").unwrap();

        f.run(Some(&g), Action::Fix { dry_run: true }).unwrap();
        assert_eq!(read(&f.config), OUTDATED);
        assert_eq!(read(&lib), "{{literal body}}\n");

        f.run(Some(&g), Action::Fix { dry_run: false }).unwrap();
        let fixed = OUTDATED.replace("{{literal docs}}", "{{docs}}");
        let fixed = format!("kick = \"1.0\"\n\n{fixed}");
        assert_eq!(read(&f.config), fixed);
        assert_eq!(read(&lib), "{{body}}\n");

        // Only what was changed is committed.
        assert_eq!(output(dir, &["log", "--format=%s"]), "kick config fix");
        assert_eq!(output(dir, &["status", "--porcelain"]), "?? other.md");

        // There is nothing left to do.
        f.run(Some(&g), Action::Fix { dry_run: false }).unwrap();
        assert_eq!(read(&f.config), fixed);
    }

    /// Two outdated files which refer to the same template.
    #[test]
    fn fix_converts_shared_templates_once() {
        let f = Fixture::new();
        let source = "lib = \"../../lib.md\"\n";
        let a = f.repo("a", source);
        let b = f.repo("b", source);
        let lib = f.dir().join("lib.md");
        fs::write(&lib, "{{#if body}}{{body}}{{/if}}\n").unwrap();

        f.run(None, Action::Fix { dry_run: false }).unwrap();

        let fixed = format!("kick = \"1.0\"\n{source}");
        assert_eq!(read(&a), fixed);
        assert_eq!(read(&b), fixed);
        assert_eq!(read(&lib), "{% if body %}{{body}}{% endif +%}\n");
    }

    /// The project is found from the current directory, and is not committed.
    #[test]
    fn fix_updates_the_project() {
        let f = Fixture::new();
        let g = Git::new("git".into());
        let project = f.home.join("a");
        let current_dir = project.join("src");
        let kick = project.join("Kick.toml");

        fs::create_dir_all(&current_dir).unwrap();
        git(&project, &["init", "-q", "."]);
        fs::write(&kick, "license = \"MIT\"\n").unwrap();

        let cx = Cx {
            fs: &real(),
            config: &f.config,
            home: &f.home,
            current_dir: &current_dir,
            git: Some(&g),
        };

        let opts = Opts {
            id: None,
            action: Action::Fix { dry_run: false },
        };

        entry(&Recorder::new(), &cx, &opts).unwrap();
        assert_eq!(read(&kick), "kick = \"1.0\"\nlicense = \"MIT\"\n");
        assert_eq!(output(&project, &["status", "--porcelain"]), "?? Kick.toml");
    }

    #[test]
    fn fix_dry_run_prints_a_diff() {
        let f = Fixture::new();
        let project = f.home.join("a");
        let kick = project.join("Kick.toml");

        fs::create_dir_all(&project).unwrap();
        fs::write(&kick, "license = \"MIT\"\n").unwrap();

        let cx = Cx {
            fs: &real(),
            config: &f.config,
            home: &f.home,
            current_dir: &project,
            git: None,
        };

        let opts = Opts {
            id: None,
            action: Action::Fix { dry_run: true },
        };

        let (result, shown) = crate::terminal::capture(0, |scope| entry(scope, &cx, &opts));
        result.unwrap();

        let diff = shown.diff();
        assert_eq!(diff.path(), "~/a/Kick.toml");
        assert_eq!(diff.old_text(), Some("license = \"MIT\"\n"));
        assert_eq!(diff.new_text(), Some("kick = \"1.0\"\nlicense = \"MIT\"\n"));
        assert_eq!(read(&kick), "license = \"MIT\"\n");
    }

    #[test]
    fn fix_leaves_files_which_cannot_be_converted() {
        let f = Fixture::new();
        let dir = f.config.parent().unwrap();

        fs::create_dir_all(dir).unwrap();
        fs::write(&f.config, OUTDATED).unwrap();
        fs::write(dir.join("lib.md"), "{{> partial}}\n").unwrap();

        let e = error(f.run(None, Action::Fix { dry_run: false }));
        assert!(
            e.contains("1 configuration file could not be updated"),
            "{e}"
        );
        assert_eq!(read(&f.config), OUTDATED);
    }

    /// Settings with templates mean something else in another version.
    #[test]
    fn transfer_needs_the_same_version_for_templates() {
        let f = Fixture::new();
        let repos = f.config.parent().unwrap().join("repos.d");
        let a = repos.join("a/Kick.toml");
        let b = repos.join("b/Kick.toml");

        for path in [&a, &b] {
            fs::create_dir_all(path.parent().unwrap()).unwrap();
        }

        let source = "[repo.\"~/a\"]\nurl = \"https://example.com/a\"\n\
            documentation = \"{{literal docs}}\"\n\
            [repo.\"~/b\"]\nurl = \"https://example.com/b\"\n";

        fs::write(&a, source).unwrap();
        fs::write(&b, "kick = \"1.0\"\n").unwrap();

        let e = error(f.run(None, transfer_action("a", "b", Some("~/a"))));
        assert!(e.contains("kick config fix"), "{e}");
        assert_eq!(read(&a), source);

        f.run(None, transfer_action("a", "b", Some("~/b"))).unwrap();
        assert!(read(&b).contains("[repo.\"~/b\"]"));
    }

    #[test]
    fn transfer_adds_the_version_to_a_file_with_only_comments() {
        let f = Fixture::new();
        let comments = "# Comment.\n# priority = 0\n";

        let old = "[repo.\"~/a\"]\nurl = \"https://example.com/a\"\n\
            [repo.\"~/b\"]\ndocumentation = \"{{literal docs}}\"\n";
        let old = f.repo("old", old);
        f.repo(
            "new",
            "kick = \"1.0\"\n\n[repo.\"~/c\"]\ndocumentation = \"{{docs}}\"\n",
        );
        let a = f.repo("a", comments);
        let b = f.repo("b", comments);
        let c = f.repo("c", comments);

        f.run(None, transfer_action("old", "a", Some("~/a")))
            .unwrap();
        assert_eq!(
            read(&a),
            format!(
                "{comments}\nkick = \"1.0\"\n\n[repo.\"~/a\"]\nurl = \"https://example.com/a\"\n"
            )
        );

        // The template would be read with the syntax of the added version.
        let before = read(&old);
        let e = error(f.run(None, transfer_action("old", "b", Some("~/b"))));
        assert!(e.contains("kick config fix"), "{e}");
        assert_eq!(read(&old), before);
        assert_eq!(read(&b), comments);

        f.run(None, transfer_action("new", "c", Some("~/c")))
            .unwrap();
        assert_eq!(
            read(&c),
            format!(
                "{comments}\nkick = \"1.0\"\n\n[repo.\"~/c\"]\ndocumentation = \"{{{{docs}}}}\"\n"
            )
        );
    }

    #[test]
    fn transfer_moves_project_between_config_repos() {
        let f = Fixture::new();
        let g = Git::new("git".into());

        let public = f.repo(
            "public",
            concat!(
                "# Public config\n",
                "\n",
                "[repo.\"~/a\"]\n",
                "# keep this comment\n",
                "url = \"https://example.com/a\"\n",
                "branch = \"main\"\n",
                "\n",
                "[repo.\"~/a\".env]\n",
                "FOO = \"bar\"\n",
                "\n",
                "[repo.\"~/b\"]\n",
                "url = \"https://example.com/b\"\n",
            ),
        );
        let private = f.repo("private", "# Private config\npriority = 10\n");

        let pub_dir = public.parent().unwrap();
        let priv_dir = private.parent().unwrap();
        for dir in [pub_dir, priv_dir] {
            git(dir, &["init", "-q"]);
            configure(dir);
            commit_all(dir, "initial");
        }

        // `--id` is refused.
        let e = error(f.run_id(
            Some(&g),
            "public",
            transfer_action("public", "private", Some("~/a")),
        ));
        assert!(e.contains("--id doesn't apply"), "{e}");

        // Transfer `~/a` from `public` to `private`.
        f.run(Some(&g), transfer_action("public", "private", Some("~/a")))
            .unwrap();

        let pub_text = read(&public);
        let priv_text = read(&private);

        assert!(!pub_text.contains("~/a"), "{pub_text}");
        assert!(pub_text.contains("[repo.\"~/b\"]"), "{pub_text}");

        assert!(priv_text.contains("[repo.\"~/a\"]"), "{priv_text}");
        assert!(priv_text.contains("# keep this comment"), "{priv_text}");
        assert!(
            priv_text.contains("url = \"https://example.com/a\""),
            "{priv_text}"
        );
        assert!(priv_text.contains("FOO = \"bar\""), "{priv_text}");

        // Both repos got a commit.
        assert_eq!(
            output(pub_dir, &["log", "-1", "--format=%s"]),
            "kick config transfer public private ~/a"
        );
        assert_eq!(
            output(priv_dir, &["log", "-1", "--format=%s"]),
            "kick config transfer public private ~/a"
        );
        assert_eq!(output(pub_dir, &["status", "--porcelain"]), "");
        assert_eq!(output(priv_dir, &["status", "--porcelain"]), "");

        // Refuses when already registered in destination or missing in source.
        let e = error(f.run(Some(&g), transfer_action("public", "private", Some("~/a"))));
        assert!(e.contains("No project registered"), "{e}");

        let e = error(f.run(Some(&g), transfer_action("private", "private", Some("~/a"))));
        assert!(e.contains("already in"), "{e}");

        // Defaulting `[path]` to the current checkout.
        let checkout = f.home.join("a");
        fs::create_dir_all(checkout.join(".git")).unwrap();
        let cx = Cx {
            fs: &real(),
            config: &f.config,
            home: &f.home,
            current_dir: &checkout,
            git: Some(&g),
        };
        entry(
            &Recorder::new(),
            &cx,
            &Opts {
                id: None,
                action: transfer_action("private", ".", None),
            },
        )
        .unwrap();

        assert!(!read(&private).contains("~/a"));
        assert!(read(&f.config).contains("[repo.\"~/a\"]"));
    }

    #[test]
    fn parse_subcommands_and_aliases() {
        use clap::Parser;

        let ls = Opts::try_parse_from(["config", "ls"]).unwrap();
        assert!(matches!(ls.action, Action::Ls));
        let list = Opts::try_parse_from(["config", "list"]).unwrap();
        assert!(matches!(list.action, Action::Ls));

        let rm = Opts::try_parse_from(["config", "rm", "~/a"]).unwrap();
        assert!(matches!(rm.action, Action::Rm { ref path, .. } if path == "~/a"));
        let remove = Opts::try_parse_from(["config", "remove", "~/a"]).unwrap();
        assert!(matches!(remove.action, Action::Rm { ref path, .. } if path == "~/a"));

        let mv = Opts::try_parse_from(["config", "mv", "~/a", "~/b"]).unwrap();
        assert!(
            matches!(mv.action, Action::Mv { ref old, ref new, .. } if old == "~/a" && new == Path::new("~/b"))
        );
        let mv_alias = Opts::try_parse_from(["config", "move", "~/a", "~/b"]).unwrap();
        assert!(
            matches!(mv_alias.action, Action::Mv { ref old, ref new, .. } if old == "~/a" && new == Path::new("~/b"))
        );

        let repos_ls = Opts::try_parse_from(["config", "repos", "ls"]).unwrap();
        assert!(matches!(repos_ls.action, Action::Repos(repos::Action::Ls)));
        let repos_list = Opts::try_parse_from(["config", "repos", "list"]).unwrap();
        assert!(matches!(
            repos_list.action,
            Action::Repos(repos::Action::Ls)
        ));

        let repos_rm = Opts::try_parse_from(["config", "repos", "rm", "work"]).unwrap();
        assert!(matches!(
            repos_rm.action,
            Action::Repos(repos::Action::Rm { ref name, force: false }) if name == "work"
        ));
        let repos_remove = Opts::try_parse_from(["config", "repos", "remove", "work"]).unwrap();
        assert!(matches!(
            repos_remove.action,
            Action::Repos(repos::Action::Rm { ref name, force: false }) if name == "work"
        ));
    }
}
