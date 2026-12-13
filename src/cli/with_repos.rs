use core::fmt;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;

use crate::ctxt::Ctxt;
use crate::model::Repo;
use crate::tui::Progress;

use anyhow::Result;
use futures_util::stream::StreamExt;
use relative_path::RelativePath;
use tracing::Instrument;

/// Marker error indicating that the failure has already been rendered cleanly
/// to the user, so `WithRepos` should record the repo as failed without logging
/// a duplicate `ERROR` line.
#[derive(Debug)]
pub(crate) struct ReportedError(String);

impl ReportedError {
    pub(crate) fn new(message: impl Into<String>) -> Self {
        Self(message.into())
    }
}

impl fmt::Display for ReportedError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ReportedError {}

fn log_repo_error(error: &anyhow::Error) {
    if error.downcast_ref::<ReportedError>().is_some()
        || error
            .chain()
            .any(|e| e.downcast_ref::<crate::error::Error>().is_some_and(crate::error::Error::is_reported))
    {
        tracing::debug!("{error}");
        return;
    }

    tracing::error!("{error}");

    for cause in error.chain().skip(1) {
        tracing::error!("Caused by: {cause}");
    }
}

/// How the repo at `path` is named to the user.
pub(super) fn repo_label(cx: &Ctxt<'_>, path: &RelativePath) -> String {
    let display = cx.display(path).to_string();
    if display.is_empty() {
        String::from(".")
    } else {
        display
    }
}

fn align(progress: &Progress, cx: &Ctxt<'_>) {
    let labels = cx
        .repos()
        .map(|repo| repo_label(cx, repo.path()))
        .collect::<Vec<_>>();

    progress.align(labels.iter().map(String::as_str));
}

