use std::fmt;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Output, Stdio};
use std::str;

use base64::Engine;
use base64::engine::general_purpose::STANDARD_NO_PAD;
use bstr::ByteSlice;
use fanfare::Scope;
use relative_path::RelativePath;
use reqwest::Url;

use crate::env::SecretString;
use crate::error::{Context, Error, Message, Result};
use crate::process::Command;
use crate::terminal;
use crate::tilde::Tilde;

#[derive(Debug)]
pub(crate) struct Git {
    pub(crate) path: PathBuf,
}

impl Git {
    #[inline]
    pub(crate) fn new(path: PathBuf) -> Self {
        Self { path }
    }

    #[tracing::instrument(skip_all, fields(dir = ?dir.as_ref(), command = ?self.path))]
    pub(crate) fn fetch(
        &self,
        scope: &Scope,
        dir: impl AsRef<Path>,
        remote: &str,
        revspec: &str,
    ) -> Result<()> {
        self.run_checked(scope, dir.as_ref(), &["fetch", remote, revspec])?;
        Ok(())
    }

    #[tracing::instrument(skip_all, fields(dir = ?dir.as_ref(), command = ?self.path))]
    pub(crate) fn force_checkout(
        &self,
        scope: &Scope,
        dir: impl AsRef<Path>,
        rev: impl AsRef<str>,
    ) -> Result<()> {
        let status = Command::new(&self.path)
            .args(["checkout", "--force", rev.as_ref()])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .stdout(Stdio::null())
            .current_dir(dir)
            .status(scope)?;

        if !status.success() {
            return Err(Error::from(Message::CommandStatus(status)));
        }
        Ok(())
    }

    #[tracing::instrument(skip_all, fields(dir = ?dir.as_ref(), command = ?self.path))]
    pub(crate) fn merge_fast_forward(
        &self,
        scope: &Scope,
        dir: impl AsRef<Path>,
        revspec: impl AsRef<str>,
    ) -> Result<()> {
        self.run_checked(
            scope,
            dir.as_ref(),
            &["merge", "--ff-only", revspec.as_ref()],
        )?;
        Ok(())
    }

    /// Get the full ref name `HEAD` points to, or `None` if it is detached.
    #[tracing::instrument(skip_all, fields(dir = ?dir.as_ref(), command = ?self.path))]
    pub(crate) fn head_ref(&self, scope: &Scope, dir: impl AsRef<Path>) -> Result<Option<String>> {
        self.output_line(scope, dir.as_ref(), &["symbolic-ref", "--quiet", "HEAD"])
    }

    /// Test if the local `branch` exists and already contains `rev`.
    #[tracing::instrument(skip_all, fields(dir = ?dir.as_ref(), command = ?self.path))]
    pub(crate) fn branch_contains(
        &self,
        scope: &Scope,
        dir: impl AsRef<Path>,
        branch: &str,
        rev: &str,
    ) -> Result<bool> {
        let dir = dir.as_ref();
        let name = format!("refs/heads/{branch}");

        if self
            .output_line(scope, dir, &["rev-parse", "--verify", "--quiet", &name])?
            .is_none()
        {
            return Ok(false);
        }

        let args = ["merge-base", "--is-ancestor", rev, &name];
        let output = self.query(scope, dir, &args)?;

        match output.status.code() {
            Some(0) => Ok(true),
            Some(1) => Ok(false),
            _ => Err(failed(&output)).with_context(|| running(dir, &args)),
        }
    }

    /// Fast-forward the local `branch` to the one on `remote` without
    /// touching the checkout, creating it if it is missing.
    ///
    /// Git refuses if this is not a fast-forward or if the branch is checked
    /// out in any worktree.
    #[tracing::instrument(skip_all, fields(dir = ?dir.as_ref(), command = ?self.path))]
    pub(crate) fn fetch_branch(
        &self,
        scope: &Scope,
        dir: impl AsRef<Path>,
        remote: &str,
        branch: &str,
    ) -> Result<()> {
        let refspec = format!("refs/heads/{branch}:refs/heads/{branch}");
        self.run_checked(scope, dir.as_ref(), &["fetch", remote, &refspec])?;
        Ok(())
    }

    /// Make a tag.
    #[tracing::instrument(skip_all, fields(dir = ?dir.as_ref(), command = ?self.path))]
    pub(crate) fn tag(
        &self,
        scope: &Scope,
        dir: impl AsRef<Path>,
        tag: impl fmt::Display,
    ) -> Result<()> {
        self.run_checked(scope, dir.as_ref(), &["tag", &tag.to_string()])?;
        Ok(())
    }

    /// Those of `tags` which exist.
    #[tracing::instrument(skip_all, fields(dir = ?dir.as_ref(), command = ?self.path))]
    pub(crate) fn existing_tags(
        &self,
        scope: &Scope,
        dir: impl AsRef<Path>,
        tags: &[String],
    ) -> Result<Vec<String>> {
        // NB: Without any patterns, git would list every ref.
        if tags.is_empty() {
            return Ok(Vec::new());
        }

        let refs = tags
            .iter()
            .map(|tag| format!("refs/tags/{tag}"))
            .collect::<Vec<_>>();

        let mut args = vec!["for-each-ref", "--format=%(refname)"];
        args.extend(refs.iter().map(String::as_str));

        let output = self.query_checked(scope, dir.as_ref(), &args)?;
        let stdout = String::from_utf8_lossy(&output.stdout);

        // NB: Git also lists the refs below one which is a directory.
        Ok(tags
            .iter()
            .zip(&refs)
            .filter(|(_, name)| stdout.lines().any(|line| line == name.as_str()))
            .map(|(tag, _)| tag.clone())
            .collect())
    }

    /// The tags of the commit `HEAD` is at.
    #[tracing::instrument(skip_all, fields(dir = ?dir.as_ref(), command = ?self.path))]
    pub(crate) fn head_tags(&self, scope: &Scope, dir: impl AsRef<Path>) -> Result<Vec<String>> {
        let output = self.query_checked(scope, dir.as_ref(), &["tag", "--points-at", "HEAD"])?;

        Ok(String::from_utf8_lossy(&output.stdout)
            .lines()
            .map(str::to_owned)
            .collect())
    }

    /// The first line of the message of the commit `HEAD` is at, or `None` if
    /// there is no commit.
    #[tracing::instrument(skip_all, fields(dir = ?dir.as_ref(), command = ?self.path))]
    pub(crate) fn head_subject(
        &self,
        scope: &Scope,
        dir: impl AsRef<Path>,
    ) -> Result<Option<String>> {
        let dir = dir.as_ref();

        if !self.rev_exists(scope, dir, "HEAD")? {
            return Ok(None);
        }

        self.output_line(
            scope,
            dir,
            &["log", "-1", "--no-show-signature", "--format=%s", "HEAD"],
        )
    }

