use core::str::FromStr;

use std::fs;
use std::path::PathBuf;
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
            if !path.is_dir() {
                tracing::info!("creating directory at {}", path.tilde());
                fs::create_dir_all(&path).with_context(|| path.tilde().to_string())?;
            }

            match kind {
                Kind::Git => {
                    let branch = branch.as_deref().context("no branch configured")?;

                    git.init(&path)?;
                    let url = url
                        .as_deref()
                        .with_context(|| anyhow!("{repo_path}: no url configured"))?;
                    git.remote_add(&path, "origin", url)?;
                    git.fetch(&path, "origin", branch)?;
                    git.force_checkout(&path, branch)?;

                    if let Some(push_url) = push_url.as_deref()
                        && git.remote_get_push_url(&path, "origin")? != push_url
                    {
                        git.remote_set_push_url(&path, "origin", push_url)?;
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
            let outcome = git.merge_fast_forward(&path, &rev)?;

            if !outcome.success {
                if !outcome.stdout.is_empty() {
                    tracing::error!("stdout:\n{}", outcome.stdout.trim());
                }

                if !outcome.stderr.is_empty() {
                    tracing::error!("stderr:\n{}", outcome.stderr.trim());
                }

                bail!("fast-forward merge failed");
            }

            if let Some(push_url) = push_url.as_deref()
                && git.remote_get_push_url(&path, "origin")? != push_url
            {
                git.remote_set_push_url(&path, "origin", push_url)?;
            }

            tracing::info!(?branch, ?rev, "synchronized repo");
        }
    }

    Ok(())
}
