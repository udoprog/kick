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

use super::Verdict;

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
            async |scope, cx, repo| do_status(scope, cx, repo, opts, client).await,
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
                .rev_parse(scope, cx.to_path(repo.path()), "HEAD")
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

    let jobs = if opts.jobs || Verdict::new(run.conclusion.as_deref()) == Verdict::Failed {
        scope.activity(format!("fetching the jobs of {file}"));
        client.jobs(&run).await?
    } else {
        Vec::new()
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

impl Run {
    fn verdict(&self) -> Verdict {
        Verdict::new(self.run.conclusion.as_deref())
    }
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

    let color_of = |verdict| match verdict {
        Verdict::Ok => &success_color,
        Verdict::Failed => &failure_color,
        Verdict::Cancelled | Verdict::ActionRequired | Verdict::Pending => &warn_color,
    };

    let count = |verdict| {
        outcome
            .conclusions
            .iter()
            .filter(|c| c.run.as_ref().is_some_and(|r| r.verdict() == verdict))
            .count()
    };

    let failed = count(Verdict::Failed);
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

        let cancelled = count(Verdict::Cancelled);
        let action_required = count(Verdict::ActionRequired);

        let (verdict, summary) = if failed > 0 {
            (Verdict::Failed, "failed")
        } else if action_required > 0 {
            (Verdict::ActionRequired, "action required")
        } else if cancelled > 0 {
            (Verdict::Cancelled, "cancelled")
        } else {
            (Verdict::Ok, "ok")
        };

        write!(o, "{}: ", outcome.path)?;
        o.set_color(color_of(verdict))?;
        write!(o, "{summary}")?;
        o.reset()?;

        let total = outcome.conclusions.len();
        let mut extra = Vec::new();

        if failed > 0 {
            extra.push(format!("{failed} failed"));
        }

        if action_required > 0 {
            extra.push(format!("{action_required} action required"));
        }

        if cancelled > 0 {
            extra.push(format!("{cancelled} cancelled"));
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
            let Some(run) = run else {
                continue;
            };

            let verdict = run.verdict();

            let label = match verdict {
                Verdict::Failed => "failed",
                Verdict::ActionRequired => "action required",
                Verdict::Cancelled => "cancelled",
                Verdict::Ok | Verdict::Pending => continue,
            };

            let mut any = false;

            for job in &run.jobs {
                if verdict != Verdict::Failed
                    || Verdict::new(job.conclusion.as_deref()) != Verdict::Failed
                {
                    continue;
                }

                any = true;
                write!(o, "  ")?;
                o.set_color(color_of(verdict))?;
                write!(o, "{label}")?;
                o.reset()?;
                writeln!(o, " {id}: {} {}", job.name, job.html_url)?;
            }

            if !any {
                write!(o, "  ")?;
                o.set_color(color_of(verdict))?;
                write!(o, "{label}")?;
                o.reset()?;

                match &run.run.html_url {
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

        let octokit::WorkflowRun {
            head_sha,
            head_branch,
            updated_at,
            status,
            conclusion,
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

        let verdict = Verdict::new(conclusion.as_deref());
        let status = conclusion.as_deref().unwrap_or(&status);

        write!(o, "  Workflow `{id}` (")?;
        o.set_color(color_of(verdict))?;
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

            let verdict = Verdict::new(conclusion.as_deref());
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

            o.set_color(color_of(verdict))?;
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
    fn every_kind_of_failure_fails() {
        for conclusion in ["failure", "timed_out", "startup_failure"] {
            let outcome = |jobs| {
                outcome(vec![Conclusion {
                    id: "ci".into(),
                    run: run(Some(conclusion), "completed", jobs),
                }])
            };

            let (out, ok) = render(
                outcome(vec![job("build", conclusion), job("lint", "cancelled")]),
                false,
            );

            assert!(!ok);
            assert_eq!(
                out,
                "repos/foo: failed (1 workflows, 1 failed)\n  failed ci: build https://example.com/job/1\n"
            );

            let (out, ok) = render(outcome(Vec::new()), true);
            assert!(!ok);
            assert!(
                out.contains(&format!("Workflow `ci` ({conclusion}):")),
                "{out}"
            );
        }
    }

    #[test]
    fn cancelled_and_waiting_runs_are_shown_without_failing() {
        let conclusion = |id: &str, conclusion| Conclusion {
            id: id.into(),
            run: run(Some(conclusion), "completed", Vec::new()),
        };

        let (out, ok) = render(
            outcome(vec![
                conclusion("ci", "success"),
                conclusion("site", "cancelled"),
            ]),
            false,
        );

        assert!(ok);
        assert_eq!(
            out,
            "repos/foo: cancelled (2 workflows, 1 cancelled)\n  cancelled site: https://example.com/run/1\n"
        );

        let all = || {
            outcome(vec![
                conclusion("ci", "action_required"),
                conclusion("site", "cancelled"),
                conclusion("weekly", "skipped"),
            ])
        };

        let (out, ok) = render(all(), false);

        assert!(ok);
        assert_eq!(
            out,
            "repos/foo: action required (3 workflows, 1 action required, 1 cancelled)\n  \
             action required ci: https://example.com/run/1\n  \
             cancelled site: https://example.com/run/1\n"
        );

        let (out, ok) = render(all(), true);
        assert!(ok);
        assert!(out.contains("Workflow `ci` (action_required):"), "{out}");
        assert!(out.contains("Workflow `site` (cancelled):"), "{out}");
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