    /// The content of the file at `path`, relative to `dir`, in the commit
    /// `HEAD` is at, or `None` if it has no such file.
    #[tracing::instrument(skip_all, fields(dir = ?dir.as_ref(), command = ?self.path))]
    pub(crate) fn head_file(
        &self,
        scope: &Scope,
        dir: impl AsRef<Path>,
        path: &RelativePath,
    ) -> Result<Option<Vec<u8>>> {
        let dir = dir.as_ref();
        // NB: Without the `./`, the path is relative to the root of the
        // checkout.
        let rev = format!("HEAD:./{path}");

        if !self.rev_exists(scope, dir, &rev)? {
            return Ok(None);
        }

        let output = self.query_checked(scope, dir, &["cat-file", "blob", &rev])?;
        Ok(Some(output.stdout))
    }

    /// Run git with the given arguments in `dir`, capturing its output.
    ///
    /// Errors raised while running the command name the command and the
    /// directory it was run in.
    fn run(&self, scope: &Scope, dir: &Path, args: &[&str]) -> Result<Output> {
        self.command(dir, args)
            .output(scope)
            .with_context(|| running(dir, args))
    }

    /// Like [`Git::run`], for looking something up.
    fn query(&self, scope: &Scope, dir: &Path, args: &[&str]) -> Result<Output> {
        self.command(dir, args)
            .lookup()
            .output(scope)
            .with_context(|| running(dir, args))
    }

    fn command(&self, dir: &Path, args: &[&str]) -> Command {
        let mut command = Command::new(&self.path);

        command
            .args(args.iter().copied())
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .current_dir(dir);

        command
    }

    /// Run git with the given arguments in `dir`, capturing its output and
    /// erroring with what git printed to stderr if it fails.
    fn run_checked(&self, scope: &Scope, dir: &Path, args: &[&str]) -> Result<Output> {
        let output = self.run(scope, dir, args)?;
        check(dir, args, &output)?;
        Ok(output)
    }

    /// Like [`Git::run_checked`], for looking something up.
    fn query_checked(&self, scope: &Scope, dir: &Path, args: &[&str]) -> Result<Output> {
        let output = self.query(scope, dir, args)?;
        check(dir, args, &output)?;
        Ok(output)
    }

    /// Test if `path` is tracked by git, run in `dir`.
    #[tracing::instrument(skip_all, fields(dir = ?dir.as_ref(), command = ?self.path))]
    pub(crate) fn is_tracked(
        &self,
        scope: &Scope,
        dir: impl AsRef<Path>,
        path: &Path,
    ) -> Result<bool> {
        let dir = dir.as_ref();
        let path = path.to_str().context(Message::PathInvalidUtf8)?;
        let args = ["ls-files", "--error-unmatch", "--", path];
        let output = self.query(scope, dir, &args)?;

        // NB: `--error-unmatch` exits with 1 if the path is not tracked.
        match output.status.code() {
            Some(0) => Ok(true),
            Some(1) => Ok(false),
            _ => Err(failed(&output)).with_context(|| running(dir, &args)),
        }
    }

    #[tracing::instrument(skip_all, fields(dir = ?dir.as_ref(), command = ?self.path))]
    pub(crate) fn is_cached(&self, scope: &Scope, dir: impl AsRef<Path>) -> Result<bool> {
        let dir = dir.as_ref();
        let args = ["diff", "--cached", "--exit-code", "--quiet"];
        let output = self.query(scope, dir, &args)?;

        // NB: With `--exit-code`, git exits with 1 if there are differences
        // and with some other non-zero code on errors.
        match output.status.code() {
            Some(0) => Ok(false),
            Some(1) => Ok(true),
            _ => Err(failed(&output)).with_context(|| running(dir, &args)),
        }
    }

    /// Staged, unstaged and untracked paths under `dir`, leaving out the
    /// `exclude` paths relative to `dir`. Paths are relative to the
    /// repository root.
    #[tracing::instrument(skip_all, fields(dir = ?dir.as_ref(), command = ?self.path))]
    pub(crate) fn dirty_paths(
        &self,
        scope: &Scope,
        dir: impl AsRef<Path>,
        exclude: &[&str],
    ) -> Result<Vec<String>> {
        let dir = dir.as_ref();

        let exclude = exclude
            .iter()
            .map(|path| format!(":(exclude,literal){path}"))
            .collect::<Vec<_>>();

        let mut args = vec![
            "status",
            "--porcelain=v1",
            "-z",
            "--untracked-files=all",
            "--",
            ".",
        ];

        args.extend(exclude.iter().map(String::as_str));

        let output = self.query_checked(scope, dir, &args)?;
        Ok(parse_status(&String::from_utf8_lossy(&output.stdout)))
    }

    /// If `file` in `dir` is changed since it was committed, or untracked.
    #[tracing::instrument(skip_all, fields(dir = ?dir.as_ref(), command = ?self.path))]
    pub(crate) fn is_path_dirty(
        &self,
        scope: &Scope,
        dir: impl AsRef<Path>,
        file: &str,
    ) -> Result<bool> {
        let args = [
            "--literal-pathspecs",
            "status",
            "--porcelain=v1",
            "--",
            file,
        ];

        let output = self.query_checked(scope, dir.as_ref(), &args)?;
        Ok(!output.stdout.is_empty())
    }

    /// Where `dir` is relative to the root of its repository, which is empty or
    /// ends with a slash.
    #[tracing::instrument(skip_all, fields(dir = ?dir.as_ref(), command = ?self.path))]
    pub(crate) fn prefix(&self, scope: &Scope, dir: impl AsRef<Path>) -> Result<String> {
        let args = ["rev-parse", "--show-prefix"];
        let output = self.query_checked(scope, dir.as_ref(), &args)?;
        let prefix = String::from_utf8_lossy(&output.stdout);
        Ok(prefix.trim_end_matches(['\r', '\n']).to_owned())
    }

    /// Tracked paths with staged or unstaged changes anywhere in the
    /// repository `dir` is in, relative to its root. A rename is both the path
    /// it is from and the one it is to.
    #[tracing::instrument(skip_all, fields(dir = ?dir.as_ref(), command = ?self.path))]
    pub(crate) fn modified_paths(
        &self,
        scope: &Scope,
        dir: impl AsRef<Path>,
    ) -> Result<Vec<String>> {
        let args = [
            "status",
            "--porcelain=v1",
            "-z",
            "--untracked-files=no",
            "--no-renames",
        ];

        let output = self.query_checked(scope, dir.as_ref(), &args)?;
        Ok(parse_status(&String::from_utf8_lossy(&output.stdout)))
    }

    /// Those of `paths` which exist and are neither tracked nor ignored. Paths
    /// are relative to `root`, which is the root of the repository.
    #[tracing::instrument(skip_all, fields(root = ?root.as_ref(), command = ?self.path))]
    pub(crate) fn untracked_paths(
        &self,
        scope: &Scope,
        root: impl AsRef<Path>,
        paths: &[&str],
    ) -> Result<Vec<String>> {
        // NB: Without any paths, git would list every untracked file.
        if paths.is_empty() {
            return Ok(Vec::new());
        }

        let mut args = vec![
            "--literal-pathspecs",
            "ls-files",
            "--others",
            "--exclude-standard",
            "-z",
            "--",
        ];

        args.extend(paths);

        let output = self.query_checked(scope, root.as_ref(), &args)?;

        // NB: A repository inside of this one is listed as its directory.
        Ok(String::from_utf8_lossy(&output.stdout)
            .split('\0')
            .filter(|path| paths.contains(path))
            .map(str::to_owned)
            .collect())
    }

