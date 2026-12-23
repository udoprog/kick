use core::fmt;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;

use crate::ctxt::Ctxt;
use crate::error::Result;
use crate::model::Repo;
use crate::repo_sets::{RepoSet, RepoSets};
use crate::terminal;

use fanfare::{Group, Scope};
use futures_util::stream::StreamExt;
use relative_path::RelativePath;
use tracing::Instrument;

/// How the repo at `path` is named to the user.
pub(super) fn repo_label(cx: &Ctxt<'_>, path: &RelativePath) -> String {
    let display = cx.display(path).to_string();
    if display.is_empty() {
        String::from(".")
    } else {
        display
    }
}

/// The group of the tasks of a command over `total` repos, if there are any.
fn group(scope: &Scope, what: impl fmt::Display, total: usize) -> Option<Group> {
    (total > 0).then(|| scope.group(what, total))
}

/// What to do with the changes a repo staged before its command failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OnError {
    /// Drop them, since they can be half of what the command does.
    Drop,
    /// Keep them, for a command whose changes each stand by themselves.
    Keep,
}

/// Merge what a repo staged in `fork` into `cx`, unless its command failed
/// and `on_error` says to drop it.
fn finish<'repo>(
    cx: &Ctxt<'repo>,
    fork: Ctxt<'repo>,
    repo: &Repo,
    on_error: OnError,
    result: Result<()>,
) -> Result<()> {
    let Err(error) = result else {
        return cx.merge(fork);
    };

    let label = repo_label(cx, repo.path());

    match on_error {
        OnError::Drop => {
            let dropped = cx.discard(fork);

            if dropped > 0 {
                let s = if dropped == 1 { "" } else { "s" };
                tracing::warn!("{label}: Dropped {dropped} staged change{s} since the repo failed");
            }
        }
        OnError::Keep => {
            if let Err(error) = cx.merge(fork) {
                tracing::warn!("{label}: {}", error.display_chain());
            }
        }
    }

    Err(error)
}

/// Run over repos asynchronously in parallel with live TUI progress and a
/// reporting callback invoked as each repo completes.
async fn with_repos_async<'repo, T>(
    scope: &Scope,
    cx: &Ctxt<'repo>,
    sets: &mut RepoSets,
    what: impl fmt::Display,
    hint: impl fmt::Display,
    parallelism: usize,
    f: impl AsyncFn(&Scope, &Ctxt<'repo>, &'repo Repo) -> Result<T>,
    mut report_fn: impl FnMut(T) -> Result<()>,
) -> Result<()> {
    let mut good = RepoSet::default();
    let mut bad = RepoSet::default();

    let total = cx.repos().count();
    let parallelism = parallelism.max(1);
    let group = group(scope, &what, total);

    if let Some(group) = &group {
        let (what, f) = (&what, &f);

        let mut futures = futures_util::stream::FuturesUnordered::new();
        let mut count = 0usize;

        let mut it = cx.repos();

        loop {
            let done = cx.is_terminated();

            while !done && count < parallelism {
                let Some(repo) = it.next() else {
                    break;
                };

                let label = repo_label(cx, repo.path());
                let span = ::tracing::info_span!(
                    "repo",
                    sources = repo.sources().to_string(),
                    path = label.as_str()
                );

                let task = group.task(label);

                futures.push(async move {
                    tracing::trace!("Running `{what}`");
                    let fork = cx.fork();
                    let result = f(&task, &fork, repo).instrument(span.clone()).await;
                    (result, fork, repo, span, task)
                });

                count = count.saturating_add(1);
            }

            let Some((result, fork, repo, span, task)) = futures.next().await else {
                break;
            };

            count = count.saturating_sub(1);

            let _span = span.enter();

            let result = match result {
                Ok(report) => {
                    let _terminal = scope.interactive();
                    report_fn(report)
                }
                Err(error) => Err(error),
            };

            match finish(cx, fork, repo, OnError::Drop, result) {
                Ok(()) => {
                    task.ok();
                    repo.set_success();
                    good.insert(repo);
                }
                Err(error) => {
                    task.fail_with(&error);

                    repo.set_error();
                    bad.insert(repo);
                }
            }
        }

        for repo in it {
            repo.set_error();
            bad.insert(repo);
        }
    }

    sets.save_temporary("good", good, &hint);
    sets.save_temporary("bad", bad, &hint);
    Ok(())
}

