#![cfg_attr(not(test), deny(clippy::disallowed_methods, clippy::disallowed_types))]

use std::fmt;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::process::{ExitCode, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use fanfare::Scope;
use relative_path::{RelativePath, RelativePathBuf};
use terrarium::Filesystem;

use super::system::{Git, System};
use crate::cargo::{self, Package, RustVersion};
use crate::changes::{self, Change, ChangeWrapper, Warning};
use crate::config::{Config, Distribution, Os};
use crate::env::{Env, SecretString};
use crate::error::{Context, Message, Result};
use crate::manifest::Table;
use crate::model::{RenderRustVersions, Repo, RepoParams, RepoRef, State};
use crate::overlay::Overlay;
use crate::process::Command;
use crate::rstr::Secrets;
use crate::tilde::Tilde;
use crate::workspace::Crates;
use crate::{global, octokit, system};

/// Paths being used.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Paths<'a> {
    pub(super) root: &'a Path,
    pub(crate) current: Option<&'a RelativePath>,
    pub(crate) config: Option<&'a Path>,
    pub(crate) cache: Option<&'a Path>,
    /// Redirect paths under a repo to a git worktree of it.
    pub(crate) redirect: Option<Redirect<'a>>,
    /// The home directory of the user, abbreviated to `~` when displaying
    /// paths outside of the current directory.
    pub(crate) home: Option<&'a Path>,
}

/// A registered repo whose working directory is a git worktree of it located
/// elsewhere. Both paths are relative to the root.
///
/// The repo may be the root itself (an empty path or `.`), as for a
/// standalone repo whose `Kick.toml` is at its checkout root.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Redirect<'a> {
    pub(crate) repo: &'a RelativePath,
    pub(crate) worktree: &'a RelativePath,
}

impl Redirect<'_> {
    /// Rewrite a path under the repo into the same path under the worktree.
    ///
    /// Returns `None` if the path is not under the repo, or already under the
    /// worktree.
    pub(crate) fn rewrite(self, path: &RelativePath) -> Option<RelativePathBuf> {
        // Normalize so that paths like `./Kick.toml` are matched against a
        // repo at the root, while paths escaping the root never are.
        let path = path.normalize();
        let repo = self.repo.normalize();

        if path.starts_with("..") || path.starts_with(self.worktree.normalize()) {
            return None;
        }

        let rest = path.strip_prefix(&repo).ok()?;

        if rest.as_str().is_empty() {
            return Some(self.worktree.to_owned());
        }

        Some(self.worktree.join(rest))
    }
}

impl Paths<'_> {
    /// Access the project root path.
    #[inline]
    pub(crate) fn root(&self) -> &Path {
        self.root
    }

    /// Get a repo path that is used as the base to other paths.
    pub(crate) fn to_path(self, path: impl AsRef<RelativePath>) -> PathBuf {
        let path = path.as_ref();
        let rewritten = self.redirect.and_then(|r| r.rewrite(path));
        let path = rewritten.as_deref().unwrap_or(path);

        if self.root.components().eq([Component::CurDir]) {
            // NB: An empty path refers to the root itself, which must not be
            // returned as an empty path since it is not a valid directory to
            // run commands in.
            if path.components().next().is_none() {
                return PathBuf::from_iter([Component::CurDir]);
            }

            return PathBuf::from(path.as_str());
        }

        if let Some(current_path) = self.current {
            let output = current_path.relative(path);

            if output.components().next().is_none() {
                return PathBuf::from_iter([Component::CurDir]);
            }

            return PathBuf::from(output.as_str());
        }

        path.to_path(self.root)
    }

    /// Display a root-relative path relative to the current directory.
    ///
    /// From the root the path is shown as written. When the current directory
    /// is outside of the root the path is joined onto the root and
    /// normalized, with the home directory abbreviated to `~`.
    pub(crate) fn display(self, path: impl AsRef<RelativePath>) -> DisplayPath {
        let path = path.as_ref();
        let rewritten = self.redirect.and_then(|r| r.rewrite(path));
        let path = rewritten.as_deref().unwrap_or(path);

        let Some(current) = self.current else {
            let path = global::normalize(&path.to_path(self.root));

            if let Some(home) = self.home {
                return DisplayPath(PathBuf::from(global::display(
                    &global::normalize(home),
                    &path,
                )));
            }

            return DisplayPath(path);
        };

        if current.components().next().is_none() {
            return DisplayPath(PathBuf::from(path.as_str()));
        }

        let output = current.relative(path);

        if output.components().next().is_none() {
            return DisplayPath(PathBuf::from_iter([Component::CurDir]));
        }

        DisplayPath(PathBuf::from(output.as_str()))
    }

    /// Read the given path to a string.
    ///
    /// Returns `None` if the given path does not exist.
    pub(crate) fn read_to_string<P>(self, fs: &Filesystem, path: P) -> Result<Option<String>>
    where
        P: AsRef<RelativePath>,
    {
        let path = self.to_path(path);

        match fs.read_to_string(&path) {
            Ok(input) => Ok(Some(input)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e).with_context(|| Message::ReadingFile(path)),
        }
    }
}

