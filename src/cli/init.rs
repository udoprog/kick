//! The `kick init` command, which sets up the user configuration directory by
//! cloning a git repository holding kick configuration into it, or a
//! configuration repo under `repos.d/<name>/` in it with `--id <name>`.

#![allow(clippy::disallowed_methods, reason = "git clones into the directory")]

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use crate::error::{Context, Error, Message, Result};
use chrono::Local;
use clap::Parser;
use fanfare::Scope;

use crate::KICK_TOML;
use crate::global::{self, REPOS_D, TOP_LEVEL_ID};
use crate::system::Git;
use crate::tilde::Tilde;

#[derive(Debug, Parser)]
pub(crate) struct Opts {
    /// The url of a git repository holding kick configuration, such as a
    /// global `Kick.toml` and a `user.d/` directory.
    url: String,
    /// Clone into the configuration repo `repos.d/<NAME>/` of the user
    /// configuration directory instead of the directory itself. `.` names
    /// the directory itself.
    #[arg(long, value_name = "NAME")]
    id: Option<String>,
    /// Move an existing, non-empty configuration directory aside to
    /// `<dir>.bak-<timestamp>` before cloning. Nothing is deleted.
    #[arg(long)]
    force: bool,
}

/// What the `init` command needs to run.
pub(crate) struct Cx<'a> {
    /// The user configuration directory to clone into.
    pub(crate) dir: &'a Path,
    /// Git, used to clone the repository.
    pub(crate) git: Option<&'a Git>,
}

pub(crate) fn entry(scope: &Scope, cx: &Cx<'_>, opts: &Opts) -> Result<()> {
    let repo_dir;

    let dir = match opts.id.as_deref() {
        None | Some(TOP_LEVEL_ID) => cx.dir,
        Some(name) => {
            global::check_repo_name(name)?;
            repo_dir = cx.dir.join(REPOS_D).join(name);
            &repo_dir
        }
    };

    let git = cx.git.context(Message::InitMissingGit)?;

    let mut backup = None;

    if !is_missing_or_empty(dir)? {
        if !opts.force {
            return Err(Message::InitDirNotEmpty(dir.to_owned()).into());
        }

        let path = backup_path(dir, dir != cx.dir)?;

        fs::rename(dir, &path).with_context(|| Message::MovingAside {
            from: dir.to_owned(),
            to: path.clone(),
        })?;

        println!("Moved {} aside to {}", dir.tilde(), path.tilde());
        backup = Some(path);
    }

    let Some(parent) = dir.parent() else {
        return Err(Message::NoParentDir(dir.to_owned()).into());
    };

    fs::create_dir_all(parent).with_context(|| Message::CreatingDir(parent.to_owned()))?;

    if let Err(error) = git.clone_into(scope, parent, &opts.url, dir) {
        let error = Error::with_source(
            Message::CloningInto {
                url: opts.url.clone(),
                dir: dir.to_owned(),
            },
            error,
        );

        if let Some(backup) = &backup
            && is_missing_or_empty(dir)?
        {
            if dir.exists() {
                fs::remove_dir(dir).with_context(|| Message::RemovingFile(dir.to_owned()))?;
            }

            fs::rename(backup, dir).with_context(|| Message::MovingBack {
                from: backup.clone(),
                to: dir.to_owned(),
            })?;

            println!("Moved {} back to {}", backup.tilde(), dir.tilde());
        }

        return Err(error);
    }

    println!("Cloned {} into {}", opts.url, dir.tilde());

    if !dir.join(KICK_TOML).is_file() {
        tracing::warn!(
            "{} has no {KICK_TOML} at its root, so it declares no global configuration",
            dir.tilde()
        );
    }

    if dir != cx.dir && git.is_work_tree(scope, cx.dir)? && !git.is_ignored(scope, cx.dir, dir)? {
        println!(
            "Note: {} is a git checkout which doesn't ignore {}, add `/{REPOS_D}/` to its .gitignore so it stays clean",
            cx.dir.tilde(),
            dir.tilde()
        );
    }

    println!("Run `kick config sync` to bring it up to date with its upstream later");
    Ok(())
}

