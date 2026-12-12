use core::str::FromStr;

use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::Instant;

use anyhow::{Context, Result, anyhow, bail, ensure};
use clap::Parser;
use relative_path::RelativePathBuf;

use crate::cli::WithRepos;
use crate::ctxt::Ctxt;
use crate::execution::{
    Execution, ExecutionItem, ExecutionSpec, ExecutionStore, ItemStatus, SyncSpec,
};
use crate::model::Repo;
use crate::system::Git;
use crate::tilde::Tilde;

const DIRS: &[(&str, Kind)] = &[(".git", Kind::Git)];

#[derive(Debug, Clone, Copy)]
enum Kind {
    Git,
}

impl FromStr for Kind {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "git" => Ok(Kind::Git),
            _ => bail!("unknown repository kind: {s}"),
        }
    }
}

#[derive(Default, Debug, Clone, Parser)]
pub(crate) struct Opts {
    /// If there is no repository present, initialize one with the given kind.
    ///
    /// This is a destructive operation that will overwrite existing files
    /// inside of any existing directories.
    #[clap(long, num_args = 0..=1, default_missing_value = "git")]
    init: Option<Kind>,
}

pub(crate) async fn entry<'repo>(
    with_repos: &mut WithRepos<'repo>,
    opts: &Opts,
    store: &ExecutionStore,
    global_repos: bool,
) -> Result<()> {
    run_plan(with_repos, opts, store, None, global_repos).await
}

pub(crate) async fn continue_plan<'repo>(
    with_repos: &mut WithRepos<'repo>,
    spec: &SyncSpec,
    store: &ExecutionStore,
    execution: &mut Execution,
) -> Result<()> {
    let opts = Opts {
        init: spec.init_git.then_some(Kind::Git),
    };
    let global = execution.global;
    run_plan(with_repos, &opts, store, Some(execution), global).await
}

async fn run_plan<'repo>(
    with_repos: &mut WithRepos<'repo>,
    opts: &Opts,
    store: &ExecutionStore,
    existing: Option<&mut Execution>,
    global_repos: bool,
) -> Result<()> {
    let repos_meta: Vec<(RelativePathBuf, String)> = with_repos
        .cx()
        .repos()
        .map(|repo| {
            let display = with_repos.cx().display(repo.path()).to_string();
            let display = if display.is_empty() {
                String::from(".")
            } else {
                display
            };
            (repo.path().to_owned(), display)
        })
        .collect();

    let mut owned_execution = if existing.is_none() && !repos_meta.is_empty() {
        let root = with_repos.cx().paths.root();
        let root = root.canonicalize().unwrap_or_else(|_| root.to_owned());
        let spec = ExecutionSpec::Sync(SyncSpec {
            init_git: opts.init.is_some(),
        });
        let items = repos_meta
            .into_iter()
            .map(|(repo, display)| ExecutionItem::pending(repo, display))
            .collect();
        let exec = Execution::new("Synchronizing repos", root, global_repos, spec, items);
        if let Err(error) = store.save(&exec) {
            tracing::debug!(?error, "Failed to save initial execution plan");
        }
        Some(exec)
    } else {
        None
    };

    let mut execution = existing.or(owned_execution.as_mut());

    with_repos
        .run_async(
            "Synchronizing repos",
            format_args!("sync: {opts:?}"),
            async |cx, repo| {
                let started = Instant::now();
                let result = sync_async(cx, repo, opts).await;
                let duration_ms = started.elapsed().as_millis() as u64;
                Ok((repo.path().to_owned(), duration_ms, result))
            },
            |(repo_path, duration_ms, result)| {
                if let Some(exec) = execution.as_deref_mut() {
                    let (status, error) = match &result {
                        Ok(()) => (ItemStatus::Succeeded, None),
                        Err(err) => (ItemStatus::Failed, Some(format!("{err:#}"))),
                    };
                    exec.record_outcome(
                        &repo_path,
                        status,
                        Vec::new(),
                        Vec::new(),
                        error,
                        duration_ms,
                    );
                }

                result
            },
        )
        .await?;

    if let Some(exec) = execution {
        if let Err(error) = store.save(exec) {
            tracing::warn!(?error, "Failed to save execution plan");
        } else if exec.has_remaining() {
            let (_, failed, pending) = exec.counts();
            tracing::info!(
                "Execution `{}` has {failed} failed, {pending} pending; inspect with `kick execution show {}` or resume with `kick execution --continue`",
                exec.id,
                exec.id
            );
        }
    }

    Ok(())
}

