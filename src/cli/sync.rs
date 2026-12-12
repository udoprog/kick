use core::str::FromStr;

use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::Instant;

use anyhow::{Context, Result, anyhow, bail, ensure};
use clap::Parser;
use relative_path::RelativePathBuf;

use crate::cli::WithRepos;
use crate::cli::dangerous::{Affected, Dangerous};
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
    /// This overwrites files in a directory which exists without being a
    /// repository, which has to be allowed with `--allow-dangerous`.
    #[clap(long, num_args = 0..=1, default_missing_value = "git")]
    init: Option<Kind>,
    /// Allow `--init` to overwrite files in existing directories, by giving
    /// the phrase which is asked for without this option, like
    /// `overwrite-3-directories`.
    #[arg(long, value_name = "WHAT")]
    allow_dangerous: Option<String>,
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
    allow_dangerous: Option<&str>,
) -> Result<()> {
    let opts = Opts {
        init: spec.init_git.then_some(Kind::Git),
        allow_dangerous: allow_dangerous.map(str::to_owned),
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
    confirm(with_repos.cx(), opts)?;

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

/// Fail if this would overwrite files in a directory which isn't a repository
/// without being allowed to.
fn confirm(cx: &Ctxt<'_>, opts: &Opts) -> Result<()> {
    if opts.init.is_none() {
        return Ok(());
    }

    let mut affected = Vec::new();

    for repo in cx.repos() {
        let path = cx.to_path(repo.path());
        let names = overwritable(&path).with_context(|| path.tilde().to_string())?;

        if !names.is_empty() {
            affected.push(Affected::repo(cx, repo, summarize(&names)));
        }
    }

    let count = affected.len();

    let action = if count == 1 {
        String::from("overwrite files in 1 directory which is not a repository")
    } else {
        format!("overwrite files in {count} directories which are not repositories")
    };

    let dangerous = Dangerous {
        action,
        phrase: format!("overwrite-{count}-directories"),
        threshold: 0,
        affected,
    };

    dangerous.check(opts.allow_dangerous.as_deref())
}

/// The sorted names of what is in the directory `path`, if initializing a
/// repository there could overwrite it.
fn overwritable(path: &Path) -> Result<Vec<String>> {
    match fs::metadata(path) {
        Ok(m) if m.is_dir() => {}
        // Nothing can be cloned into something else, so it's left alone.
        Ok(..) => return Ok(Vec::new()),
        Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
            return Ok(Vec::new());
        }
        Err(e) => return Err(e.into()),
    }

    if find_kind(path)?.is_some() {
        return Ok(Vec::new());
    }

    let mut names = Vec::new();

    for entry in fs::read_dir(path)? {
        names.push(entry?.file_name().to_string_lossy().into_owned());
    }

    names.sort();
    Ok(names)
}

fn summarize(names: &[String]) -> Vec<String> {
    const SHOWN: usize = 3;

    let mut details = names
        .iter()
        .take(SHOWN)
        .map(|name| format!("`{name}`"))
        .collect::<Vec<_>>();

    let more = names.len().saturating_sub(SHOWN);

    if more > 0 {
        details.push(format!("{more} more"));
    }

    details
}

/// The kind of repository which is in `path`, if any.
fn find_kind(path: &Path) -> Result<Option<Kind>> {
    for &(dir, kind) in DIRS {
        let path = path.join(dir);

        if path
            .try_exists()
            .with_context(|| path.tilde().to_string())?
        {
            return Ok(Some(kind));
        }
    }

    Ok(None)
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
    path: PathBuf,
    git: Git,
    branch: Option<String>,
    url: Option<String>,
    push_url: Option<String>,
    repo_path: relative_path::RelativePathBuf,
    init: Option<Kind>,
) -> Result<()> {
    let kind = 'kind: {
        if let Some(kind) = find_kind(&path)? {
            break 'kind kind;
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
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;

    use anyhow::Result;
    use clap::Parser;
    use relative_path::RelativePathBuf;
    use tempfile::TempDir;

    use super::{Kind, Opts, sync_blocking};
    use crate::cli::WithRepos;
    use crate::config::{self, Distribution, Os};
    use crate::ctxt::{Ctxt, Paths};
    use crate::env::Env;
    use crate::execution::{Execution, ExecutionStore, ItemStatus};
    use crate::model::{Repo, RepoSource};
    use crate::overlay::Overlay;
    use crate::repo_sets::RepoSets;
    use crate::system::{Git, System};
    use crate::templates::Templating;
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

    /// A root where each repo is cloned from the same origin.
    struct Root {
        _dir: TempDir,
        origin: PathBuf,
        broken: PathBuf,
        root: PathBuf,
        store: ExecutionStore,
    }

    impl Root {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let (origin, broken) = origins(dir.path());
            let root = dir.path().join("root");
            fs::create_dir_all(&root).unwrap();
            fs::write(root.join("Kick.toml"), "branch = \"main\"\n").unwrap();
            let store = ExecutionStore::new(Some(dir.path()), dir.path());

            Self {
                _dir: dir,
                origin,
                broken,
                root,
                store,
            }
        }

        fn repo_from(&self, name: &str, origin: &Path, source: RepoSource) -> Repo {
            let url = format!("file://{}", origin.to_str().unwrap());
            Repo::new([source], name.into(), Some(url.parse().unwrap()))
        }

        fn repo(&self, name: &str) -> Repo {
            self.repo_from(name, &self.origin, RepoSource::Config(name.into()))
        }

        fn broken(&self, name: &str) -> Repo {
            self.repo_from(name, &self.broken, RepoSource::Config(name.into()))
        }

        /// A directory which isn't a repository, with a file of its own and
        /// one which is also in the origin.
        fn fill(&self, name: &str) {
            let path = self.root.join(name);
            fs::create_dir_all(&path).unwrap();
            fs::write(path.join("README"), "mine").unwrap();
            fs::write(path.join("notes"), "mine").unwrap();
        }

        fn readme(&self, name: &str) -> String {
            fs::read_to_string(self.root.join(name).join("README")).unwrap()
        }

        fn is_untouched(&self, name: &str) -> bool {
            self.readme(name) == "mine" && !self.root.join(name).join(".git").exists()
        }

        fn run(
            &self,
            repos: &[Repo],
            f: impl AsyncFnOnce(&mut WithRepos<'_>) -> Result<()>,
        ) -> Result<()> {
            let templating = Templating::new().unwrap();
            let defaults = config::defaults();

            let paths = Paths {
                root: &self.root,
                current: None,
                config: None,
                cache: None,
                redirect: None,
                home: Some(&self.root),
            };

            let loaded = config::load_all_with(paths, &templating, &defaults, None);
            assert!(loaded.errors.is_empty(), "{:?}", loaded.errors);

            let dir = tempfile::tempdir().unwrap();
            let mut sets =
                RepoSets::new(dir.path().join("sets"), dir.path().join("tmp-sets")).unwrap();

            let mut system = System::default();
            system.git.push(Git::new("git".into()));

            let cx = Ctxt {
                term: Arc::new(AtomicBool::new(false)),
                system: &system,
                git_credentials: &None,
                os: Os::Linux,
                dist: Distribution::Other,
                paths,
                config: &loaded.config,
                repos,
                rustc_version: None,
                warnings: std::sync::Mutex::new(Vec::new()),
                changes: std::sync::Mutex::new(Vec::new()),
                sets: &mut sets,
                env: &Env::new(),
                overlay: Overlay::new(),
            };

            let mut with_repos = WithRepos::new(cx, 1);

            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(f(&mut with_repos))
        }

        fn sync(&self, repos: &[Repo], args: &[&str]) -> Result<()> {
            let opts = Opts::try_parse_from(["sync"].iter().chain(args)).unwrap();
            self.run(repos, async |r| {
                super::entry(r, &opts, &self.store, false).await
            })
        }

        fn refused(&self, repos: &[Repo], args: &[&str]) -> String {
            format!("{:#}", self.sync(repos, args).unwrap_err())
        }

        fn latest(&self) -> Execution {
            self.store.load_latest().unwrap().unwrap()
        }

        fn stored(&self) -> Vec<u8> {
            fs::read(self.store.path(&self.latest().id)).unwrap()
        }

        /// Continue the latest execution over `repos`.
        fn resume(&self, repos: &[Repo], allow: Option<&str>) -> Result<()> {
            let mut execution = self.latest();
            let remaining = execution.remaining_repos();

            for repo in repos {
                if !remaining.iter().any(|path| path == repo.path()) {
                    repo.disable();
                }
            }

            self.run(repos, async |r| {
                crate::cli::execution::continue_execution(r, &self.store, &mut execution, allow)
                    .await
            })
        }
    }

    #[test]
    fn init_into_missing_or_empty_directory_never_asks() {
        let r = Root::new();
        fs::create_dir_all(r.root.join("empty")).unwrap();

        r.sync(&[r.repo("missing"), r.repo("empty")], &["--init"])
            .unwrap();

        assert_eq!(r.readme("missing"), "hello");
        assert_eq!(r.readme("empty"), "hello");
        assert!(!r.latest().has_remaining());

        // They are repositories by now.
        r.sync(&[r.repo("missing"), r.repo("empty")], &["--init"])
            .unwrap();
        assert!(!r.latest().has_remaining());
    }

    #[test]
    fn sync_without_init_never_asks() {
        let r = Root::new();
        r.fill("full");

        r.sync(&[r.repo("full")], &[]).unwrap();

        assert_eq!(r.latest().counts(), (0, 1, 0));
        assert!(r.is_untouched("full"));
    }

    #[test]
    fn overwriting_needs_exact_phrase() {
        let r = Root::new();
        r.fill("full");

        let repos = || [r.repo("missing"), r.repo("full")];

        assert_eq!(
            r.refused(&repos(), &["--init"]),
            "Refusing to overwrite files in 1 directory which is not a repository:\n  \
             ~/full: `README`, `notes`\n\
             Pass `--allow-dangerous overwrite-1-directories` to go ahead"
        );

        for wrong in ["overwrite-2-directories", "overwrite", ""] {
            let error = r.refused(&repos(), &["--init", "--allow-dangerous", wrong]);
            assert!(error.contains("is not the phrase needed"), "{error}");
        }

        assert!(r.is_untouched("full"));
        assert!(!r.root.join("missing").exists());
        assert!(r.store.list_ids().unwrap().is_empty());

        let allow = ["--init", "--allow-dangerous", "overwrite-1-directories"];
        r.sync(&repos(), &allow).unwrap();

        assert_eq!(r.readme("full"), "hello");
        assert_eq!(r.readme("missing"), "hello");
        assert_eq!(
            fs::read_to_string(r.root.join("full/notes")).unwrap(),
            "mine"
        );
    }

    #[test]
    fn refusal_lists_selected_directories() {
        let r = Root::new();

        for name in ["alpha", "beta", "gamma"] {
            r.fill(name);
        }

        for name in ["a", "b"] {
            fs::write(r.root.join("beta").join(name), "mine").unwrap();
        }

        let source = RepoSource::Discovered(String::from("~/src"));
        let gamma = r.repo("gamma");
        gamma.disable();

        let repos = [
            r.repo("alpha"),
            r.repo_from("beta", &r.origin, source),
            gamma,
        ];

        assert_eq!(
            r.refused(&repos, &["--init"]),
            "Refusing to overwrite files in 2 directories which are not repositories:\n  \
             ~/alpha: `README`, `notes`\n  \
             ~/beta (found through `discover`): `README`, `a`, `b`, 1 more\n\
             Pass `--allow-dangerous overwrite-2-directories` to go ahead"
        );
    }

    #[cfg(unix)]
    #[test]
    fn unreadable_directory_is_an_error() {
        use std::os::unix::fs::PermissionsExt;

        let r = Root::new();
        r.fill("full");
        let path = r.root.join("full");

        // Without the execute bit `.git` can't be looked up, and without the
        // read bit the directory can't be listed.
        for mode in [0o600, 0o300] {
            fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();

            // Permissions don't apply to root.
            let applies = fs::read_dir(&path).is_err() || path.join("README").metadata().is_err();
            let result = r.sync(&[r.repo("missing"), r.repo("full")], &["--init"]);

            fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();

            if applies {
                let error = format!("{:#}", result.unwrap_err());
                assert!(error.contains("Permission denied"), "{error}");
            }

            assert!(r.is_untouched("full"));
            assert!(!r.root.join("missing").exists());
        }
    }

    #[test]
    fn continuing_needs_phrase_for_remaining_repos() {
        let r = Root::new();

        let broken = [r.repo("done"), r.broken("alpha"), r.broken("beta")];
        r.sync(&broken, &["--init"]).unwrap();
        assert_eq!(r.latest().counts(), (1, 2, 0));

        // One which is complete isn't repeated, so it doesn't count.
        fs::remove_dir_all(r.root.join("done")).unwrap();
        r.fill("done");
        r.fill("alpha");

        let repos = || [r.repo("done"), r.repo("alpha"), r.repo("beta")];
        let before = r.stored();

        for allow in [None, Some("overwrite-2-directories")] {
            let error = format!("{:#}", r.resume(&repos(), allow).unwrap_err());
            assert!(error.contains("~/alpha: `README`, `notes`\n"), "{error}");
            assert!(!error.contains("done"), "{error}");
            assert!(
                error.ends_with("Pass `--allow-dangerous overwrite-1-directories` to go ahead"),
                "{error}"
            );
        }

        assert_eq!(r.stored(), before);
        assert!(r.is_untouched("alpha"));
        assert!(!r.root.join("beta").exists());

        r.resume(&repos(), Some("overwrite-1-directories")).unwrap();

        assert_eq!(r.latest().counts(), (3, 0, 0));
        assert_eq!(r.readme("alpha"), "hello");
        assert_eq!(r.readme("beta"), "hello");
        assert!(r.is_untouched("done"));
    }

    #[test]
    fn phrase_is_not_stored_with_execution() {
        let r = Root::new();
        r.fill("full");

        let allow = ["--init", "--allow-dangerous", "overwrite-1-directories"];
        r.sync(&[r.broken("full")], &allow).unwrap();

        let execution = r.latest();
        assert_eq!(execution.items[0].status, ItemStatus::Failed);
        assert!(!format!("{execution:?}").contains("overwrite-1"));

        assert!(r.resume(&[r.repo("full")], None).is_err());
        assert!(r.is_untouched("full"));
    }
}