/// Run over repos sequentially with an async body (used when interactive stdio
/// or single-repo streaming is needed), each as a task of its own.
async fn with_repos_direct_async<'repo>(
    scope: &Scope,
    cx: &Ctxt<'repo>,
    sets: &mut RepoSets,
    what: impl fmt::Display,
    hint: impl fmt::Display,
    mut f: impl AsyncFnMut(&Scope, &Ctxt<'repo>, &'repo Repo) -> Result<()>,
) -> Result<()> {
    let mut good = RepoSet::default();
    let mut bad = RepoSet::default();

    let group = group(scope, &what, cx.repos().count());

    let mut it = cx.repos();

    loop {
        if cx.is_terminated() {
            break;
        }

        let Some(group) = &group else {
            break;
        };

        let Some(repo) = it.next() else {
            break;
        };

        let label = repo_label(cx, repo.path());
        let span = tracing::info_span!(
            "repo",
            sources = repo.sources().to_string(),
            path = label.as_str()
        );

        let task = group.task(label);

        tracing::trace!("Running `{what}`");
        let fork = cx.fork();
        let result = f(&task, &fork, repo).instrument(span.clone()).await;

        let _span = span.enter();
        let result = finish(cx, fork, repo, OnError::Drop, result);

        if let Err(error) = result {
            task.fail_with(&error);

            repo.set_error();
            bad.insert(repo);
        } else {
            task.ok();
            repo.set_success();
            good.insert(repo);
        }
    }

    for repo in it {
        repo.set_error();
        bad.insert(repo);
    }

    sets.save_temporary("good", good, &hint);
    sets.save_temporary("bad", bad, &hint);

    Ok(())
}

/// Run over repos in parallel across up to `parallelism` worker threads with
/// live TUI progress.
fn with_repos<'repo>(
    scope: &Scope,
    cx: &Ctxt<'repo>,
    sets: &mut RepoSets,
    what: impl fmt::Display + Sync,
    hint: impl fmt::Display,
    parallelism: usize,
    on_error: OnError,
    f: impl Fn(&Scope, &Ctxt<'repo>, &'repo Repo) -> Result<()> + Sync,
) -> Result<()> {
    let repos: Vec<&'repo Repo> = cx.repos().collect();
    let total = repos.len();

    if total == 0 {
        sets.save_temporary("good", RepoSet::default(), &hint);
        sets.save_temporary("bad", RepoSet::default(), &hint);
        return Ok(());
    }

    let workers = parallelism.max(1).min(total);
    let group = scope.group(&what, total);

    let good = Mutex::new(RepoSet::default());
    let bad = Mutex::new(RepoSet::default());
    let next = AtomicUsize::new(0);

    {
        let what = &what;
        let f = &f;
        let group = &group;
        let repos = &repos;
        let good = &good;
        let bad = &bad;
        let next = &next;

        thread::scope(|threads| {
            for _ in 0..workers {
                threads.spawn(terminal::thread(scope, move || {
                    loop {
                        if cx.is_terminated() {
                            break;
                        }

                        let idx = next.fetch_add(1, Ordering::Relaxed);
                        let Some(&repo) = repos.get(idx) else {
                            break;
                        };

                        let label = repo_label(cx, repo.path());
                        let span = tracing::info_span!(
                            "repo",
                            sources = repo.sources().to_string(),
                            path = label.as_str()
                        );
                        let _span = span.enter();

                        let task = group.task(label);

                        tracing::trace!("Running `{what}`");
                        let fork = cx.fork();
                        let result = f(&task, &fork, repo);
                        let result = finish(cx, fork, repo, on_error, result);

                        if let Err(error) = result {
                            task.fail_with(&error);

                            repo.set_error();
                            bad.lock().unwrap_or_else(|e| e.into_inner()).insert(repo);
                        } else {
                            task.ok();
                            repo.set_success();
                            good.lock().unwrap_or_else(|e| e.into_inner()).insert(repo);
                        }
                    }
                }));
            }
        });
    }

    drop(group);

    let mut good = good.into_inner().unwrap_or_else(|e| e.into_inner());
    let mut bad = bad.into_inner().unwrap_or_else(|e| e.into_inner());

    // Any repos not reached due to termination are recorded in `bad`.
    let reached = next.load(Ordering::Relaxed).min(total);
    for &repo in repos.get(reached..).unwrap_or_default() {
        repo.set_error();
        bad.insert(repo);
    }

    // Silence unused mut warning if no repos were skipped.
    let _ = &mut good;

    sets.save_temporary("good", good, &hint);
    sets.save_temporary("bad", bad, &hint);

    Ok(())
}