async fn sync_async(cx: &Ctxt<'_>, repo: &Repo, opts: &Opts) -> Result<()> {
    let path = cx.to_path(repo.path());
    let git = Git::new(cx.require_git()?.path.clone());
    let branch = cx.config.branch(repo).map(str::to_owned);
    let url = repo.url().map(|u| u.as_str().to_owned());
    let push_url = repo.push_url();
    let repo_path = repo.path().to_owned();
    let init = opts.init;

    tokio::task::spawn_blocking(move || {
        sync_blocking(path, git, branch, url, push_url, repo_path, init)
    })
    .await
    .context("Sync worker panicked")?
}

fn sync_blocking(
    mut path: PathBuf,
    git: Git,
    branch: Option<String>,
    url: Option<String>,
    push_url: Option<String>,
    repo_path: relative_path::RelativePathBuf,
    init: Option<Kind>,
) -> Result<()> {
    let kind = 'kind: {
        for (dir, kind) in DIRS {
            path.push(dir);
            let exists = path.exists();
            path.pop();

            if exists {
                break 'kind kind;
            }
        }

        if let Some(kind) = init {
            match kind {
                Kind::Git => {
                    let branch = branch.as_deref().context("no branch configured")?;
                    let url = url
                        .as_deref()
                        .with_context(|| anyhow!("{repo_path}: no url configured"))?;

                    let created = !path.is_dir();

                    if created {
                        tracing::info!("creating directory at {}", path.tilde());
                        fs::create_dir_all(&path).with_context(|| path.tilde().to_string())?;
                    }

                    let had_git = path.join(".git").symlink_metadata().is_ok();

                    if let Err(error) = init_git(&git, &path, branch, url, push_url.as_deref()) {
                        // A half-initialized repository would be synced
                        // instead of initialized the next time.
                        if !had_git {
                            remove_init(&path, created);
                        }

                        return Err(error);
                    }

                    tracing::info!("initialized git repository at {}", path.tilde());
                    return Ok(());
                }
            }
        }

        let kinds = DIRS
            .iter()
            .map(|(dir, _)| *dir)
            .collect::<Vec<_>>()
            .join(", ");

        bail!("Unknown repository kind, expected one of: {kinds}");
    };

    match kind {
        Kind::Git => {
            ensure!(!git.is_dirty(&path)?, "repository is dirty");
            let branch = branch.as_deref().context("no branch configured")?;
            git.fetch(&path, "origin", branch)?;
            let rev = git.rev_parse(&path, "FETCH_HEAD")?;
            let head = git.head_ref(&path)?;

            if head
                .as_deref()
                .and_then(|head| head.strip_prefix("refs/heads/"))
                == Some(branch)
            {
                fast_forward_checkout(&git, &path, &rev)?;
            } else {
                update_branch(&git, &path, branch, &rev, head.as_deref())?;
            }

            if let Some(push_url) = push_url.as_deref() {
                set_push_url(&git, &path, push_url)?;
            }

            tracing::info!(?branch, ?rev, "synchronized repo");
        }
    }

    Ok(())
}

/// Initialize a repository in `path` and check out `branch` from `url`.
fn init_git(git: &Git, path: &Path, branch: &str, url: &str, push_url: Option<&str>) -> Result<()> {
    git.init(path)?;
    git.remote_add(path, "origin", url)?;
    git.fetch(path, "origin", branch)?;
    git.force_checkout(path, branch)?;

    if let Some(push_url) = push_url {
        set_push_url(git, path, push_url)?;
    }

    Ok(())
}

fn set_push_url(git: &Git, path: &Path, push_url: &str) -> Result<()> {
    if git.remote_get_push_url(path, "origin")? != push_url {
        git.remote_set_push_url(path, "origin", push_url)?;
    }

    Ok(())
}

/// Remove a repository which was just initialized in `path`, along with the
/// directory itself if it was created for it and nothing else is in it.
fn remove_init(path: &Path, created: bool) {
    let git_dir = path.join(".git");

    if let Err(error) = fs::remove_dir_all(&git_dir)
        && error.kind() != ErrorKind::NotFound
    {
        tracing::warn!("failed to remove {}: {error}", git_dir.tilde());
        return;
    }

    // NB: `remove_dir` refuses to remove a directory which is not empty.
    if created
        && let Err(error) = fs::remove_dir(path)
        && error.kind() != ErrorKind::DirectoryNotEmpty
    {
        tracing::warn!("failed to remove {}: {error}", path.tilde());
    }
}

/// Fast-forward the checked out branch to `rev`.
fn fast_forward_checkout(git: &Git, path: &Path, rev: &str) -> Result<()> {
    let outcome = git.merge_fast_forward(path, rev)?;

    if !outcome.success {
        if !outcome.stdout.is_empty() {
            tracing::error!("stdout:\n{}", outcome.stdout.trim());
        }

        if !outcome.stderr.is_empty() {
            tracing::error!("stderr:\n{}", outcome.stderr.trim());
        }

        bail!("fast-forward merge failed");
    }

    Ok(())
}