/// A path for display, see [`Paths::display`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DisplayPath(PathBuf);

impl fmt::Display for DisplayPath {
    #[inline]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.display().fmt(f)
    }
}

pub(crate) struct Ctxt<'a> {
    pub(crate) fs: &'a Filesystem,
    pub(crate) term: Arc<AtomicBool>,
    pub(crate) system: &'a System,
    pub(crate) git_credentials: &'a Option<system::git::Credentials>,
    pub(crate) os: Os,
    pub(crate) dist: Distribution,
    pub(crate) paths: Paths<'a>,
    pub(crate) config: &'a Config<'a>,
    pub(crate) repos: &'a [Repo],
    pub(crate) rustc_version: Option<RustVersion>,
    pub(crate) warnings: Mutex<Vec<Warning>>,
    pub(crate) changes: Mutex<Vec<ChangeWrapper>>,
    pub(crate) env: &'a Env,
    /// Pending file writes of staged changes.
    pub(crate) overlay: Overlay,
}

impl<'a> Ctxt<'a> {
    /// Check if context is terminated or not.
    pub(crate) fn is_terminated(&self) -> bool {
        self.term.load(Ordering::Relaxed)
    }

    /// A context which sees what is staged in this one, but keeps what is
    /// staged in it to itself until it is merged.
    pub(crate) fn fork(&self) -> Self {
        Self {
            fs: self.fs,
            term: self.term.clone(),
            system: self.system,
            git_credentials: self.git_credentials,
            os: self.os.clone(),
            dist: self.dist,
            paths: self.paths,
            config: self.config,
            repos: self.repos,
            rustc_version: self.rustc_version,
            warnings: Mutex::default(),
            changes: Mutex::default(),
            env: self.env,
            overlay: self.overlay.fork(),
        }
    }

    /// Add the warnings of a fork, but nothing it staged, returning how many
    /// changes that was.
    pub(crate) fn discard(&self, fork: Self) -> usize {
        self.warnings().append(&mut fork.warnings());
        fork.changes().len()
    }

    /// Add the warnings of a fork and what it staged.
    ///
    /// Fails without adding any change if one writes a file which was written
    /// here since the fork first used it.
    pub(crate) fn merge(&self, fork: Self) -> Result<()> {
        self.warnings().append(&mut fork.warnings());
        let staged = std::mem::take(&mut *fork.changes_mut());

        let mut changes = self.changes_mut();

        if let Err(files) = self.overlay.merge(fork.overlay, changes.len()) {
            let files = files
                .iter()
                .map(|path| path.tilde().to_string())
                .collect::<Vec<_>>()
                .join(", ");

            return Err(Message::ChangedByAnotherRepo { files }.into());
        }

        changes.extend(staged);
        Ok(())
    }

    /// Get known github authentication.
    pub(crate) fn github_auth(&self) -> Option<SecretString> {
        if let Some(credentials) = &self.git_credentials {
            return Some(credentials.get());
        }

        if let Some(token) = self.env.github_tokens.first() {
            return Some(token.secret.clone());
        }

        None
    }

    /// Get every secret which is known, and not only the one which is used.
    pub(crate) fn secrets(&self) -> Secrets {
        secrets(self.env, self.git_credentials.as_ref())
    }

    /// Grab an octokit client optionally configured with a token.
    pub(crate) fn octokit(&self) -> Result<octokit::Client> {
        let auth = match (&self.git_credentials, self.env.github_tokens.first()) {
            (Some(auth_manager), _) => octokit::Auth::Basic(auth_manager.get()),
            (_, Some(token)) => octokit::Auth::Bearer(token.secret.clone()),
            _ => octokit::Auth::None,
        };

        octokit::Client::new(auth)
    }