pub(crate) struct WithRepos<'repo> {
    pub(crate) cx: Ctxt<'repo>,
    pub(crate) sets: &'repo mut RepoSets,
    parallelism: usize,
    /// What the command is shown in, the application's.
    scope: Scope,
}

impl<'repo> WithRepos<'repo> {
    #[inline]
    pub(crate) fn new(
        scope: &Scope,
        cx: Ctxt<'repo>,
        sets: &'repo mut RepoSets,
        parallelism: usize,
    ) -> Self {
        Self {
            cx,
            sets,
            parallelism,
            scope: scope.clone(),
        }
    }

    /// What the command is shown in, outside of the task of any repo.
    #[inline]
    pub(crate) fn scope(&self) -> &Scope {
        &self.scope
    }
}

impl<'repo> WithRepos<'repo> {
    #[inline]
    pub(crate) fn cx(&self) -> &Ctxt<'repo> {
        &self.cx
    }

    #[inline]
    pub(crate) fn into_cx(self) -> Ctxt<'repo> {
        self.cx
    }

    /// Run over repos in parallel.
    ///
    /// What a repo stages is dropped if `f` fails for it.
    #[inline]
    pub(crate) fn run(
        &mut self,
        what: impl fmt::Display + Sync,
        hint: impl fmt::Display,
        f: impl Fn(&Scope, &Ctxt<'repo>, &'repo Repo) -> Result<()> + Sync,
    ) -> Result<()> {
        self.run_with(what, hint, OnError::Drop, f)
    }

    /// Like [`WithRepos::run`], but keeps what a repo staged before `f`
    /// failed for it.
    #[inline]
    pub(crate) fn run_keeping(
        &mut self,
        what: impl fmt::Display + Sync,
        hint: impl fmt::Display,
        f: impl Fn(&Scope, &Ctxt<'repo>, &'repo Repo) -> Result<()> + Sync,
    ) -> Result<()> {
        self.run_with(what, hint, OnError::Keep, f)
    }

    fn run_with(
        &mut self,
        what: impl fmt::Display + Sync,
        hint: impl fmt::Display,
        on_error: OnError,
        f: impl Fn(&Scope, &Ctxt<'repo>, &'repo Repo) -> Result<()> + Sync,
    ) -> Result<()> {
        with_repos(
            &self.scope,
            &self.cx,
            self.sets,
            what,
            hint,
            self.parallelism,
            on_error,
            f,
        )
    }

    /// Hide secrets in what is run, since it might be a command which was given
    /// one.
    fn hide(&self, what: impl fmt::Display, hint: impl fmt::Display) -> (String, String) {
        let secrets = self.cx.secrets();
        let hide = |text: String| secrets.hide(&text).into_owned();
        (hide(what.to_string()), hide(hint.to_string()))
    }

    #[inline]
    pub(crate) async fn run_direct_async(
        &mut self,
        what: impl fmt::Display,
        hint: impl fmt::Display,
        f: impl AsyncFnMut(&Scope, &Ctxt<'repo>, &'repo Repo) -> Result<()>,
    ) -> Result<()> {
        let (what, hint) = self.hide(what, hint);
        with_repos_direct_async(&self.scope, &self.cx, self.sets, what, hint, f).await
    }

    #[inline]
    pub(crate) async fn run_async<T>(
        &mut self,
        what: impl fmt::Display,
        hint: impl fmt::Display,
        f: impl AsyncFn(&Scope, &Ctxt<'repo>, &'repo Repo) -> Result<T>,
        report: impl FnMut(T) -> Result<()>,
    ) -> Result<()> {
        let (what, hint) = self.hide(what, hint);

        with_repos_async(
            &self.scope,
            &self.cx,
            self.sets,
            what,
            hint,
            self.parallelism,
            f,
            report,
        )
        .await
    }
}
