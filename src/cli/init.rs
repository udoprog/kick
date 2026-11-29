//! The `kick init` command, which sets up the user configuration directory by
//! cloning a git repository holding kick configuration into it.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use chrono::Local;
use clap::Parser;

use crate::KICK_TOML;
use crate::system::Git;
use crate::tilde::Tilde;

#[derive(Debug, Parser)]
pub(crate) struct Opts {
    /// The url of a git repository holding kick configuration, such as a
    /// global `Kick.toml` and a `user.d/` directory.
    url: String,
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

pub(crate) fn entry(cx: &Cx<'_>, opts: &Opts) -> Result<()> {
    let dir = cx.dir;

    let git = cx
        .git
        .context("Git is not available, it is needed to clone the configuration")?;

    let mut backup = None;

    if !is_missing_or_empty(dir)? {
        if !opts.force {
            bail!(
                "{} already exists and is not empty, pass --force to move it aside and clone into it anyway",
                dir.tilde()
            );
        }

        let path = backup_path(dir)?;

        fs::rename(dir, &path)
            .with_context(|| format!("Moving {} aside to {}", dir.tilde(), path.tilde()))?;

        println!("Moved {} aside to {}", dir.tilde(), path.tilde());
        backup = Some(path);
    }

    let Some(parent) = dir.parent() else {
        bail!("{} has no parent directory", dir.tilde());
    };

    fs::create_dir_all(parent).with_context(|| format!("Creating {}", parent.tilde()))?;

    if let Err(error) = git.clone_into(parent, &opts.url, dir) {
        let error = error.context(format!("Cloning {} into {}", opts.url, dir.tilde()));

        if let Some(backup) = &backup
            && is_missing_or_empty(dir)?
        {
            if dir.exists() {
                fs::remove_dir(dir).with_context(|| format!("Removing {}", dir.tilde()))?;
            }

            fs::rename(backup, dir)
                .with_context(|| format!("Moving {} back to {}", backup.tilde(), dir.tilde()))?;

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

    println!("Run `kick config sync` to bring it up to date with its upstream later");
    Ok(())
}

/// Test if `dir` is missing or an empty directory.
fn is_missing_or_empty(dir: &Path) -> Result<bool> {
    match fs::read_dir(dir) {
        Ok(mut entries) => Ok(entries.next().is_none()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotADirectory => Ok(false),
        Err(e) => Err(e).with_context(|| format!("Reading {}", dir.tilde())),
    }
}

/// Pick a path which doesn't exist to move `dir` aside to.
fn backup_path(dir: &Path) -> Result<PathBuf> {
    let Some(name) = dir.file_name() else {
        bail!("{} has no file name", dir.tilde());
    };

    let stamp = Local::now().format("%Y%m%d%H%M%S");
    let base = format!("{}.bak-{stamp}", name.to_string_lossy());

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

    bail!(
        "Could not find a free path to move {} aside to",
        dir.tilde()
    );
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

        fn run(&self, force: bool) -> anyhow::Result<()> {
            let config = self.config();

            let cx = Cx {
                dir: &config,
                git: Some(&self.git),
            };

            let opts = Opts {
                url: self.remote.to_str().unwrap().to_owned(),
                force,
            };

            entry(&cx, &opts)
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

        let error = f.run(false).unwrap_err().to_string();
        assert!(error.contains("already exists"), "{error}");
        assert!(error.contains("--force"), "{error}");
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
}
