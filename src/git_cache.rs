use std::path::Path;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread;

use anyhow::{Context, Result};
use relative_path::RelativePath;

use crate::ctxt::Paths;
use crate::model::Repo;
use crate::system::{Git, System};
use crate::tui::Progress;

/// Git cache for repository states.
pub(crate) struct GitCache<'repo, 'a> {
    repos: &'repo [Repo],
    paths: Paths<'a>,
    system: &'a System,
    fetch: bool,
    parallelism: usize,
    dirty_init: bool,
    dirty: Vec<&'repo RelativePath>,
    cached_init: bool,
    cached: Vec<&'repo RelativePath>,
    outdated_init: bool,
    outdated: Vec<&'repo RelativePath>,
    unreleased_init: bool,
    unreleased: Vec<&'repo RelativePath>,
}

impl<'repo, 'a> GitCache<'repo, 'a> {
    pub(crate) fn new(
        repos: &'repo [Repo],
        paths: Paths<'a>,
        system: &'a System,
        fetch: bool,
        parallelism: usize,
    ) -> Self {
        Self {
            repos,
            paths,
            system,
            fetch,
            parallelism: parallelism.max(1),
            dirty_init: false,
            dirty: Vec::new(),
            cached_init: false,
            cached: Vec::new(),
            outdated_init: false,
            outdated: Vec::new(),
            unreleased_init: false,
            unreleased: Vec::new(),
        }
    }

    fn evaluate_parallel<F>(
        &self,
        label: &str,
        what: &str,
        check: F,
    ) -> Result<Vec<&'repo RelativePath>>
    where
        F: Fn(&Git, &Path) -> Result<bool> + Sync,
    {
        let git = self
            .system
            .git
            .first()
            .context("no working git command found")?;

        let repo_paths: Vec<&'repo RelativePath> = self.repos.iter().map(|r| r.path()).collect();

        if repo_paths.is_empty() {
            return Ok(Vec::new());
        }

        let progress = Progress::new(label, repo_paths.len());
        let next = AtomicUsize::new(0);
        let failed = AtomicBool::new(false);
        let first_error: Mutex<Option<anyhow::Error>> = Mutex::new(None);
        let matches: Mutex<Vec<bool>> = Mutex::new(vec![false; repo_paths.len()]);

        let workers = self.parallelism.min(repo_paths.len());
        let paths = self.paths;

        thread::scope(|scope| {
            for _ in 0..workers {
                let repo_paths = &repo_paths;
                let progress = &progress;
                let next = &next;
                let failed = &failed;
                let first_error = &first_error;
                let matches = &matches;
                let check = &check;

                scope.spawn(move || {
                    loop {
                        if failed.load(Ordering::Relaxed) {
                            break;
                        }

                        let idx = next.fetch_add(1, Ordering::Relaxed);
                        let Some(&repo_path) = repo_paths.get(idx) else {
                            break;
                        };

                        let display = display_label(paths, repo_path);
                        let task = progress.start_task(display);
                        let path = paths.to_path(repo_path);

                        let result = {
                            let _current = task.enter();
                            check(git, &path).with_context(|| checking(paths, repo_path, what))
                        };

                        match result {
                            Ok(matched) => {
                                if matched {
                                    let mut guard =
                                        matches.lock().unwrap_or_else(|e| e.into_inner());

                                    if let Some(entry) = guard.get_mut(idx) {
                                        *entry = true;
                                    }
                                }
                                task.finish_ok();
                            }
                            Err(err) => {
                                task.finish_err();
                                failed.store(true, Ordering::Relaxed);
                                let mut guard =
                                    first_error.lock().unwrap_or_else(|e| e.into_inner());
                                if guard.is_none() {
                                    *guard = Some(err);
                                }
                                break;
                            }
                        }
                    }
                });
            }
        });

        progress.finish();

        if let Some(err) = first_error.into_inner().unwrap_or_else(|e| e.into_inner()) {
            return Err(err);
        }

        let matched = matches.into_inner().unwrap_or_else(|e| e.into_inner());
        let out = repo_paths
            .into_iter()
            .zip(matched)
            .filter_map(|(path, is_match)| is_match.then_some(path))
            .collect();

        Ok(out)
    }

    pub(crate) fn dirty_set(&mut self) -> Result<&[&'repo RelativePath]> {
        if !self.dirty_init {
            self.dirty = self.evaluate_parallel("checking @dirty", "is dirty", |git, path| {
                git.is_dirty(path)
            })?;
            self.dirty_init = true;
        }

        Ok(&self.dirty)
    }

    pub(crate) fn cached_set(&mut self) -> Result<&[&'repo RelativePath]> {
        if !self.cached_init {
            self.cached =
                self.evaluate_parallel("checking @cached", "has cached changes", |git, path| {
                    git.is_cached(path)
                })?;
            self.cached_init = true;
        }

        Ok(&self.cached)
    }

    pub(crate) fn outdated_set(&mut self) -> Result<&[&'repo RelativePath]> {
        if !self.outdated_init {
            let fetch = self.fetch;
            let label = if fetch {
                "fetching & checking @outdated"
            } else {
                "checking @outdated"
            };

            self.outdated = self.evaluate_parallel(label, "is outdated", |git, path| {
                git.is_outdated(path, fetch)
            })?;
            self.outdated_init = true;
        }

        Ok(&self.outdated)
    }

    pub(crate) fn unreleased_set(&mut self) -> Result<&[&'repo RelativePath]> {
        if !self.unreleased_init {
            let fetch = self.fetch;
            let label = if fetch {
                "fetching & checking @unreleased"
            } else {
                "checking @unreleased"
            };

            self.unreleased = self.evaluate_parallel(label, "is unreleased", |git, path| {
                let Some(describe) = git.describe_tags(path, fetch)? else {
                    tracing::trace!("No tags to describe");
                    return Ok(true);
                };

                if describe.offset.is_none() {
                    tracing::trace!("No offset detected (tag: {})", describe.tag);
                    return Ok(true);
                }

                Ok(false)
            })?;
            self.unreleased_init = true;
        }

        Ok(&self.unreleased)
    }
}

fn display_label(paths: Paths<'_>, path: &RelativePath) -> String {
    let path = paths.display(path).to_string();
    if path.is_empty() {
        String::from(".")
    } else {
        path
    }
}

/// Describe checking a property of the repo at `path`.
fn checking(paths: Paths<'_>, path: &RelativePath, what: &str) -> String {
    let path = display_label(paths, path);
    format!("Checking if repo `{path}` {what}")
}
