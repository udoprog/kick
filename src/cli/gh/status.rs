use std::cell::OnceCell;
use std::fmt;

use crate::error::{Context, Message, Result};
use chrono::{DateTime, Local, TimeZone};
use clap::Parser;
use fanfare::{List, Scope};
use termcolor::{Buffer, Color, ColorSpec, WriteColor};

use crate::cli::WithRepos;
use crate::ctxt::Ctxt;
use crate::model::{Repo, RepoPath};
use crate::octokit;
use crate::tui;

#[derive(Debug, Default, Parser)]
pub(super) struct Opts {
    /// Show per-workflow details instead of the compact summary.
    #[arg(short, long)]
    verbose: bool,
    /// Include information on individual jobs (implies `--verbose`).
    #[arg(long)]
    jobs: bool,
}

pub(super) async fn entry(
    scope: &Scope,
    opts: &Opts,
    with_repos: &mut WithRepos<'_>,
    client: &octokit::Client,
) -> Result<()> {
    let today = OnceCell::new();

    let verbose = opts.verbose || opts.jobs;

    with_repos
        .run_async(
            "gh status",
            format_args!("Github API (status): {opts:?}"),
            async |cx, repo| do_status(&tui::scope(), cx, repo, opts, client).await,
            |outcome| outcome.print(scope, &today, verbose),
        )
        .await?;

    Ok(())
}

async fn do_status(
    scope: &Scope,
    cx: &Ctxt<'_>,
    repo: &Repo,
    opts: &Opts,
    client: &octokit::Client,
) -> Result<Outcome> {
    let sha = match cx.system.git.first() {
        Some(git) => {
            let sha = git
                .rev_parse(cx.to_path(repo.path()), "HEAD")
                .context(Message::GhGettingHeadCommit)?;
            Some(sha.trim().to_owned())
        }
        None => None,
    };

    let mut conclusions = Vec::new();

    if let Some(repo_path) = repo.repo() {
        for (id, file) in super::workflow_files(cx, repo)? {
            scope.activity(format!("fetching the latest run of {file}"));

            let run = status(scope, &file, opts, repo_path, client)
                .await
                .with_context(|| Message::GhWorkflow { id: id.clone() })?;

            conclusions.push(Conclusion { id, run });
        }
    }

    Ok(Outcome {
        url: repo.url().map(|u| u.to_string()),
        path: cx.display(repo.path()).to_string(),
        sha,
        conclusions,
    })
}

#[tracing::instrument(skip_all)]
async fn status(
    scope: &Scope,
    file: &str,
    opts: &Opts,
    path: RepoPath<'_>,
    client: &octokit::Client,
) -> Result<Option<Run>> {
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

    let failure = run.conclusion.as_deref() == Some("failure");

    let jobs = 'jobs: {
        if !(opts.jobs || failure) {
            break 'jobs Vec::new();
        }

        let Some(jobs_url) = &run.jobs_url else {
            break 'jobs Vec::new();
        };

        scope.activity(format!("fetching the jobs of {file}"));

        let Some(jobs) = client.get::<octokit::Jobs>(jobs_url).await? else {
            break 'jobs Vec::new();
        };

        jobs.jobs
    };

    Ok(Some(Run { run, jobs }))
}

fn short(string: &str) -> impl std::fmt::Display + '_ {
    if let Some(sha) = string.get(..7) {
        return sha;
    }

    string
}

struct FormatTime<T>
where
    T: TimeZone,
{
    today: DateTime<T>,
    date: Option<DateTime<T>>,
}

impl<T> FormatTime<T>
where
    T: TimeZone,
{
    #[inline]
    fn new(today: DateTime<T>, date: Option<DateTime<T>>) -> Self {
        Self { today, date }
    }
}

impl<T> fmt::Display for FormatTime<T>
where
    T: TimeZone,
{
    #[inline]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Some(date) = &self.date else {
            return "?".fmt(f);
        };

        if self.today.date_naive() == date.date_naive() {
            return date.time().fmt(f);
        }

        date.date_naive().fmt(f)
    }
}

struct Conclusion {
    id: String,
    /// The latest run, or `None` if the workflow has no runs.
    run: Option<Run>,
}

struct Run {
    run: octokit::WorkflowRun,
    jobs: Vec<octokit::Job>,
}

struct Outcome {
    url: Option<String>,
    path: String,
    sha: Option<String>,
    conclusions: Vec<Conclusion>,
}