    /// Convert a context into an outcome.
    pub(crate) fn outcome(&self) -> ExitCode {
        for repo in self.repos() {
            if matches!(repo.state(), State::Error) {
                return ExitCode::FAILURE;
            }
        }

        ExitCode::SUCCESS
    }

    /// Get a repo path that is used as the base to other paths.
    pub(crate) fn to_path(&self, path: impl AsRef<RelativePath>) -> PathBuf {
        self.paths.to_path(path)
    }

    /// Display a root-relative path relative to the current directory.
    pub(crate) fn display(&self, path: impl AsRef<RelativePath>) -> DisplayPath {
        self.paths.display(path)
    }

    /// Get parameters for the given package with the variables of the repo, for
    /// templates which are about the repo as a whole.
    pub(crate) fn repo_params<'m>(
        &'m self,
        crates: &'m Crates,
        package: Package<'m>,
        repo: &'m RepoRef,
    ) -> Result<RepoParams<'m>> {
        self.params(crates, package, repo, self.config.variables(repo))
    }

    /// Get parameters for the given package with its own variables.
    pub(crate) fn crate_params<'m>(
        &'m self,
        crates: &'m Crates,
        package: Package<'m>,
        repo: &'m RepoRef,
    ) -> Result<RepoParams<'m>> {
        let variables = self.config.crate_variables(repo, package.name()?);
        self.params(crates, package, repo, variables)
    }

    /// Get parameters for the given package with the given variables.
    pub(crate) fn params<'m>(
        &'m self,
        crates: &'m Crates,
        package: Package<'m>,
        repo: &'m RepoRef,
        variables: Table,
    ) -> Result<RepoParams<'m>> {
        let package_params = package.package_params(crates, repo)?;
        let random = repo.random();

        Ok(RepoParams {
            package_params,
            rust_versions: RenderRustVersions {
                rustc: self.rustc_version,
                edition_2018: cargo::rust_version::EDITION_2018,
                edition_2021: cargo::rust_version::EDITION_2021,
            },
            random,
            variables,
        })
    }

    /// Iterate over non-disabled modules.
    pub(crate) fn repos(&self) -> Repos<'a> {
        Repos {
            repos: self.repos,
            index: 0,
        }
    }

    /// Require a working git command.
    pub(crate) fn require_git(&self) -> Result<&Git> {
        self.system.git.first().context(Message::NoWorkingGit)
    }

    /// Push a change.
    pub(crate) fn warning(&self, warning: Warning) {
        self.warnings
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(warning);
    }

    /// Stage a change, adding the files it writes to the overlay.
    pub(crate) fn change(&self, change: Change) -> Result<()> {
        self.stage(ChangeWrapper {
            change,
            written: false,
        })
    }

    /// Stage a change, adding the files it writes to the overlay unless it
    /// has been written.
    pub(crate) fn stage(&self, change: ChangeWrapper) -> Result<()> {
        let writes = if change.written {
            Vec::new()
        } else {
            changes::stage(self, &change.change)?
        };

        let mut changes = self.changes.lock().unwrap_or_else(|e| e.into_inner());
        let index = changes.len();

        for (path, content) in writes {
            self.overlay.write(&path, content, index)?;
        }

        changes.push(change);
        Ok(())
    }

    /// Read a file relative to the root through the overlay.
    ///
    /// Returns `None` if the given path does not exist.
    pub(crate) fn read_to_string(&self, path: impl AsRef<RelativePath>) -> Result<Option<String>> {
        self.read_path_to_string(&self.to_path(path))
    }

    /// Read a file through the overlay.
    ///
    /// Returns `None` if the given path does not exist.
    pub(crate) fn read_path_to_string(&self, path: &Path) -> Result<Option<String>> {
        self.overlay
            .read_to_string(path)
            .with_context(|| Message::ReadingFile(path.to_owned()))
    }

    /// Read a file through the overlay, `None` if it does not exist.
    pub(crate) fn read_path(&self, path: &Path) -> Result<Option<Vec<u8>>> {
        self.overlay
            .read(path)
            .with_context(|| Message::ReadingFile(path.to_owned()))
    }

    /// Test if the given path is a file as seen through the overlay.
    pub(crate) fn is_file(&self, path: &Path) -> bool {
        self.overlay.is_file(path)
    }

    /// Get a list of warnings.
    pub(crate) fn warnings(&self) -> MutexGuard<'_, Vec<Warning>> {
        self.warnings.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Get a list of proposed changes.
    pub(crate) fn changes(&self) -> MutexGuard<'_, Vec<ChangeWrapper>> {
        self.changes.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Get a mutable list of proposed changes.
    pub(crate) fn changes_mut(&self) -> MutexGuard<'_, Vec<ChangeWrapper>> {
        self.changes.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Check if there's changes to save.
    pub(crate) fn can_save(&self) -> bool {
        self.changes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .any(|c| !c.written)
    }
}

