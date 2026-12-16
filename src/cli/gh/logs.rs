use std::io::Write;

use crate::error::{Context, Message, Result};
use clap::Parser;
use fanfare::{List, Scope};

use crate::cli::WithRepos;
use crate::ctxt::{Ctxt, DisplayPath};
use crate::model::{Repo, RepoPath};
use crate::octokit;
use crate::tui;

/// The number of jobs to request per page of a run's jobs.
const JOBS_PER_PAGE: &str = "100";

/// The number of lines printed from the end of each log unless `--tail` or
/// `--full` says otherwise.
const DEFAULT_TAIL: usize = 100;

#[derive(Debug, Default, Parser)]
pub(super) struct Opts {
    /// Print the logs of every job in the run, not only the failed ones.
    #[arg(long)]
    all_jobs: bool,
    /// Only print logs for the workflow with the given id, such as `ci`. May be
    /// given more than once.
    #[arg(long, value_name = "id")]
    workflow: Vec<String>,
    /// Only print logs for jobs with the given name. A name also matches the
    /// jobs of a matrix, so `test` matches `test (ubuntu-latest)`. May be given
    /// more than once.
    #[arg(long, value_name = "name")]
    job: Vec<String>,
    /// Only print the last <N> lines of each log [default: 100].
    #[arg(long, value_name = "N")]
    tail: Option<usize>,
    /// Print each log in full instead of only its last lines.
    #[arg(long, conflicts_with = "tail")]
    full: bool,
}

impl Opts {
    fn tail(&self) -> Option<usize> {
        if self.full {
            return None;
        }

        Some(self.tail.unwrap_or(DEFAULT_TAIL))
    }

    fn includes_workflow(&self, id: &str) -> bool {
        self.workflow.is_empty() || self.workflow.iter().any(|w| w == id)
    }

    fn includes_job(&self, job: &octokit::Job) -> bool {
        if !self.all_jobs && job.conclusion.as_deref() != Some("failure") {
            return false;
        }

        self.job.is_empty() || self.job.iter().any(|name| job_matches(&job.name, name))
    }
}

pub(super) async fn entry(
    scope: &Scope,
    opts: &Opts,
    with_repos: &mut WithRepos<'_>,
    client: &octokit::Client,
) -> Result<()> {
    with_repos
        .run_async(
            "gh logs",
            format_args!("Github API (logs): {opts:?}"),
            async |cx, repo| do_logs(&tui::scope(), cx, repo, opts, client).await,
            |outcome| outcome.print(scope, opts.tail()),
        )
        .await?;

    Ok(())
}

async fn do_logs(
    scope: &Scope,
    cx: &Ctxt<'_>,
    repo: &Repo,
    opts: &Opts,
    client: &octokit::Client,
) -> Result<Outcome> {
    let mut workflows = Vec::new();

    if let Some(repo_path) = repo.repo() {
        for (id, file) in super::workflow_files(cx, repo)? {
            if !opts.includes_workflow(&id) {
                continue;
            }

            if let Some(workflow) = workflow_logs(scope, &id, &file, opts, repo_path, client)
                .await
                .with_context(|| Message::GhWorkflow { id: id.clone() })?
            {
                workflows.push(workflow);
            }
        }
    }

    Ok(Outcome {
        path: cx.display(repo.path()),
        workflows,
    })
}

#[tracing::instrument(skip_all)]
async fn workflow_logs(
    scope: &Scope,
    id: &str,
    file: &str,
    opts: &Opts,
    path: RepoPath<'_>,
    client: &octokit::Client,
) -> Result<Option<WorkflowLogs>> {
    scope.activity(format!("fetching the latest run of {file}"));

    let Some(mut res) = client
        .workflow_runs(path.owner, path.name, file, true, Some(1))
        .await?
    else {
        return Ok(None);
    };

    let first = client
        .next_page(&mut res)
        .await?
        .into_iter()
        .flatten()
        .next();

    let Some(run) = first else {
        return Ok(None);
    };

    let status = run.conclusion.clone().unwrap_or_else(|| run.status.clone());

    let jobs = match &run.jobs_url {
        Some(jobs_url) => {
            scope.activity(format!("fetching the jobs of {file}"));

            let mut jobs_url = jobs_url.clone();
            jobs_url
                .query_pairs_mut()
                .append_pair("per_page", JOBS_PER_PAGE);

            client
                .get::<octokit::Jobs>(&jobs_url)
                .await?
                .map(|jobs| jobs.jobs)
                .unwrap_or_default()
        }
        None => Vec::new(),
    };

    let mut logs = Vec::new();

    for job in jobs {
        if !opts.includes_job(&job) {
            continue;
        }

        scope.activity(format!("fetching the log of `{}` in {file}", job.name));

        let log = client
            .job_logs(path.owner, path.name, job.id)
            .await
            .with_context(|| Message::GhFetchingJobLog {
                job: job.name.clone(),
            })?;

        logs.push(JobLog { job, log });
    }

    Ok(Some(WorkflowLogs {
        id: id.to_owned(),
        status,
        logs,
    }))
}

/// Test if the name of a job matches the given filter.
///
/// Matrix jobs are named like `test (ubuntu-latest, stable)`, so the filter
/// `test` matches them as well as a job named exactly `test`.
fn job_matches(job: &str, filter: &str) -> bool {
    let Some(rest) = job.strip_prefix(filter) else {
        return false;
    };

    rest.is_empty() || rest.starts_with(" (")
}