impl Outcome {
    /// Print the outcome as lines of a list, failing if any workflow failed.
    fn print(self, scope: &Scope, today: &OnceCell<DateTime<Local>>, verbose: bool) -> Result<()> {
        let mut o = Buffer::no_color();
        let ok = write_outcome(&mut o, self, today, verbose).context(Message::WritingOutput)?;
        scope.print(List::new(String::from_utf8_lossy(o.as_slice()).lines()));

        if !ok {
            return Err(Message::GhStatusNotOk.into());
        }

        Ok(())
    }
}

fn color(color: Color) -> ColorSpec {
    let mut c = ColorSpec::new();
    c.set_fg(Some(color));
    c.set_bold(true);
    c
}

/// Write the outcome, returning `false` if any workflow failed.
fn write_outcome<W>(
    o: &mut W,
    outcome: Outcome,
    today: &OnceCell<DateTime<Local>>,
    verbose: bool,
) -> std::io::Result<bool>
where
    W: ?Sized + WriteColor,
{
    let failure_color = color(Color::Red);
    let success_color = color(Color::Green);
    let warn_color = color(Color::Yellow);

    let failed = outcome
        .conclusions
        .iter()
        .filter(|c| {
            c.run
                .as_ref()
                .is_some_and(|r| r.run.conclusion.as_deref() == Some("failure"))
        })
        .count();

    let ok = failed == 0;

    if !verbose {
        let running = outcome
            .conclusions
            .iter()
            .filter(|c| {
                c.run
                    .as_ref()
                    .is_some_and(|r| r.run.conclusion.is_none() && r.run.status != "completed")
            })
            .count();

        let missing = outcome
            .conclusions
            .iter()
            .filter(|c| c.run.is_none())
            .count();

        write!(o, "{}: ", outcome.path)?;

        if ok {
            o.set_color(&success_color)?;
            write!(o, "ok")?;
        } else {
            o.set_color(&failure_color)?;
            write!(o, "failed")?;
        }

        o.reset()?;

        let total = outcome.conclusions.len();
        let mut extra = Vec::new();

        if failed > 0 {
            extra.push(format!("{failed} failed"));
        }

        if running > 0 {
            extra.push(format!("{running} running"));
        }

        if missing > 0 {
            extra.push(format!("{missing} without runs"));
        }

        write!(o, " ({total} workflows")?;

        for e in extra {
            write!(o, ", {e}")?;
        }

        writeln!(o, ")")?;

        for Conclusion { id, run } in &outcome.conclusions {
            let Some(Run { run, jobs }) = run else {
                continue;
            };

            if run.conclusion.as_deref() != Some("failure") {
                continue;
            }

            let mut any = false;

            for job in jobs {
                if job.conclusion.as_deref() != Some("failure") {
                    continue;
                }

                any = true;
                write!(o, "  ")?;
                o.set_color(&failure_color)?;
                write!(o, "failed")?;
                o.reset()?;
                writeln!(o, " {id}: {} {}", job.name, job.html_url)?;
            }

            if !any {
                write!(o, "  ")?;
                o.set_color(&failure_color)?;
                write!(o, "failed")?;
                o.reset()?;

                match &run.html_url {
                    Some(url) => writeln!(o, " {id}: {url}")?,
                    None => writeln!(o, " {id}")?,
                }
            }
        }

        return Ok(ok);
    }

    match &outcome.url {
        Some(url) => writeln!(o, "{}: {url}", outcome.path)?,
        None => writeln!(o, "{}", outcome.path)?,
    }

    for Conclusion { id, run } in outcome.conclusions {
        let Some(Run { run, jobs }) = run else {
            writeln!(o, "  Workflow `{id}` (no runs)")?;
            continue;
        };

        let failure = run.conclusion.as_deref() == Some("failure");

        let octokit::WorkflowRun {
            head_sha,
            head_branch,
            updated_at,
            status,
            ..
        } = run;

        let updated_at = FormatTime::new(
            *today.get_or_init(Local::now),
            Some(updated_at.with_timezone(&Local)),
        );

        let head = if outcome.sha.as_deref() == Some(head_sha.as_str()) {
            "*"
        } else {
            ""
        };

        let status = run.conclusion.as_deref().unwrap_or(&status);

        write!(o, "  Workflow `{id}` (")?;

        let c = if failure {
            &failure_color
        } else if run.conclusion.is_some() {
            &success_color
        } else {
            &warn_color
        };

        o.set_color(c)?;
        write!(o, "{status}")?;
        o.reset()?;

        writeln!(o, "):")?;
        writeln!(
            o,
            "    git: {head}{sha} ({head_branch})",
            sha = short(&head_sha)
        )?;
        writeln!(o, "    time: {updated_at}")?;

        for job in jobs {
            let octokit::Job {
                name,
                html_url,
                status,
                conclusion,
                started_at,
                completed_at,
                ..
            } = job;

            let failure = conclusion.as_deref() == Some("failure");
            let status = conclusion.as_deref().unwrap_or(&status);
            let started = FormatTime::new(
                *today.get_or_init(Local::now),
                started_at.map(|d| d.with_timezone(&Local)),
            );
            let completed = FormatTime::new(
                *today.get_or_init(Local::now),
                completed_at.map(|d| d.with_timezone(&Local)),
            );

            write!(o, "    Job `{name}` (")?;

            o.set_color(if failure {
                &failure_color
            } else {
                &success_color
            })?;
            write!(o, "{status}")?;
            o.reset()?;

            writeln!(o, "):")?;
            writeln!(o, "      url: {html_url}")?;
            writeln!(o, "      time: {started} - {completed}")?;
        }
    }

    Ok(ok)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(conclusion: Option<&str>, status: &str, jobs: Vec<octokit::Job>) -> Option<Run> {
        let run = serde_json::from_value(serde_json::json!({
            "status": status,
            "conclusion": conclusion,
            "head_branch": "main",
            "head_sha": "0123456789abcdef",
            "updated_at": "2024-01-01T00:00:00Z",
            "html_url": "https://example.com/run/1",
        }))
        .unwrap();

        Some(Run { run, jobs })
    }

    fn job(name: &str, conclusion: &str) -> octokit::Job {
        serde_json::from_value(serde_json::json!({
            "id": 1,
            "name": name,
            "status": "completed",
            "conclusion": conclusion,
            "started_at": null,
            "completed_at": null,
            "html_url": "https://example.com/job/1",
        }))
        .unwrap()
    }

    fn outcome(conclusions: Vec<Conclusion>) -> Outcome {
        Outcome {
            url: None,
            path: "repos/foo".to_string(),
            sha: None,
            conclusions,
        }
    }

    fn render(o: Outcome, verbose: bool) -> (String, bool) {
        let mut b = Buffer::no_color();
        let ok = write_outcome(&mut b, o, &OnceCell::new(), verbose).unwrap();
        (String::from_utf8(b.into_inner()).unwrap(), ok)
    }

    #[test]
    fn compact_ok_is_one_line() {
        let (out, ok) = render(
            outcome(vec![
                Conclusion {
                    id: "ci".into(),
                    run: run(Some("success"), "completed", Vec::new()),
                },
                Conclusion {
                    id: "other".into(),
                    run: None,
                },
            ]),
            false,
        );

        assert!(ok);
        assert_eq!(out, "repos/foo: ok (2 workflows, 1 without runs)\n");
    }

    #[test]
    fn compact_failure_lists_failed_jobs() {
        let (out, ok) = render(
            outcome(vec![Conclusion {
                id: "ci".into(),
                run: run(
                    Some("failure"),
                    "completed",
                    vec![job("build", "failure"), job("lint", "success")],
                ),
            }]),
            false,
        );

        assert!(!ok);
        assert_eq!(
            out,
            "repos/foo: failed (1 workflows, 1 failed)\n  failed ci: build https://example.com/job/1\n"
        );
    }

    #[test]
    fn compact_failure_falls_back_to_run_url() {
        let (out, _) = render(
            outcome(vec![Conclusion {
                id: "ci".into(),
                run: run(Some("failure"), "completed", Vec::new()),
            }]),
            false,
        );

        assert!(out.ends_with("  failed ci: https://example.com/run/1\n"));
    }

    #[test]
    fn verbose_lists_workflows() {
        let (out, ok) = render(
            outcome(vec![Conclusion {
                id: "ci".into(),
                run: run(Some("success"), "completed", Vec::new()),
            }]),
            true,
        );

        assert!(ok);
        assert!(out.contains("Workflow `ci` (success):"));
        assert!(out.contains("git: 0123456 (main)"));
    }
}