/// Get every secret in the environment and the git credentials.
pub(crate) fn secrets(env: &Env, git_credentials: Option<&system::git::Credentials>) -> Secrets {
    let mut secrets = Secrets::default();

    for token in &env.github_tokens {
        secrets.insert(token.secret.as_secret());
    }

    if let Some(credentials) = git_credentials {
        secrets.insert(credentials.get().as_secret());
        secrets.insert(credentials.password().unwrap_or_default());
    }

    secrets
}

/// Minor version from rustc.
pub(crate) fn rustc_version(scope: &Scope) -> Option<RustVersion> {
    let output = Command::new("rustc")
        .arg("--version")
        .lookup()
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output(scope)
        .ok()?;

    let output = String::from_utf8(output.stdout).ok()?;
    let output = output.trim();
    tracing::trace!("rustc --version: {output}");
    let version = output.split(' ').nth(1)?;
    RustVersion::parse(version)
}

/// Iterator over repositories.
pub(crate) struct Repos<'a> {
    repos: &'a [Repo],
    index: usize,
}

impl<'a> Iterator for Repos<'a> {
    type Item = &'a Repo;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            let repo = self.repos.get(self.index)?;
            self.index = self.index.saturating_add(1);

            if repo.is_disabled() {
                continue;
            }

            return Some(repo);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use relative_path::RelativePath;

    use super::{Paths, Redirect};