/// The tail of a log.
#[derive(Debug, PartialEq, Eq)]
struct Tail<'a> {
    /// The lines which were kept.
    text: &'a str,
    /// The number of lines which were omitted.
    omitted: usize,
}

/// Keep only the last `n` lines of `text`.
fn tail(text: &str, n: usize) -> Tail<'_> {
    // A final newline terminates the last line rather than starting another.
    let body = text.strip_suffix('\n').unwrap_or(text);

    if body.is_empty() {
        return Tail { text, omitted: 0 };
    }

    if n == 0 {
        return Tail {
            text: "",
            omitted: body.split('\n').count(),
        };
    }

    let mut seen = 0;

    for (index, b) in body.bytes().enumerate().rev() {
        if b != b'\n' {
            continue;
        }

        seen += 1;

        if seen == n {
            let start = index + 1;
            // Every omitted line is terminated by a newline.
            let omitted = body.get(..start).map_or(0, |s| s.matches('\n').count());
            let text = text.get(start..).unwrap_or_default();
            return Tail { text, omitted };
        }
    }

    Tail { text, omitted: 0 }
}

struct JobLog {
    job: octokit::Job,
    log: Option<String>,
}

struct WorkflowLogs {
    id: String,
    status: String,
    logs: Vec<JobLog>,
}

struct Outcome {
    path: DisplayPath,
    workflows: Vec<WorkflowLogs>,
}

impl Outcome {
    /// Print the logs as lines of a list.
    fn print(self, scope: &Scope, n: Option<usize>) -> Result<()> {
        let mut o = Vec::new();
        self.write(&mut o, n).context(Message::WritingOutput)?;
        scope.print(List::new(String::from_utf8_lossy(&o).lines()));
        Ok(())
    }

    fn write(self, o: &mut impl Write, n: Option<usize>) -> std::io::Result<()> {
        for WorkflowLogs { id, status, logs } in self.workflows {
            if logs.is_empty() {
                writeln!(
                    o,
                    "==> {path}: workflow `{id}` ({status}): no matching jobs in the latest run",
                    path = self.path
                )?;
                continue;
            }

            for JobLog { job, log } in logs {
                let conclusion = job.conclusion.as_deref().unwrap_or(&job.status);

                writeln!(
                    o,
                    "==> {path}: workflow `{id}` job `{name}` ({conclusion}): {url}",
                    path = self.path,
                    name = job.name,
                    url = job.html_url,
                )?;

                let Some(log) = log else {
                    writeln!(o, "(log not available)")?;
                    continue;
                };

                let Tail { text, omitted } = match n {
                    Some(n) => tail(&log, n),
                    None => Tail {
                        text: &log,
                        omitted: 0,
                    },
                };

                if omitted > 0 {
                    writeln!(o, "... ({omitted} lines omitted)")?;
                }

                o.write_all(text.as_bytes())?;

                if !text.is_empty() && !text.ends_with('\n') {
                    writeln!(o)?;
                }
            }
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use clap::Parser;

    use super::{Opts, Tail, job_matches, tail};

    #[test]
    fn test_opts_tail() {
        let parse = |args: &[&str]| Opts::try_parse_from([&"logs"].into_iter().chain(args));

        assert_eq!(parse(&[]).unwrap().tail(), Some(100));
        assert_eq!(parse(&["--tail", "5"]).unwrap().tail(), Some(5));
        assert_eq!(parse(&["--full"]).unwrap().tail(), None);
        assert!(parse(&["--full", "--tail", "5"]).is_err());
    }

    #[test]
    fn test_tail() {
        assert_eq!(
            tail("a\nb\nc\n", 2),
            Tail {
                text: "b\nc\n",
                omitted: 1
            }
        );
        assert_eq!(
            tail("a\nb\nc", 2),
            Tail {
                text: "b\nc",
                omitted: 1
            }
        );
        assert_eq!(
            tail("a\nb\nc\n", 3),
            Tail {
                text: "a\nb\nc\n",
                omitted: 0
            }
        );
        assert_eq!(
            tail("a\nb\nc\n", 10),
            Tail {
                text: "a\nb\nc\n",
                omitted: 0
            }
        );
        assert_eq!(
            tail("a\nb\nc\n", 0),
            Tail {
                text: "",
                omitted: 3
            }
        );
        assert_eq!(
            tail("a\r\nb\r\n", 1),
            Tail {
                text: "b\r\n",
                omitted: 1
            }
        );
        assert_eq!(
            tail("a\n\nc\n", 2),
            Tail {
                text: "\nc\n",
                omitted: 1
            }
        );
        assert_eq!(
            tail("", 2),
            Tail {
                text: "",
                omitted: 0
            }
        );
        assert_eq!(
            tail("\n", 0),
            Tail {
                text: "\n",
                omitted: 0
            }
        );
    }

    #[test]
    fn test_job_matches() {
        assert!(job_matches("test", "test"));
        assert!(job_matches("test (ubuntu-latest, stable)", "test"));
        assert!(job_matches(
            "test (ubuntu-latest, stable)",
            "test (ubuntu-latest, stable)"
        ));
        assert!(!job_matches("tests", "test"));
        assert!(!job_matches("test", "tests"));
        assert!(!job_matches("clippy", "test"));
    }
}