    /// Those of `paths` which are ignored and not tracked, whether or not they
    /// exist. Paths are relative to `root`, which is the root of the
    /// repository, and those with special characters are returned quoted.
    #[tracing::instrument(skip_all, fields(root = ?root.as_ref(), command = ?self.path))]
    pub(crate) fn ignored_paths(
        &self,
        scope: &Scope,
        root: impl AsRef<Path>,
        paths: &[&str],
    ) -> Result<Vec<String>> {
        if paths.is_empty() {
            return Ok(Vec::new());
        }

        let root = root.as_ref();
        let mut args = vec!["-c", "core.quotePath=false", "check-ignore", "--"];
        args.extend(paths);
        let output = self.query(scope, root, &args)?;

        // NB: `check-ignore` exits with 1 if none of the paths are ignored.
        match output.status.code() {
            Some(0 | 1) => Ok(String::from_utf8_lossy(&output.stdout)
                .lines()
                .map(str::to_owned)
                .collect()),
            _ => Err(failed(&output)).with_context(|| running(root, &args)),
        }
    }

    /// The root of the checkout `dir` is in.
    #[tracing::instrument(skip_all, fields(dir = ?dir.as_ref(), command = ?self.path))]
    pub(crate) fn toplevel(&self, scope: &Scope, dir: impl AsRef<Path>) -> Result<PathBuf> {
        let dir = dir.as_ref();
        let args = ["rev-parse", "--show-toplevel"];
        let output = self.query_checked(scope, dir, &args)?;

        let path = str::from_utf8(&output.stdout)
            .context(Message::OutputInvalidUtf8)
            .with_context(|| running(dir, &args))?;

        Ok(PathBuf::from(path.trim_end_matches(['\r', '\n'])))
    }

    #[tracing::instrument(skip_all, fields(dir = ?dir.as_ref(), command = ?self.path))]
    pub(crate) fn is_dirty(&self, scope: &Scope, dir: impl AsRef<Path>) -> Result<bool> {
        let dir = dir.as_ref();
        let args = ["status", "--short"];
        let output = self.query(scope, dir, &args)?;

        if !output.status.success() {
            tracing::warn!(
                "{}, treating it as dirty: {}",
                running(dir, &args),
                failed(&output)
            );
            return Ok(true);
        }

        Ok(!output.stdout.is_empty())
    }

    fn remote_update(&self, scope: &Scope, dir: &Path) -> Result<()> {
        scope.step("fetching").run(|step| {
            self.run_checked(step, dir, &["remote", "update"])?;
            Ok(())
        })
    }

    /// Get the current local branch and the upstream branch it tracks.
    ///
    /// Returns `None` if `HEAD` is detached, the branch has no commits yet,
    /// or it doesn't track an upstream branch which exists.
    #[tracing::instrument(skip_all, fields(dir = ?dir.as_ref(), command = ?self.path))]
    pub(crate) fn upstream(
        &self,
        scope: &Scope,
        dir: impl AsRef<Path>,
    ) -> Result<Option<Upstream>> {
        let dir = dir.as_ref();
        let args = [
            "status",
            "--porcelain=v2",
            "--branch",
            "--untracked-files=no",
        ];
        let output = self.query_checked(scope, dir, &args)?;

        let stdout = str::from_utf8(&output.stdout)
            .context(Message::OutputInvalidUtf8)
            .with_context(|| running(dir, &args))?;

        Ok(parse_upstream(stdout))
    }

    /// Test if the local branch is outdated.
    ///
    /// A branch without an upstream branch to compare against is not
    /// outdated.
    #[tracing::instrument(skip_all, fields(dir = ?dir.as_ref(), command = ?self.path, ?fetch))]
    pub(crate) fn is_outdated(
        &self,
        scope: &Scope,
        dir: impl AsRef<Path>,
        fetch: bool,
    ) -> Result<bool> {
        let dir = dir.as_ref();

        if fetch {
            self.remote_update(scope, dir)?;
        }

        let Some(Upstream { local, remote }) = self.upstream(scope, dir)? else {
            tracing::debug!(
                "{}: No upstream branch to compare against, not outdated",
                absolute(dir).tilde()
            );
            return Ok(false);
        };

        let args = ["diff", "--quiet", &local, &remote];
        let output = self.query(scope, dir, &args)?;

        match output.status.code() {
            Some(0) => Ok(false),
            Some(1) => Ok(true),
            _ => Err(failed(&output)).with_context(|| running(dir, &args)),
        }
    }