    fn redirect() -> Redirect<'static> {
        Redirect {
            repo: RelativePath::new("repos/track"),
            worktree: RelativePath::new("repos/track/.claude/worktrees/wt"),
        }
    }

    fn paths(current: Option<&'static str>, redirect: Option<Redirect<'static>>) -> Paths<'static> {
        Paths {
            root: Path::new("/src"),
            current: current.map(RelativePath::new),
            config: None,
            cache: None,
            redirect,
            home: None,
        }
    }

    #[test]
    fn to_path_root_is_never_empty() {
        let p = Paths {
            root: Path::new("."),
            current: Some(RelativePath::new("")),
            config: None,
            cache: None,
            redirect: None,
            home: None,
        };

        assert_eq!(p.to_path(""), PathBuf::from("."));
        assert_eq!(p.to_path("."), PathBuf::from("."));
        assert_eq!(p.to_path("src"), PathBuf::from("src"));

        let p = paths(Some(""), None);
        assert_eq!(p.to_path(""), PathBuf::from("."));
    }

    #[test]
    fn redirect_rewrite() {
        let rewrite = |p: &str| {
            redirect()
                .rewrite(RelativePath::new(p))
                .map(|p| p.to_string())
        };

        assert_eq!(
            rewrite("repos/track").as_deref(),
            Some("repos/track/.claude/worktrees/wt")
        );
        assert_eq!(
            rewrite("repos/track/src/main.rs").as_deref(),
            Some("repos/track/.claude/worktrees/wt/src/main.rs")
        );
        // Already under the worktree.
        assert_eq!(rewrite("repos/track/.claude/worktrees/wt/src"), None);
        // Not under the repo, including a repo sharing a name prefix.
        assert_eq!(rewrite("repos/kick"), None);
        assert_eq!(rewrite("repos/tracker"), None);
        assert_eq!(rewrite(""), None);
    }

    #[test]
    fn redirect_rewrite_root_repo() {
        for repo in ["", "."] {
            let redirect = Redirect {
                repo: RelativePath::new(repo),
                worktree: RelativePath::new(".claude/worktrees/wt"),
            };

            let rewrite = |p: &str| {
                redirect
                    .rewrite(RelativePath::new(p))
                    .map(|p| p.to_string())
            };

            assert_eq!(rewrite("").as_deref(), Some(".claude/worktrees/wt"));
            assert_eq!(rewrite(".").as_deref(), Some(".claude/worktrees/wt"));
            assert_eq!(
                rewrite("Kick.toml").as_deref(),
                Some(".claude/worktrees/wt/Kick.toml")
            );
            assert_eq!(
                rewrite("./Cargo.toml").as_deref(),
                Some(".claude/worktrees/wt/Cargo.toml")
            );
            assert_eq!(rewrite(".claude/worktrees/wt/Kick.toml"), None);
            assert_eq!(rewrite("./.claude/worktrees/wt"), None);
            assert_eq!(rewrite("../elsewhere"), None);
        }

        let p = Paths {
            root: Path::new("../../.."),
            current: Some(RelativePath::new(".claude/worktrees/wt/src")),
            config: None,
            cache: None,
            redirect: Some(Redirect {
                repo: RelativePath::new(""),
                worktree: RelativePath::new(".claude/worktrees/wt"),
            }),
            home: None,
        };

        assert_eq!(p.to_path("Kick.toml"), PathBuf::from("../Kick.toml"));
        assert_eq!(p.to_path("."), PathBuf::from(".."));
    }

    #[test]
    fn display_from_root() {
        let p = paths(Some(""), None);
        assert_eq!(p.display("").to_string(), "");
        assert_eq!(p.display(".").to_string(), ".");
        assert_eq!(p.display("repos/kick").to_string(), "repos/kick");
        assert_eq!(
            p.display("repos/kick/Cargo.toml").to_string(),
            "repos/kick/Cargo.toml"
        );

        let p = Paths {
            root: Path::new("."),
            ..paths(Some(""), None)
        };
        assert_eq!(p.display("repos/kick").to_string(), "repos/kick");
    }

    #[test]
    fn display_from_nested() {
        let p = Paths {
            root: Path::new("../.."),
            ..paths(Some("repos/kick"), None)
        };
        assert_eq!(p.display("repos/kick").to_string(), ".");
        assert_eq!(p.display("repos/kick/src").to_string(), "src");
        assert_eq!(p.display("repos/other").to_string(), "../other");
        assert_eq!(p.display("").to_string(), "../..");
        assert_eq!(p.display(".").to_string(), "../..");
    }

    #[test]
    fn display_from_sibling() {
        let p = Paths {
            root: Path::new("../.."),
            ..paths(Some("repos/kick/src"), None)
        };
        assert_eq!(p.display("repos/track").to_string(), "../../track");
        assert_eq!(
            p.display("repos/track/Cargo.toml").to_string(),
            "../../track/Cargo.toml"
        );
    }

    #[test]
    fn display_outside_root() {
        let p = paths(None, None);
        let expected = |p: &str| Path::new("/src").join(p).display().to_string();
        assert_eq!(p.display("repos/kick").to_string(), expected("repos/kick"));
        assert_eq!(
            p.display("repos/kick/Cargo.toml").to_string(),
            expected("repos/kick/Cargo.toml")
        );
    }

    #[test]
    fn display_global_repos() {
        // Global repos are relative to the home directory, which is the root.
        let home = if cfg!(windows) {
            Path::new("C:\\Users\\me")
        } else {
            Path::new("/home/me")
        };

        let p = Paths {
            root: home,
            home: Some(home),
            ..paths(None, None)
        };

        assert_eq!(p.display("projects/kick").to_string(), "~/projects/kick");
        assert_eq!(p.display("").to_string(), "~");

        let outside = if cfg!(windows) {
            "C:\\tmp\\x\\hello"
        } else {
            "/tmp/x/hello"
        };

        assert_eq!(p.display("../../tmp/x/hello").to_string(), outside);
    }

    #[test]
    fn display_with_redirect() {
        let p = paths(
            Some("repos/track/.claude/worktrees/wt/src"),
            Some(redirect()),
        );
        assert_eq!(p.display("repos/track").to_string(), "..");
        assert_eq!(p.display("repos/kick").to_string(), "../../../../../kick");
    }

    #[test]
    fn to_path_with_redirect() {
        let p = paths(None, Some(redirect()));
        assert_eq!(
            p.to_path("repos/track/Cargo.toml"),
            PathBuf::from("/src/repos/track/.claude/worktrees/wt/Cargo.toml")
        );
        assert_eq!(p.to_path("repos/kick"), PathBuf::from("/src/repos/kick"));

        let p = paths(
            Some("repos/track/.claude/worktrees/wt/src"),
            Some(redirect()),
        );
        assert_eq!(p.to_path("repos/track"), PathBuf::from(".."));
        assert_eq!(p.to_path("repos/track/src"), PathBuf::from("."));
        assert_eq!(
            p.to_path("repos/kick"),
            PathBuf::from("../../../../../kick")
        );

        // Without a redirect the main checkout is used.
        let p = paths(Some("repos/track/.claude/worktrees/wt"), None);
        assert_eq!(p.to_path("repos/track"), PathBuf::from("../../.."));
    }
}