/// Run over repos asynchronously in parallel with live TUI progress and a
/// reporting callback invoked as each repo completes.
async fn with_repos_async<'repo, T>(
    cx: &mut Ctxt<'repo>,
    what: impl fmt::Display,
    hint: impl fmt::Display,
    parallelism: usize,
    f: impl AsyncFn(&Ctxt<'repo>, &'repo Repo) -> Result<T>,
    mut report_fn: impl FnMut(T) -> Result<()>,
) -> Result<()> {
    let mut good = crate::repo_sets::RepoSet::default();
    let mut bad = crate::repo_sets::RepoSet::default();

    let total = cx.repos().count();
    let parallelism = parallelism.max(1);
    let progress = Progress::new(what.to_string(), total);
    align(&progress, cx);

    {
        let (cx, what, f, progress) = (&*cx, &what, &f, &progress);

        let mut futures = futures_util::stream::FuturesUnordered::new();
        let mut count = 0;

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

                let task = progress.start_task(label);

                futures.push(async move {
                    tracing::trace!("Running `{what}`");
                    let result = task.scope(f(cx, repo).instrument(span.clone())).await;
                    (result, repo, span, task)
                });

                count += 1;
            }

            let Some((result, repo, span, task)) = futures.next().await else {
                break;
            };

            count -= 1;

            let _span = span.enter();

            let result = match result {
                Ok(report) => progress.suspend(|| report_fn(report)),
                Err(error) => Err(error),
            };

            match result {
                Ok(()) => {
                    task.finish_ok();
                    repo.set_success();
                    good.insert(repo);
                }
                Err(error) => {
                    task.finish_err();
                    log_repo_error(&error);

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

    progress.finish();

    cx.sets.save_temporary("good", good, &hint);
    cx.sets.save_temporary("bad", bad, &hint);
    Ok(())
}

/// Run over repos sequentially with an async body (used when interactive stdio
/// or single-repo streaming is needed), each as a task of its own.
async fn with_repos_direct_async<'repo, T>(
    cx: &mut Ctxt<'repo>,
    what: impl fmt::Display,
    hint: impl fmt::Display,
    mut f: impl AsyncFnMut(&Ctxt<'repo>, &'repo Repo) -> Result<T>,
) -> Result<()> {
    let mut good = crate::repo_sets::RepoSet::default();
    let mut bad = crate::repo_sets::RepoSet::default();

    let progress = Progress::new(what.to_string(), cx.repos().count());
    align(&progress, cx);

    let mut it = cx.repos();

    loop {
        if cx.is_terminated() {
            break;
        }

        let Some(repo) = it.next() else {
            break;
        };

        let label = repo_label(cx, repo.path());
        let span = tracing::info_span!(
            "repo",
            sources = repo.sources().to_string(),
            path = label.as_str()
        );

        let task = progress.start_task(label);

        tracing::trace!("Running `{what}`");
        let result = task.scope(f(cx, repo).instrument(span.clone())).await;

        let _span = span.enter();

        if let Err(error) = result {
            task.finish_err();
            log_repo_error(&error);

            repo.set_error();
            bad.insert(repo);
        } else {
            task.finish_ok();
            repo.set_success();
            good.insert(repo);
        }
    }

    for repo in it {
        repo.set_error();
        bad.insert(repo);
    }

    progress.finish();

    cx.sets.save_temporary("good", good, &hint);
    cx.sets.save_temporary("bad", bad, &hint);

    Ok(())
}

/// Run over repos in parallel across up to `parallelism` worker threads with
/// live TUI progress.
fn with_repos<'repo, T>(
    cx: &mut Ctxt<'repo>,
    what: impl fmt::Display + Sync,
    hint: impl fmt::Display,
    parallelism: usize,
    f: impl Fn(&Ctxt<'repo>, &'repo Repo) -> Result<T> + Sync,
) -> Result<()> {
    let repos: Vec<&'repo Repo> = cx.repos().collect();
    let total = repos.len();

    if total == 0 {
        cx.sets
            .save_temporary("good", crate::repo_sets::RepoSet::default(), &hint);
        cx.sets
            .save_temporary("bad", crate::repo_sets::RepoSet::default(), &hint);
        return Ok(());
    }

    let workers = parallelism.max(1).min(total);
    let progress = Progress::new(what.to_string(), total);
    align(&progress, cx);

    let good = Mutex::new(crate::repo_sets::RepoSet::default());
    let bad = Mutex::new(crate::repo_sets::RepoSet::default());
    let next = AtomicUsize::new(0);

    {
        let cx = &*cx;
        let what = &what;
        let f = &f;
        let progress = &progress;
        let repos = &repos;
        let good = &good;
        let bad = &bad;
        let next = &next;

        thread::scope(|scope| {
            for _ in 0..workers {
                scope.spawn(move || {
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

                        let task = progress.start_task(label);
                        let _task_scope = task.enter();

                        tracing::trace!("Running `{what}`");
                        let result = f(cx, repo);

                        if let Err(error) = result {
                            task.finish_err();
                            log_repo_error(&error);

                            repo.set_error();
                            bad.lock().unwrap_or_else(|e| e.into_inner()).insert(repo);
                        } else {
                            task.finish_ok();
                            repo.set_success();
                            good.lock().unwrap_or_else(|e| e.into_inner()).insert(repo);
                        }
                    }
                });
            }
        });
    }

    progress.finish();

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

    cx.sets.save_temporary("good", good, &hint);
    cx.sets.save_temporary("bad", bad, &hint);

    Ok(())
}

pub(crate) struct WithRepos<'repo> {
    pub(crate) cx: Ctxt<'repo>,
    parallelism: usize,
}

impl<'repo> WithRepos<'repo> {
    #[inline]
    pub(crate) fn new(cx: Ctxt<'repo>, parallelism: usize) -> Self {
        Self { cx, parallelism }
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

    #[inline]
    pub(crate) fn run(
        &mut self,
        what: impl fmt::Display + Sync,
        hint: impl fmt::Display,
        f: impl Fn(&Ctxt<'repo>, &'repo Repo) -> Result<()> + Sync,
    ) -> Result<()> {
        with_repos(&mut self.cx, what, hint, self.parallelism, f)
    }

    #[inline]
    pub(crate) async fn run_direct_async(
        &mut self,
        what: impl fmt::Display,
        hint: impl fmt::Display,
        f: impl AsyncFnMut(&Ctxt<'repo>, &'repo Repo) -> Result<()>,
    ) -> Result<()> {
        with_repos_direct_async(&mut self.cx, what, hint, f).await
    }

    #[inline]
    pub(crate) async fn run_async<T>(
        &mut self,
        what: impl fmt::Display,
        hint: impl fmt::Display,
        f: impl AsyncFn(&Ctxt<'repo>, &'repo Repo) -> Result<T>,
        report: impl FnMut(T) -> Result<()>,
    ) -> Result<()> {
        with_repos_async(&mut self.cx, what, hint, self.parallelism, f, report).await
    }
}