/// Fast-forward `branch` while something else is checked out.
fn update_branch(
    git: &Git,
    path: &Path,
    branch: &str,
    rev: &str,
    head: Option<&str>,
) -> Result<()> {
    let checked_out = match head {
        Some(head) => head.strip_prefix("refs/heads/").unwrap_or(head),
        None => "detached HEAD",
    };

    // Like a merge, a branch which is only ahead has nothing to do.
    if git.branch_contains(path, branch, rev)? {
        tracing::info!(?branch, ?checked_out, "branch is already up to date");
        return Ok(());
    }

    git.fetch_branch(path, "origin", branch).with_context(|| {
        anyhow!("failed to fast-forward branch `{branch}`, which is not checked out here")
    })?;

    tracing::info!(
        ?branch,
        ?checked_out,
        "updated branch without checking it out"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::{Path, PathBuf};

    use relative_path::RelativePathBuf;
    use tempfile::TempDir;

    use super::{Kind, sync_blocking};
    use crate::system::Git;
    use crate::worktree::tests::{git, init};

    /// An `origin` which is one commit ahead of the `main` branch of a clone.
    struct Fixture {
        _dir: TempDir,
        origin: PathBuf,
        local: PathBuf,
    }

    impl Fixture {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let origin = dir.path().join("origin");
            let local = dir.path().join("local");

            init(&origin);
            git(
                dir.path(),
                &["clone", "-q", origin.to_str().unwrap(), "local"],
            );
            commit(&origin, "upstream");

            Self {
                _dir: dir,
                origin,
                local,
            }
        }

        fn sync(&self) -> anyhow::Result<()> {
            sync_blocking(
                self.local.clone(),
                Git::new("git".into()),
                Some(String::from("main")),
                None,
                None,
                RelativePathBuf::from("local"),
                None,
            )
        }
    }

    fn sync_init(path: &Path, origin: &Path) -> anyhow::Result<()> {
        sync_blocking(
            path.to_owned(),
            Git::new("git".into()),
            Some(String::from("main")),
            Some(origin.to_str().unwrap().to_owned()),
            None,
            RelativePathBuf::from("new"),
            Some(Kind::Git),
        )
    }

    /// An `origin` with a `main` branch, and one which is missing it.
    fn origins(dir: &Path) -> (PathBuf, PathBuf) {
        let origin = dir.join("origin");
        let broken = dir.join("broken");
        init(&origin);
        git(&origin, &["branch", "-q", "-M", "main"]);
        init(&broken);
        git(&broken, &["branch", "-q", "-M", "other"]);
        (origin, broken)
    }

    fn commit(dir: &Path, message: &str) {
        git(dir, &["commit", "-q", "--allow-empty", "-m", message]);
    }

    fn rev(dir: &Path, rev: &str) -> String {
        Git::new("git".into()).rev_parse(dir, rev).unwrap()
    }

    fn head(dir: &Path) -> Option<String> {
        Git::new("git".into()).head_ref(dir).unwrap()
    }

    #[test]
    fn fast_forwards_checked_out_branch() {
        let f = Fixture::new();

        f.sync().unwrap();

        assert_eq!(head(&f.local).as_deref(), Some("refs/heads/main"));
        assert_eq!(rev(&f.local, "HEAD"), rev(&f.origin, "main"));
    }

    #[test]
    fn leaves_other_branch_checked_out() {
        let f = Fixture::new();
        git(&f.local, &["checkout", "-q", "-b", "feature"]);
        let before = rev(&f.local, "HEAD");

        f.sync().unwrap();

        assert_eq!(head(&f.local).as_deref(), Some("refs/heads/feature"));
        assert_eq!(rev(&f.local, "HEAD"), before);
        assert_eq!(rev(&f.local, "main"), rev(&f.origin, "main"));
    }

    #[test]
    fn leaves_detached_head() {
        let f = Fixture::new();
        git(&f.local, &["checkout", "-q", "--detach"]);
        let before = rev(&f.local, "HEAD");

        f.sync().unwrap();

        assert_eq!(head(&f.local), None);
        assert_eq!(rev(&f.local, "HEAD"), before);
        assert_eq!(rev(&f.local, "main"), rev(&f.origin, "main"));
    }

    #[test]
    fn creates_missing_branch() {
        let f = Fixture::new();
        git(&f.local, &["checkout", "-q", "-b", "feature"]);
        git(&f.local, &["branch", "-q", "-D", "main"]);

        f.sync().unwrap();

        assert_eq!(head(&f.local).as_deref(), Some("refs/heads/feature"));
        assert_eq!(rev(&f.local, "main"), rev(&f.origin, "main"));
    }

    #[test]
    fn refuses_diverged_branch() {
        let f = Fixture::new();
        commit(&f.local, "local");
        let before = rev(&f.local, "main");
        git(&f.local, &["checkout", "-q", "-b", "feature"]);

        let error = format!("{:#}", f.sync().unwrap_err());

        assert!(
            error.contains("failed to fast-forward branch `main`"),
            "{error}"
        );
        assert!(error.contains("non-fast-forward"), "{error}");
        assert_eq!(rev(&f.local, "main"), before);
    }

    #[test]
    fn keeps_branch_which_is_ahead() {
        let f = Fixture::new();
        git(&f.local, &["pull", "-q"]);
        commit(&f.local, "local");
        let before = rev(&f.local, "main");
        git(&f.local, &["checkout", "-q", "-b", "feature"]);

        f.sync().unwrap();

        assert_eq!(rev(&f.local, "main"), before);
    }

    #[test]
    fn refuses_branch_checked_out_in_another_worktree() {
        let f = Fixture::new();
        let before = rev(&f.local, "main");
        git(&f.local, &["checkout", "-q", "-b", "feature"]);
        git(&f.local, &["worktree", "add", "-q", "../other", "main"]);

        let error = format!("{:#}", f.sync().unwrap_err());

        assert!(error.contains("checked out at"), "{error}");
        assert_eq!(rev(&f.local, "main"), before);
    }

    #[test]
    fn fails_when_origin_is_gone() {
        let f = Fixture::new();
        f.sync().unwrap();
        let before = rev(&f.local, "main");
        fs::remove_dir_all(&f.origin).unwrap();

        let error = format!("{:#}", f.sync().unwrap_err());

        assert!(error.contains("git fetch origin main"), "{error}");
        assert!(
            error.contains("does not appear to be a git repository"),
            "{error}"
        );
        assert_eq!(rev(&f.local, "main"), before);
    }

    #[test]
    fn fails_when_branch_is_gone() {
        let f = Fixture::new();
        f.sync().unwrap();
        git(&f.local, &["checkout", "-q", "-b", "feature"]);
        git(&f.local, &["branch", "-q", "-f", "main", "HEAD~1"]);
        let before = rev(&f.local, "main");
        git(&f.origin, &["checkout", "-q", "-b", "other"]);
        git(&f.origin, &["branch", "-q", "-D", "main"]);

        let error = format!("{:#}", f.sync().unwrap_err());

        assert!(error.contains("couldn't find remote ref main"), "{error}");
        assert_eq!(rev(&f.local, "main"), before);
    }

    #[test]
    fn failed_init_can_be_retried() {
        let dir = tempfile::tempdir().unwrap();
        let (origin, broken) = origins(dir.path());
        let path = dir.path().join("new");

        assert!(sync_init(&path, &broken).is_err());
        assert!(!path.exists());

        sync_init(&path, &origin).unwrap();
        assert_eq!(rev(&path, "HEAD"), rev(&origin, "main"));
        assert!(path.join("README").is_file());
    }

    #[test]
    fn failed_init_keeps_existing_directory() {
        let dir = tempfile::tempdir().unwrap();
        let (_, broken) = origins(dir.path());
        let empty = dir.path().join("empty");
        let full = dir.path().join("full");
        fs::create_dir_all(&empty).unwrap();
        fs::create_dir_all(&full).unwrap();
        fs::write(full.join("README"), "mine").unwrap();

        assert!(sync_init(&empty, &broken).is_err());
        assert!(sync_init(&full, &broken).is_err());

        assert!(empty.is_dir());
        assert!(!empty.join(".git").exists());
        assert!(!full.join(".git").exists());
        assert_eq!(fs::read_to_string(full.join("README")).unwrap(), "mine");
    }

    #[test]
    fn init_without_url_creates_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("new");

        let result = sync_blocking(
            path.clone(),
            Git::new("git".into()),
            Some(String::from("main")),
            None,
            None,
            RelativePathBuf::from("new"),
            Some(Kind::Git),
        );

        let error = format!("{:#}", result.unwrap_err());
        assert!(error.contains("no url configured"), "{error}");
        assert!(!path.exists());
    }

    #[test]
    fn failed_checkout_removes_repository() {
        let dir = tempfile::tempdir().unwrap();
        let (origin, _) = origins(dir.path());
        let path = dir.path().join("new");

        // A file name which is too long to be checked out.
        let long = "x".repeat(300);
        let blob = rev(&origin, "HEAD:README");
        let entry = format!("100644,{blob},{long}");
        git(&origin, &["update-index", "--add", "--cacheinfo", &entry]);
        git(&origin, &["commit", "-q", "-m", "long"]);

        assert!(sync_init(&path, &origin).is_err());
        assert!(!path.join(".git").exists());
        assert!(path.join("README").is_file());

        git(&origin, &["update-index", "--force-remove", &long]);
        git(&origin, &["commit", "-q", "-m", "short"]);

        sync_init(&path, &origin).unwrap();
        assert_eq!(rev(&path, "HEAD"), rev(&origin, "main"));
    }
}
