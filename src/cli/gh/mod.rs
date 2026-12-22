mod logs;
mod release;
mod status;
mod trigger;
mod workflows;

#[cfg(test)]
mod tests;

use std::collections::BTreeMap;

use crate::error::Result;
use clap::{Parser, Subcommand};

use crate::cli::WithRepos;
use crate::cli::dangerous::{Affected, Dangerous};
use crate::ctxt::Ctxt;
use crate::model::{Repo, RepoPath};

#[derive(Debug, Parser)]
pub(crate) struct Opts {
    /// Command to use.
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand, Debug)]
enum Command {
    /// Get the latest run of every workflow.
    ///
    /// Lists each workflow file in `.github/workflows`, plus any workflow
    /// configured in `Kick.toml`.
    Status(self::status::Opts),
    /// Print the logs of jobs in the latest run of each workflow.
    ///
    /// By default only the logs of jobs which failed or timed out are printed,
    /// each preceded by a header naming its repo, workflow, job, conclusion and
    /// url.
    Logs(self::logs::Opts),
    /// List, enable or disable workflows.
    Workflows(self::workflows::Opts),
    /// Trigger a workflow through a `workflow_dispatch` event.
    ///
    /// Inputs of the workflow are passed with `-f <key>=<value>`.
    Trigger(self::trigger::Opts),
    /// Create or update a release and upload files to it.
    Release(self::release::Opts),
}

pub(crate) async fn entry<'repo>(with_repos: &mut WithRepos<'repo>, opts: &Opts) -> Result<()> {
    let scope = with_repos.scope().clone();
    let client = with_repos.cx().octokit()?;

    match &opts.command {
        Command::Status(opts) => {
            self::status::entry(&scope, opts, with_repos, &client).await?;
        }
        Command::Logs(opts) => {
            self::logs::entry(&scope, opts, with_repos, &client).await?;
        }
        Command::Workflows(opts) => {
            self::workflows::entry(opts, with_repos, &client).await?;
        }
        Command::Trigger(opts) => {
            self::trigger::entry(opts, with_repos, &client).await?;
        }
        Command::Release(opts) => {
            self::release::entry(opts, with_repos, &client).await?;
        }
    }

    Ok(())
}

/// Fail if doing `action` affects more than one repo, unless `allow` is the
/// phrase for it.
///
/// Only selected repos on GitHub count, and `details` describes what would
/// happen to each.
fn confirm(
    cx: &Ctxt<'_>,
    allow: Option<&str>,
    action: &str,
    phrase: impl FnOnce(usize) -> String,
    details: impl Fn(&Repo) -> Vec<String>,
) -> Result<()> {
    let describe = |repo: &Repo, path: RepoPath<'_>| {
        let mut all = vec![path.to_string()];
        all.extend(details(repo));
        Affected::repo(cx, repo, all)
    };

    let affected = cx
        .repos()
        .filter_map(|repo| Some(describe(repo, repo.repo()?)))
        .collect::<Vec<_>>();

    let count = affected.len();
    let s = if count == 1 { "" } else { "s" };

    let dangerous = Dangerous {
        action: format!("{action} in {count} repo{s} on GitHub"),
        phrase: phrase(count),
        threshold: 1,
        affected,
    };

    dangerous.check(allow)
}

/// How a workflow run or one of its jobs went.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Verdict {
    /// It ended without anything to look into, such as by being skipped.
    Ok,
    Failed,
    Cancelled,
    /// It waits for someone to approve it.
    ActionRequired,
    /// It has not ended.
    Pending,
}

impl Verdict {
    fn new(conclusion: Option<&str>) -> Self {
        match conclusion {
            Some("failure" | "timed_out" | "startup_failure") => Self::Failed,
            Some("cancelled") => Self::Cancelled,
            Some("action_required") => Self::ActionRequired,
            Some(..) => Self::Ok,
            None => Self::Pending,
        }
    }
}

/// Every workflow of a repo, mapping its identifier to the file name the
/// Github API knows it by.
///
/// These are the workflow files in the repo's `.github/workflows` directory,
/// plus any workflow configured in `Kick.toml`, which without a file is
/// assumed to be `<id>.yml`. They are ordered by identifier.
fn workflow_files(cx: &Ctxt<'_>, repo: &Repo) -> Result<BTreeMap<String, String>> {
    let mut files = crate::workflows::workflow_files(cx, repo)?;

    for id in cx.config.workflows(repo)?.into_keys() {
        files.entry(id).or_insert_with_key(|id| format!("{id}.yml"));
    }

    Ok(files)
}