    #[tracing::instrument(skip_all, fields(dir = ?dir.as_ref(), command = ?self.path))]
    pub(crate) fn init(&self, scope: &Scope, dir: impl AsRef<Path>) -> Result<()> {
        let status = Command::new(&self.path)
            .args(["init"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .current_dir(dir)
            .status(scope)?;

        if !status.success() {
            return Err(Error::from(Message::CommandStatus(status)));
        }
        Ok(())
    }

    #[tracing::instrument(skip_all, fields(dir = ?dir.as_ref(), command = ?self.path))]
    pub(crate) fn remote_add(
        &self,
        scope: &Scope,
        dir: impl AsRef<Path>,
        name: impl AsRef<str>,
        url: impl AsRef<str>,
    ) -> Result<()> {
        let status = Command::new(&self.path)
            .args(["remote", "add", name.as_ref(), url.as_ref()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .current_dir(dir)
            .status(scope)?;

        if !status.success() {
            return Err(Error::from(Message::CommandStatus(status)));
        }
        Ok(())
    }

    #[tracing::instrument(skip_all, fields(dir = ?dir.as_ref(), command = ?self.path))]
    pub(crate) fn remote_get_push_url(
        &self,
        scope: &Scope,
        dir: impl AsRef<Path>,
        name: &str,
    ) -> Result<String> {
        let output = Command::new(&self.path)
            .args(["remote", "get-url", "--push", name])
            .lookup()
            .current_dir(dir.as_ref())
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .stdout(Stdio::piped())
            .output(scope)?;

        if !output.status.success() {
            return Err(Error::from(Message::CommandStatus(output.status)));
        }
        let url = String::from_utf8(output.stdout).context(Message::OutputInvalidUtf8)?;
        Ok(url.trim().to_owned())
    }

    #[tracing::instrument(skip_all, fields(dir = ?dir.as_ref(), command = ?self.path))]
    pub(crate) fn remote_set_push_url(
        &self,
        scope: &Scope,
        dir: impl AsRef<Path>,
        name: impl AsRef<str>,
        url: impl AsRef<str>,
    ) -> Result<()> {
        let status = Command::new(&self.path)
            .args(["remote", "set-url", "--push", name.as_ref(), url.as_ref()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .current_dir(dir)
            .status(scope)?;

        if !status.success() {
            return Err(Error::from(Message::CommandStatus(status)));
        }
        Ok(())
    }

    /// Parse a commit.
    #[tracing::instrument(skip_all, fields(dir = ?dir.as_ref(), command = ?self.path))]
    pub(crate) fn rev_parse(
        &self,
        scope: &Scope,
        dir: impl AsRef<Path>,
        rev: impl AsRef<str>,
    ) -> Result<String> {
        let output = Command::new(&self.path)
            .args(["rev-parse", rev.as_ref()])
            .lookup()
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .current_dir(dir)
            .output(scope)?;

        if !output.status.success() {
            return Err(Error::from(Message::CommandStatus(output.status)));
        }
        Ok(str::from_utf8(&output.stdout)
            .context(Message::OutputInvalidUtf8)?
            .trim()
            .to_owned())
    }

    /// Get HEAD commit.
    #[tracing::instrument(skip_all, fields(dir = ?dir.as_ref(), command = ?self.path, ?fetch))]
    pub(crate) fn describe_tags(
        &self,
        scope: &Scope,
        dir: impl AsRef<Path>,
        fetch: bool,
    ) -> Result<Option<DescribeTags>> {
        let dir = dir.as_ref();

        if fetch {
            self.remote_update(scope, dir)?;
        }

        let args = ["describe", "--tags", "--long"];
        let output = self.query(scope, dir, &args)?;

        if !output.status.success() {
            tracing::trace!("{}: {}", running(dir, &args), failed(&output));
            return Ok(None);
        }

        let string = std::str::from_utf8(&output.stdout)
            .context(Message::OutputInvalidUtf8)
            .with_context(|| running(dir, &args))?
            .trim();

        let describe = parse_describe(string).with_context(|| Message::GitUnexpectedOutput {
            args: args.join(" "),
            dir: absolute(dir),
            output: terminal::hide(string),
        })?;

        Ok(Some(describe))
    }

    /// Test if `dir` is inside of a git work tree.
    #[tracing::instrument(skip_all, fields(dir = ?dir.as_ref(), command = ?self.path))]
    pub(crate) fn is_work_tree(&self, scope: &Scope, dir: impl AsRef<Path>) -> Result<bool> {
        let dir = dir.as_ref();
        let output = self.query(scope, dir, &["rev-parse", "--is-inside-work-tree"])?;
        Ok(output.status.success() && output.stdout.trim() == b"true")
    }

    /// Test if `path` is ignored by git, run in `dir`.
    #[tracing::instrument(skip_all, fields(dir = ?dir.as_ref(), command = ?self.path))]
    pub(crate) fn is_ignored(
        &self,
        scope: &Scope,
        dir: impl AsRef<Path>,
        path: &Path,
    ) -> Result<bool> {
        let dir = dir.as_ref();
        let path = path.to_str().context(Message::PathInvalidUtf8)?;
        let args = ["check-ignore", "--quiet", "--", path];
        let output = self.query(scope, dir, &args)?;

        // NB: `check-ignore` exits with 1 if the path is not ignored.
        match output.status.code() {
            Some(0) => Ok(true),
            Some(1) => Ok(false),
            _ => Err(failed(&output)).with_context(|| running(dir, &args)),
        }
    }

    /// Stage `paths` and commit only them with `message`, leaving anything else
    /// which is staged alone.
    ///
    /// Returns `false` without committing if they have no changes to commit.
    #[tracing::instrument(skip_all, fields(dir = ?dir.as_ref(), command = ?self.path))]
    pub(crate) fn commit_paths(
        &self,
        scope: &Scope,
        dir: impl AsRef<Path>,
        paths: &[&Path],
        message: &str,
    ) -> Result<bool> {
        let dir = dir.as_ref();

        let paths = paths
            .iter()
            .map(|path| path.to_str().context(Message::PathInvalidUtf8))
            .collect::<Result<Vec<_>>>()?;

        let with_paths = |args: &[&'static str]| {
            let mut args = args.to_vec();
            args.push("--");
            args.extend(&paths);
            args
        };

        self.run_checked(scope, dir, &with_paths(&["add"]))?;

        // NB: Without a `HEAD` there is something to commit, since the paths
        // were just added.
        let head = self.query(scope, dir, &["rev-parse", "--verify", "--quiet", "HEAD"])?;

        if head.status.success() {
            let args = with_paths(&["diff", "--cached", "--quiet", "HEAD"]);
            let output = self.query(scope, dir, &args)?;

            match output.status.code() {
                Some(0) => return Ok(false),
                Some(1) => {}
                _ => return Err(failed(&output)).with_context(|| running(dir, &args)),
            }
        }

        let mut args = vec!["commit", "--quiet", "-m", message, "--only", "--"];
        args.extend(&paths);
        self.run_checked(scope, dir, &args)?;
        Ok(true)
    }

    /// Track the `paths`, relative to the root of the repository, without
    /// staging what is in them.
    #[tracing::instrument(skip_all, fields(dir = ?dir.as_ref(), command = ?self.path))]
    pub(crate) fn intend_to_add(
        &self,
        scope: &Scope,
        dir: impl AsRef<Path>,
        paths: &[String],
    ) -> Result<()> {
        if paths.is_empty() {
            return Ok(());
        }

        let paths = top_literal(paths);
        let mut args = vec!["add", "--intent-to-add", "--"];
        args.extend(paths.iter().map(String::as_str));
        self.run_checked(scope, dir.as_ref(), &args)?;
        Ok(())
    }

    /// Commit the tracked `paths`, relative to the root of the repository, as
    /// they are in the working tree, leaving anything else which is staged
    /// alone.
    #[tracing::instrument(skip_all, fields(dir = ?dir.as_ref(), command = ?self.path))]
    pub(crate) fn commit_only(
        &self,
        scope: &Scope,
        dir: impl AsRef<Path>,
        message: &str,
        paths: &[String],
    ) -> Result<()> {
        let paths = top_literal(paths);
        let mut args = vec!["commit", "--quiet", "-m", message, "--only", "--"];
        args.extend(paths.iter().map(String::as_str));
        self.run_checked(scope, dir.as_ref(), &args)?;
        Ok(())
    }

    /// Get the current branch, the remote and the branch on it which it
    /// tracks, as configured, whether or not the remote branch has been
    /// fetched.
    ///
    /// Returns `None` if `HEAD` is detached or the branch tracks nothing.
    #[tracing::instrument(skip_all, fields(dir = ?dir.as_ref(), command = ?self.path))]
    pub(crate) fn tracking(
        &self,
        scope: &Scope,
        dir: impl AsRef<Path>,
    ) -> Result<Option<Tracking>> {
        let dir = dir.as_ref();

        let Some(branch) =
            self.output_line(scope, dir, &["symbolic-ref", "--quiet", "--short", "HEAD"])?
        else {
            return Ok(None);
        };

        let remote_key = format!("branch.{branch}.remote");
        let merge_key = format!("branch.{branch}.merge");

        let Some(remote) = self.output_line(scope, dir, &["config", "--get", &remote_key])? else {
            return Ok(Some(Tracking {
                branch,
                upstream: None,
            }));
        };

        let Some(merge) = self.output_line(scope, dir, &["config", "--get", &merge_key])? else {
            return Ok(Some(Tracking {
                branch,
                upstream: None,
            }));
        };

        Ok(Some(Tracking {
            branch,
            upstream: Some((remote, merge)),
        }))
    }

    /// Run git and return the first line of its output, or `None` if it exits
    /// with 1, which is how the commands this is used with say there is
    /// nothing.
    fn output_line(&self, scope: &Scope, dir: &Path, args: &[&str]) -> Result<Option<String>> {
        let output = self.query(scope, dir, args)?;

        match output.status.code() {
            Some(0) => {
                let stdout = str::from_utf8(&output.stdout)
                    .context(Message::OutputInvalidUtf8)
                    .with_context(|| running(dir, args))?;
                Ok(Some(stdout.trim().to_owned()))
            }
            Some(1) => Ok(None),
            _ => Err(failed(&output)).with_context(|| running(dir, args)),
        }
    }

    /// Fetch from `remote`, failing with what git printed if it fails.
    #[tracing::instrument(skip_all, fields(dir = ?dir.as_ref(), command = ?self.path))]
    pub(crate) fn fetch_remote(
        &self,
        scope: &Scope,
        dir: impl AsRef<Path>,
        remote: &str,
    ) -> Result<()> {
        self.run_checked(scope, dir.as_ref(), &["fetch", "--quiet", remote])?;
        Ok(())
    }

    /// Count the commits `HEAD` is ahead and behind its upstream branch.
    #[tracing::instrument(skip_all, fields(dir = ?dir.as_ref(), command = ?self.path))]
    pub(crate) fn ahead_behind(
        &self,
        scope: &Scope,
        dir: impl AsRef<Path>,
    ) -> Result<(usize, usize)> {
        let dir = dir.as_ref();
        let args = ["rev-list", "--left-right", "--count", "HEAD...@{upstream}"];
        let output = self.query_checked(scope, dir, &args)?;

        let stdout = str::from_utf8(&output.stdout)
            .context(Message::OutputInvalidUtf8)
            .with_context(|| running(dir, &args))?;

        let mut counts = stdout.split_whitespace().map(str::parse::<usize>);

        let (Some(Ok(ahead)), Some(Ok(behind)), None) =
            (counts.next(), counts.next(), counts.next())
        else {
            return Err(Error::from(Message::GitUnexpectedOutput {
                args: args.join(" "),
                dir: absolute(dir),
                output: terminal::hide(stdout.trim()),
            }));
        };

        Ok((ahead, behind))
    }

    /// Fast-forward `HEAD` to its upstream branch.
    #[tracing::instrument(skip_all, fields(dir = ?dir.as_ref(), command = ?self.path))]
    pub(crate) fn fast_forward_upstream(&self, scope: &Scope, dir: impl AsRef<Path>) -> Result<()> {
        self.run_checked(
            scope,
            dir.as_ref(),
            &["merge", "--quiet", "--ff-only", "@{upstream}"],
        )?;
        Ok(())
    }

    /// Rebase the local commits onto the upstream branch.
    ///
    /// If the rebase fails it is aborted, leaving the branch as it was, and
    /// what git printed is returned.
    #[tracing::instrument(skip_all, fields(dir = ?dir.as_ref(), command = ?self.path))]
    pub(crate) fn rebase_upstream(
        &self,
        scope: &Scope,
        dir: impl AsRef<Path>,
    ) -> Result<Option<String>> {
        let dir = dir.as_ref();
        let output = self.run(scope, dir, &["rebase", "--quiet", "@{upstream}"])?;

        if output.status.success() {
            return Ok(None);
        }

        self.run_checked(scope, dir, &["rebase", "--abort"])?;

        let mut message = String::from_utf8_lossy(&output.stdout).trim().to_owned();
        let stderr = String::from_utf8_lossy(&output.stderr);

        if !stderr.trim().is_empty() {
            if !message.is_empty() {
                message.push('\n');
            }

            message.push_str(stderr.trim());
        }

        Ok(Some(terminal::hide(message)))
    }

    /// Test if `rev` resolves to an existing object in `dir`.
    #[tracing::instrument(skip_all, fields(dir = ?dir.as_ref(), command = ?self.path))]
    pub(crate) fn rev_exists(
        &self,
        scope: &Scope,
        dir: impl AsRef<Path>,
        rev: &str,
    ) -> Result<bool> {
        let output = self.query(
            scope,
            dir.as_ref(),
            &["rev-parse", "--verify", "--quiet", rev],
        )?;
        Ok(output.status.success())
    }

    /// Count the commits reachable from `rev`.
    #[tracing::instrument(skip_all, fields(dir = ?dir.as_ref(), command = ?self.path))]
    pub(crate) fn commit_count(
        &self,
        scope: &Scope,
        dir: impl AsRef<Path>,
        rev: &str,
    ) -> Result<usize> {
        let dir = dir.as_ref();
        let args = ["rev-list", "--count", rev];
        let output = self.query_checked(scope, dir, &args)?;

        let stdout = str::from_utf8(&output.stdout)
            .context(Message::OutputInvalidUtf8)
            .with_context(|| running(dir, &args))?;

        stdout
            .trim()
            .parse()
            .with_context(|| Message::GitUnexpectedOutput {
                args: args.join(" "),
                dir: absolute(dir),
                output: terminal::hide(stdout.trim()),
            })
    }

    /// List the configured remotes in `dir`.
    #[tracing::instrument(skip_all, fields(dir = ?dir.as_ref(), command = ?self.path))]
    pub(crate) fn remotes(&self, scope: &Scope, dir: impl AsRef<Path>) -> Result<Vec<String>> {
        let dir = dir.as_ref();
        let args = ["remote"];
        let output = self.query_checked(scope, dir, &args)?;

        let stdout = str::from_utf8(&output.stdout)
            .context(Message::OutputInvalidUtf8)
            .with_context(|| running(dir, &args))?;

        Ok(stdout
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .map(str::to_owned)
            .collect())
    }

    /// Test if `remote` has any remote-tracking refs locally (after fetching).
    #[tracing::instrument(skip_all, fields(dir = ?dir.as_ref(), command = ?self.path))]
    pub(crate) fn has_remote_refs(
        &self,
        scope: &Scope,
        dir: impl AsRef<Path>,
        remote: &str,
    ) -> Result<bool> {
        let dir = dir.as_ref();
        let prefix = format!("refs/remotes/{remote}");
        let output = self.query_checked(scope, dir, &["for-each-ref", "--count=1", &prefix])?;
        Ok(!output.stdout.is_empty())
    }

    /// Push `HEAD` to the branch `merge` on `remote`.
    #[tracing::instrument(skip_all, fields(dir = ?dir.as_ref(), command = ?self.path))]
    pub(crate) fn push_head(
        &self,
        scope: &Scope,
        dir: impl AsRef<Path>,
        remote: &str,
        merge: &str,
    ) -> Result<()> {
        let refspec = format!("HEAD:{merge}");
        self.run_checked(scope, dir.as_ref(), &["push", "--quiet", remote, &refspec])?;
        Ok(())
    }

    /// Push `HEAD` to the branch `merge` on `remote` and set it as the
    /// upstream of the current branch.
    #[tracing::instrument(skip_all, fields(dir = ?dir.as_ref(), command = ?self.path))]
    pub(crate) fn push_head_set_upstream(
        &self,
        scope: &Scope,
        dir: impl AsRef<Path>,
        remote: &str,
        merge: &str,
    ) -> Result<()> {
        let refspec = format!("HEAD:{merge}");
        self.run_checked(
            scope,
            dir.as_ref(),
            &["push", "--quiet", "--set-upstream", remote, &refspec],
        )?;
        Ok(())
    }

    /// Clone `url` into `dest`, which must be missing or empty, running git in
    /// `dir`.
    #[tracing::instrument(skip_all, fields(dir = ?dir.as_ref(), command = ?self.path))]
    pub(crate) fn clone_into(
        &self,
        scope: &Scope,
        dir: impl AsRef<Path>,
        url: &str,
        dest: &Path,
    ) -> Result<()> {
        let dest = dest.to_str().context(Message::DestinationInvalidUtf8)?;
        self.run_checked(scope, dir.as_ref(), &["clone", "--quiet", "--", url, dest])?;
        Ok(())
    }

    /// Get the url of `remote` as it is configured, without parsing it, or
    /// `None` if the remote does not exist.
    #[tracing::instrument(skip_all, fields(dir = ?dir.as_ref(), command = ?self.path))]
    pub(crate) fn remote_url_raw(
        &self,
        scope: &Scope,
        dir: impl AsRef<Path>,
        remote: &str,
    ) -> Result<Option<String>> {
        let dir = dir.as_ref();
        let args = ["remote", "get-url", remote];
        let output = self.query(scope, dir, &args)?;

        if !output.status.success() {
            // NB: git exits with 2 when the remote does not exist.
            if output.status.code() == Some(2) {
                return Ok(None);
            }

            return Err(failed(&output)).with_context(|| running(dir, &args));
        }

        let url = str::from_utf8(&output.stdout)
            .context(Message::OutputInvalidUtf8)
            .with_context(|| running(dir, &args))?;
        Ok(Some(url.trim().to_owned()))
    }

    /// Count the commits on local branches which are on no remote-tracking
    /// branch, that is which have not been pushed anywhere as far as is known
    /// without fetching.
    #[tracing::instrument(skip_all, fields(dir = ?dir.as_ref(), command = ?self.path))]
    pub(crate) fn unpushed(&self, scope: &Scope, dir: impl AsRef<Path>) -> Result<usize> {
        let dir = dir.as_ref();
        let args = ["rev-list", "--count", "--branches", "--not", "--remotes"];
        let output = self.query_checked(scope, dir, &args)?;

        let stdout = str::from_utf8(&output.stdout)
            .context(Message::OutputInvalidUtf8)
            .with_context(|| running(dir, &args))?;

        stdout
            .trim()
            .parse()
            .with_context(|| Message::GitUnexpectedOutput {
                args: args.join(" "),
                dir: absolute(dir),
                output: terminal::hide(stdout.trim()),
            })
    }

    /// Get remote url.
    pub(crate) fn get_url(
        &self,
        scope: &Scope,
        dir: impl AsRef<Path>,
        remote: &str,
    ) -> Result<Url> {
        let dir = dir.as_ref();

        let Some(url) = self.remote_url(scope, dir, remote)? else {
            return Err(Error::from(Message::GitMissingRemote {
                dir: absolute(dir),
                remote: remote.to_owned(),
            }));
        };

        Ok(url)
    }

    /// Get remote url, or `None` if the remote does not exist.
    pub(crate) fn remote_url(
        &self,
        scope: &Scope,
        dir: impl AsRef<Path>,
        remote: &str,
    ) -> Result<Option<Url>> {
        let dir = dir.as_ref();
        let args = ["remote", "get-url", remote];
        let output = self.query(scope, dir, &args)?;

        if !output.status.success() {
            // NB: git exits with 2 when the remote does not exist.
            if output.status.code() == Some(2) {
                return Ok(None);
            }

            return Err(failed(&output)).with_context(|| running(dir, &args));
        }

        let url = String::from_utf8(output.stdout).context(Message::OutputInvalidUtf8)?;
        let url = url.trim();
        let url = parse_url(url).with_context(|| Message::GitParseRemoteUrl {
            remote: remote.to_owned(),
            url: terminal::hide(url),
        })?;
        Ok(Some(url))
    }

    /// Get credentials.
    pub(crate) fn get_credentials(
        &self,
        scope: &Scope,
        host: &str,
        protocol: &str,
    ) -> Result<Credentials> {
        let mut child = Command::new(&self.path)
            .args(["credential-manager-core", "get"])
            .lookup()
            .secret_output()
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn(scope)?;

        let mut stdin = child.stdin()?;

        write!(stdin, "host={host}\nprotocol={protocol}\n").context(Message::GitCredentialWrite)?;
        drop(stdin);

        let output = child.wait_with_output()?;
        if !output.status.success() {
            return Err(Error::from(Message::CommandStatus(output.status)));
        }

        let mut username = None;
        let mut password = None;

        for line in output.stdout.split_str("\n") {
            if let Some((head, tail)) = line.trim().split_once_str("=") {
                match head {
                    b"protocol" => {}
                    b"host" => {}
                    b"username" => {
                        username = Some(tail.to_vec());
                    }
                    b"password" => {
                        password = Some(tail.to_vec());
                    }
                    _ => {}
                }
            }
        }

        let username = username.context(Message::GitMissingUsername)?;
        let password = password.context(Message::GitMissingPassword)?;

        let combined = [&username[..], b":", &password[..]].concat();
        Ok(Credentials { combined })
    }
}

/// The current branch and what it is configured to track.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Tracking {
    /// The name of the current branch.
    pub(crate) branch: String,
    /// The remote and the ref on it which the branch tracks, such as
    /// `origin` and `refs/heads/main`.
    pub(crate) upstream: Option<(String, String)>,
}

/// A local branch and the upstream branch it tracks.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Upstream {
    pub(crate) local: String,
    pub(crate) remote: String,
}

/// Parse the upstream branch from the output of `git status --porcelain=v2
/// --branch`.
///
/// The relevant header lines are:
///
/// ```text
/// # branch.oid <commit> | (initial)
/// # branch.head <branch> | (detached)
/// # branch.upstream <upstream>
/// # branch.ab +<ahead> -<behind>
/// ```
///
/// Where `branch.upstream` is only present if an upstream is configured, and
/// `branch.ab` only if the upstream branch also exists.
fn parse_upstream(output: &str) -> Option<Upstream> {
    let mut initial = false;
    let mut head = None;
    let mut upstream = None;
    let mut ab = false;

    for line in output.lines() {
        let Some(header) = line.strip_prefix("# ") else {
            continue;
        };

        let (key, value) = header.split_once(' ').unwrap_or((header, ""));

        match key {
            "branch.oid" => initial = value == "(initial)",
            "branch.head" => head = Some(value),
            "branch.upstream" => upstream = Some(value),
            "branch.ab" => ab = true,
            _ => {}
        }
    }

    let head = head.filter(|h| !h.is_empty() && *h != "(detached)")?;
    let upstream = upstream.filter(|u| !u.is_empty())?;

    if initial || !ab {
        return None;
    }

    Some(Upstream {
        local: head.to_owned(),
        remote: upstream.to_owned(),
    })
}

/// Pathspecs for exactly the `paths` relative to the root of the repository.
fn top_literal(paths: &[String]) -> Vec<String> {
    paths
        .iter()
        .map(|path| format!(":(top,literal){path}"))
        .collect()
}

/// Parse the paths from the output of `git status --porcelain=v1 -z`.
fn parse_status(output: &str) -> Vec<String> {
    let mut paths = Vec::new();
    let mut entries = output.split('\0').filter(|e| !e.is_empty());

    while let Some(entry) = entries.next() {
        let (status, path) = entry.split_at_checked(3).unwrap_or(("", entry));

        // Renames and copies are followed by the path they came from.
        if status.starts_with(['R', 'C']) {
            _ = entries.next();
        }

        paths.push(path.to_owned());
    }

    paths
}

/// Describe running git with the given arguments in `dir`.
fn running(dir: &Path, args: &[&str]) -> Message {
    Message::GitRunning {
        args: terminal::hide(args.join(" ")),
        dir: absolute(dir),
    }
}

/// Make `dir` absolute for diagnostics.
fn absolute(dir: &Path) -> PathBuf {
    std::path::absolute(dir).unwrap_or_else(|_| dir.to_owned())
}

fn check(dir: &Path, args: &[&str], output: &Output) -> Result<()> {
    if !output.status.success() {
        return Err(failed(output)).with_context(|| running(dir, args));
    }

    Ok(())
}

/// Build an error describing a failed git command from its output.
fn failed(output: &Output) -> Error {
    let stderr = String::from_utf8_lossy(&output.stderr);
    let stderr = stderr.trim();

    if stderr.is_empty() {
        Error::from(Message::GitFailed {
            status: output.status,
        })
    } else {
        Error::from(Message::GitFailedWithStderr {
            status: output.status,
            stderr: terminal::hide(stderr),
        })
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct DescribeTags {
    pub(crate) tag: String,
    /// Number of commits since the tag.
    pub(crate) offset: usize,
}

impl DescribeTags {
    /// Test if the described commit is itself tagged.
    pub(crate) fn is_tagged(&self) -> bool {
        self.offset == 0
    }
}

/// Parse the `<tag>-<offset>-g<hash>` output of `git describe --long`, where
/// the tag might contain dashes.
fn parse_describe(string: &str) -> Option<DescribeTags> {
    let (rest, _) = string.rsplit_once('-')?;
    let (tag, offset) = rest.rsplit_once('-')?;

    Some(DescribeTags {
        tag: tag.to_owned(),
        offset: offset.parse().ok()?,
    })
}

/// Git credentials.
pub(crate) struct Credentials {
    combined: Vec<u8>,
}

impl Credentials {
    /// Get secret credentials.
    pub(crate) fn get(&self) -> SecretString {
        let mut string = String::new();
        STANDARD_NO_PAD.encode_string(&self.combined, &mut string);
        SecretString::new(string)
    }

    /// The password, unless it isn't text.
    pub(crate) fn password(&self) -> Option<&str> {
        let combined = str::from_utf8(&self.combined).ok()?;
        Some(combined.split_once(':')?.1)
    }
}

/// Parse a git url.
///
/// In addition to regular urls, this supports the scp-like syntax used by git
/// remotes, such as `git@github.com:udoprog/kick`, which is translated into an
/// equivalent `https` url.
pub(crate) fn parse_url(string: &str) -> Result<Url> {
    // Git treats a url as scp-like if the first colon is not preceded by a
    // slash and is not part of a `://` scheme separator.
    if let Some((head, tail)) = string.split_once(':')
        && !head.contains('/')
        && !tail.starts_with("//")
    {
        let host = match head.split_once('@') {
            Some((_, host)) => host,
            None => head,
        };

        if host.is_empty() {
            return Err(Error::from(Message::GitUrlMissingHost));
        }

        let path = tail.trim_start_matches('/');
        if path.is_empty() {
            return Err(Error::from(Message::GitUrlMissingPath));
        }

        let string = format!("https://{host}/{path}");
        return Url::parse(&string).with_context(|| Message::GitParseScpUrl(string));
    }

    Url::parse(string).context(Message::GitInvalidUrl)
}

/// Strip the `.git` suffix which remotes commonly have from the path of `url`.
pub(crate) fn strip_git_suffix(url: &mut Url) {
    let path = url.path().trim_end_matches('/').strip_suffix(".git");

    if let Some(path) = path.map(str::to_owned) {
        url.set_path(&path);
    }
}

#[cfg(test)]
mod tests {
    use super::{DescribeTags, Git, Upstream, parse_describe, parse_upstream, parse_url};
    use crate::worktree::tests::git;

    fn upstream(local: &str, remote: &str) -> Option<Upstream> {
        Some(Upstream {
            local: local.to_owned(),
            remote: remote.to_owned(),
        })
    }

    #[cfg(unix)]
    #[test]
    fn secrets_in_errors_are_hidden() {
        use std::os::unix::process::ExitStatusExt;

        use super::{Output, check};
        use crate::rstr::Secrets;
        use crate::terminal;

        let output = Output {
            status: std::process::ExitStatus::from_raw(128 << 8),
            stdout: Vec::new(),
            stderr: b"fatal: cannot read https://hunter2@example.com\n".to_vec(),
        };

        let args = ["fetch", "https://hunter2@example.com"];

        let (error, _) = terminal::capture(0, |_| {
            let mut secrets = Secrets::default();
            secrets.insert("hunter2");
            terminal::add_secrets(&secrets);
            check("/repo".as_ref(), &args, &output).unwrap_err()
        });

        assert_eq!(
            error.display_chain().to_string(),
            "Running `git fetch https://***@example.com` in /repo: git failed: exit status: 128: fatal: cannot read https://***@example.com"
        );
    }

    #[test]
    fn describe_separates_tag_and_offset() {
        let check = |string: &str, tag: &str, offset: usize| {
            let describe = parse_describe(string).unwrap();
            assert_eq!(
                describe,
                DescribeTags {
                    tag: tag.to_owned(),
                    offset,
                }
            );
            assert_eq!(describe.is_tagged(), offset == 0, "{string}");
        };

        check("0.1.0-0-g1f51e9e", "0.1.0", 0);
        check("0.1.0-1-g1f51e9e", "0.1.0", 1);
        check("foo-macros-0.2.1-0-g1f51e9e", "foo-macros-0.2.1", 0);
        check("foo-macros-0.2.1-12-g1f51e9e", "foo-macros-0.2.1", 12);
        check("1.0.0-rc-1-0-g1f51e9e", "1.0.0-rc-1", 0);

        assert_eq!(parse_describe(""), None);
        assert_eq!(parse_describe("0.1.0"), None);
        assert_eq!(parse_describe("foo-macros-0.2.1"), None);
    }

    #[test]
    fn is_outdated_against_local_upstream() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path();
        let upstream = base.join("upstream.git");
        let local = base.join("local");
        let other = base.join("other");

        git(base, &["init", "--bare", upstream.to_str().unwrap()]);
        git(base, &["init", local.to_str().unwrap()]);

        let g = Git::new("git".into());
        let scope = fanfare::testing::Recorder::new();

        // No commits yet.
        assert!(!g.is_outdated(&scope, &local, false).unwrap());

        git(&local, &["commit", "--allow-empty", "-m", "first"]);

        // No upstream configured.
        assert!(g.upstream(&scope, &local).unwrap().is_none());
        assert!(!g.is_outdated(&scope, &local, false).unwrap());

        git(
            &local,
            &["remote", "add", "origin", upstream.to_str().unwrap()],
        );
        git(&local, &["push", "-u", "origin", "main"]);
        assert!(!g.is_outdated(&scope, &local, false).unwrap());

        git(
            base,
            &["clone", upstream.to_str().unwrap(), other.to_str().unwrap()],
        );
        std::fs::write(other.join("file"), "content").unwrap();
        git(&other, &["add", "file"]);
        git(&other, &["commit", "-m", "second"]);
        git(&other, &["push", "origin", "main"]);
        git(&local, &["fetch", "origin"]);

        assert_eq!(
            g.upstream(&scope, &local).unwrap(),
            Some(Upstream {
                local: "main".into(),
                remote: "origin/main".into(),
            })
        );
        assert!(g.is_outdated(&scope, &local, false).unwrap());

        // Detached head.
        git(&local, &["checkout", "--detach"]);
        assert!(!g.is_outdated(&scope, &local, false).unwrap());

        // A missing directory names the command and the directory.
        let missing = base.join("missing");
        let error = g.is_outdated(&scope, &missing, false).unwrap_err();
        let error = error.display_chain().to_string();
        assert!(error.contains("git status"), "{error}");
        assert!(error.contains(missing.to_str().unwrap()), "{error}");

        // Not a repository includes git's stderr.
        let error = g.is_outdated(&scope, base, false).unwrap_err();
        let error = error.display_chain().to_string();
        assert!(error.contains("not a git repository"), "{error}");
    }

    #[test]
    fn empty_directory_is_the_current_one() {
        let g = Git::new("git".into());
        let scope = fanfare::testing::Recorder::new();

        assert_eq!(
            g.is_work_tree(&scope, "").unwrap(),
            g.is_work_tree(&scope, ".").unwrap()
        );
    }

    #[test]
    fn get_url_explains_failures() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path();
        let repo = base.join("repo");

        git(base, &["init", repo.to_str().unwrap()]);

        let g = Git::new("git".into());
        let scope = fanfare::testing::Recorder::new();

        let err = g.get_url(&scope, &repo, "origin").unwrap_err();
        let error = err.display_chain().to_string();
        assert!(error.contains("has no `origin` remote"), "{error}");
        assert!(error.contains(repo.to_str().unwrap()), "{error}");
        assert!(
            err.hints()
                .iter()
                .any(|h| h.contains("git remote add origin <url>")),
            "{:?}",
            err.hints()
        );

        let error = g
            .get_url(&scope, base, "origin")
            .unwrap_err()
            .display_chain()
            .to_string();
        assert!(error.contains("git remote get-url origin"), "{error}");
        assert!(error.contains("not a git repository"), "{error}");

        git(
            &repo,
            &["remote", "add", "origin", "https://github.com/udoprog/kick"],
        );

        assert_eq!(
            g.get_url(&scope, &repo, "origin").unwrap().as_str(),
            "https://github.com/udoprog/kick"
        );
    }

    #[test]
    fn test_parse_upstream() {
        // Tracking an upstream, with changed files.
        assert_eq!(
            parse_upstream(
                "# branch.oid 0a9e5a9bc4efde31e2cd7a84af8ec9e65ea5de4c\n\
                 # branch.head main\n\
                 # branch.upstream origin/main\n\
                 # branch.ab +1 -2\n\
                 1 .M N... 100644 100644 100644 abc abc src/main.rs\n"
            ),
            upstream("main", "origin/main")
        );

        // Branch names may contain slashes.
        assert_eq!(
            parse_upstream(
                "# branch.oid 0a9e5a9bc4efde31e2cd7a84af8ec9e65ea5de4c\n\
                 # branch.head card/5b485ad1\n\
                 # branch.upstream upstream/card/5b485ad1\n\
                 # branch.ab +0 -0\n"
            ),
            upstream("card/5b485ad1", "upstream/card/5b485ad1")
        );

        // No upstream configured (`## main` in `git status -sb`).
        assert_eq!(
            parse_upstream(
                "# branch.oid 0a9e5a9bc4efde31e2cd7a84af8ec9e65ea5de4c\n\
                 # branch.head main\n"
            ),
            None
        );

        // Upstream configured but gone (`## main...origin/main [gone]`).
        assert_eq!(
            parse_upstream(
                "# branch.oid 0a9e5a9bc4efde31e2cd7a84af8ec9e65ea5de4c\n\
                 # branch.head main\n\
                 # branch.upstream origin/main\n"
            ),
            None
        );

        // No commits yet (`## No commits yet on main`).
        assert_eq!(
            parse_upstream("# branch.oid (initial)\n# branch.head main\n"),
            None
        );

        // Detached head (`## HEAD (no branch)`).
        assert_eq!(
            parse_upstream(
                "# branch.oid 0a9e5a9bc4efde31e2cd7a84af8ec9e65ea5de4c\n\
                 # branch.head (detached)\n"
            ),
            None
        );

        assert_eq!(parse_upstream(""), None);
    }

    #[test]
    fn test_parse_url() {
        macro_rules! assert_url {
            ($string:expr, $expected:expr) => {
                assert_eq!(parse_url($string).unwrap().as_str(), $expected);
            };
        }

        assert_url!(
            "https://github.com/udoprog/kick",
            "https://github.com/udoprog/kick"
        );
        assert_url!(
            "ssh://git@github.com/udoprog/kick.git",
            "ssh://git@github.com/udoprog/kick.git"
        );
        assert_url!(
            "git@github.com:udoprog/kick",
            "https://github.com/udoprog/kick"
        );
        assert_url!(
            "git@github.com:udoprog/kick.git",
            "https://github.com/udoprog/kick.git"
        );
        assert_url!("github.com:udoprog/kick", "https://github.com/udoprog/kick");
        assert_url!(
            "git@github.com:/udoprog/kick",
            "https://github.com/udoprog/kick"
        );

        assert_url!(
            "@github.com:udoprog/kick",
            "https://github.com/udoprog/kick"
        );

        assert!(parse_url("git@github.com:").is_err());
        assert!(parse_url("git@:udoprog/kick").is_err());
        assert!(parse_url("/local/path/repo").is_err());
    }
}