/// Test if `dir` is missing or an empty directory.
fn is_missing_or_empty(dir: &Path) -> Result<bool> {
    match fs::read_dir(dir) {
        Ok(mut entries) => Ok(entries.next().is_none()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotADirectory => Ok(false),
        Err(e) => Err(e).with_context(|| Message::ReadingFile(dir.to_owned())),
    }
}

/// Pick a path which doesn't exist to move `dir` aside to, hidden if
/// `hidden` so that a configuration repo moved aside is not loaded.
fn backup_path(dir: &Path, hidden: bool) -> Result<PathBuf> {
    let Some(name) = dir.file_name() else {
        return Err(Message::NoFileName(dir.to_owned()).into());
    };

    let stamp = Local::now().format("%Y%m%d%H%M%S");
    let dot = if hidden { "." } else { "" };
    let base = format!("{dot}{}.bak-{stamp}", name.to_string_lossy());

    for n in 0..100u32 {
        let name = if n == 0 {
            base.clone()
        } else {
            format!("{base}-{n}")
        };

        let candidate = dir.with_file_name(name);

        if candidate.symlink_metadata().is_err() {
            return Ok(candidate);
        }
    }

    Err(Message::NoFreeBackupPath(dir.to_owned()).into())
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::{Path, PathBuf};

    use super::{Cx, Opts, entry};
    use crate::system::Git;
    use crate::worktree::tests::git;

    struct Fixture {
        dir: tempfile::TempDir,
        remote: PathBuf,
        git: Git,
    }

    impl Fixture {
        /// A bare remote whose single commit holds `files`.
        fn new(files: &[(&str, &str)]) -> Self {
            let dir = tempfile::tempdir().unwrap();
            let base = dir.path();
            let remote = base.join("remote.git");
            let seed = base.join("seed");

            git(base, &["init", "-q", "--bare", remote.to_str().unwrap()]);
            git(base, &["init", "-q", seed.to_str().unwrap()]);

            for (name, content) in files {
                fs::write(seed.join(name), content).unwrap();
            }

            git(&seed, &["add", "--all"]);
            git(&seed, &["commit", "-q", "-m", "initial"]);
            git(&seed, &["push", "-q", remote.to_str().unwrap(), "main"]);

            Self {
                dir,
                remote,
                git: Git::new("git".into()),
            }
        }

        fn config(&self) -> PathBuf {
            self.dir.path().join("config/kick")
        }

        fn run(&self, force: bool) -> crate::error::Result<()> {
            self.run_id(None, force)
        }

        fn run_id(&self, id: Option<&str>, force: bool) -> crate::error::Result<()> {
            let config = self.config();

            let cx = Cx {
                dir: &config,
                git: Some(&self.git),
            };

            let opts = Opts {
                url: self.remote.to_str().unwrap().to_owned(),
                id: id.map(str::to_owned),
                force,
            };

            entry(&fanfare::testing::Recorder::new(), &cx, &opts)
        }

        fn backups(&self) -> Vec<PathBuf> {
            let mut backups = fs::read_dir(self.dir.path().join("config"))
                .unwrap()
                .map(|e| e.unwrap().path())
                .filter(|p| {
                    p.file_name()
                        .unwrap()
                        .to_string_lossy()
                        .starts_with("kick.bak-")
                })
                .collect::<Vec<_>>();
            backups.sort();
            backups
        }
    }

    fn read(path: &Path) -> String {
        fs::read_to_string(path).unwrap()
    }

    const KICK: &str = "[repo.\"~/a\"]\nurl = \"https://example.com/a\"\n";

    #[test]
    fn clones_into_missing_directory() {
        let f = Fixture::new(&[("Kick.toml", KICK)]);
        f.run(false).unwrap();
        assert_eq!(read(&f.config().join("Kick.toml")), KICK);
        assert!(f.config().join(".git").is_dir());
        assert!(f.backups().is_empty());
    }

    #[test]
    fn clones_into_empty_directory() {
        let f = Fixture::new(&[("Kick.toml", KICK)]);
        fs::create_dir_all(f.config()).unwrap();
        f.run(false).unwrap();
        assert_eq!(read(&f.config().join("Kick.toml")), KICK);
        assert!(f.backups().is_empty());
    }

    #[test]
    fn refuses_non_empty_directory() {
        let f = Fixture::new(&[("Kick.toml", KICK)]);
        fs::create_dir_all(f.config()).unwrap();
        fs::write(f.config().join("Kick.toml"), "old\n").unwrap();

        let error = f.run(false).unwrap_err();
        let message = error.to_string();
        let hints = error.hints().join("\n");
        assert!(message.contains("already exists"), "{message}");
        assert!(hints.contains("--force"), "{message} (hints: {hints})");
        assert_eq!(read(&f.config().join("Kick.toml")), "old\n");
        assert!(f.backups().is_empty());
    }

    #[test]
    fn force_moves_existing_directory_aside() {
        let f = Fixture::new(&[("Kick.toml", KICK)]);
        fs::create_dir_all(f.config()).unwrap();
        fs::write(f.config().join("Kick.toml"), "old\n").unwrap();

        f.run(true).unwrap();
        assert_eq!(read(&f.config().join("Kick.toml")), KICK);

        let backups = f.backups();
        assert_eq!(backups.len(), 1, "{backups:?}");
        assert_eq!(read(&backups[0].join("Kick.toml")), "old\n");

        // A second forced init in the same second picks another backup path.
        f.run(true).unwrap();
        assert_eq!(f.backups().len(), 2);
    }

    #[test]
    fn keeps_clone_without_kick_toml() {
        let f = Fixture::new(&[("README.md", "hello\n")]);
        f.run(false).unwrap();
        assert_eq!(read(&f.config().join("README.md")), "hello\n");
        assert!(!f.config().join("Kick.toml").exists());
    }

    #[test]
    fn failed_clone_leaves_nothing() {
        let f = Fixture::new(&[("Kick.toml", KICK)]);
        fs::remove_dir_all(&f.remote).unwrap();
        assert!(f.run(false).is_err());
        assert!(!f.config().exists());
    }

    #[test]
    fn failed_forced_clone_restores_directory() {
        let f = Fixture::new(&[("Kick.toml", KICK)]);
        fs::create_dir_all(f.config()).unwrap();
        fs::write(f.config().join("Kick.toml"), "# old\n").unwrap();
        fs::remove_dir_all(&f.remote).unwrap();

        assert!(f.run(true).is_err());
        assert_eq!(read(&f.config().join("Kick.toml")), "# old\n");
        assert!(f.backups().is_empty());
    }

    #[test]
    fn clones_into_config_repo() {
        let f = Fixture::new(&[("Kick.toml", KICK)]);
        fs::create_dir_all(f.config()).unwrap();
        fs::write(f.config().join("Kick.toml"), "old\n").unwrap();

        // The top-level directory is not empty, but the repo is cloned next
        // to what it holds.
        f.run_id(Some("work"), false).unwrap();
        let repo = f.config().join("repos.d/work");
        assert_eq!(read(&repo.join("Kick.toml")), KICK);
        assert!(repo.join(".git").is_dir());
        assert_eq!(read(&f.config().join("Kick.toml")), "old\n");

        let error = f.run_id(Some("work"), false).unwrap_err().to_string();
        assert!(error.contains("already exists"), "{error}");

        // Moved aside to a hidden directory, which is not loaded as a repo.
        fs::write(repo.join("Kick.toml"), "changed\n").unwrap();
        f.run_id(Some("work"), true).unwrap();
        assert_eq!(read(&repo.join("Kick.toml")), KICK);

        let hidden = fs::read_dir(f.config().join("repos.d"))
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|name| name.starts_with(".work.bak-"))
            .collect::<Vec<_>>();
        assert_eq!(hidden.len(), 1, "{hidden:?}");

        // `.` is the top-level directory itself.
        let error = f.run_id(Some("."), false).unwrap_err().to_string();
        assert!(error.contains("already exists"), "{error}");

        for name in ["../x", ".x", "a/b"] {
            let error = f.run_id(Some(name), false).unwrap_err().to_string();
            assert!(error.contains("can't name a configuration repo"), "{error}");
        }
    }
}
