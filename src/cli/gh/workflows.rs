use crate::error::{Context, Message, Result};
use clap::Parser;
use fanfare::{List, Scope};

use crate::cli::WithRepos;
use crate::ctxt::Ctxt;
use crate::model::Repo;
use crate::octokit;
use crate::tui;

#[derive(Debug, Default, Parser)]
pub(super) struct Opts {
    /// List all workflows.
    #[arg(long)]
    list: bool,
    /// Enable github workflows.
    #[arg(long)]
    enable: bool,
    /// Disable github workflows.
    #[arg(long)]
    disable: bool,
    /// Allow `--disable` in more than one repo, by giving the phrase which is
    /// asked for without this option, like `disable-workflows-in-3-repos`.
    #[arg(long, value_name = "WHAT")]
    allow_dangerous: Option<String>,
}

/// Fail if this would disable the workflows of more than one repo without
/// being allowed to.
fn confirm(cx: &Ctxt<'_>, opts: &Opts) -> Result<()> {
    if !opts.disable {
        return Ok(());
    }

    super::confirm(
        cx,
        opts.allow_dangerous.as_deref(),
        "disable every workflow",
        |count| format!("disable-workflows-in-{count}-repos"),
        |_| Vec::new(),
    )
}

pub(super) async fn entry(
    opts: &Opts,
    with_repos: &mut WithRepos<'_>,
    client: &octokit::Client,
) -> Result<()> {
    confirm(with_repos.cx(), opts)?;

    with_repos
        .run_async(
            "gh workflows",
            format_args!("Github API (workflows): {opts:?}"),
            async |cx, repo| run(&tui::scope(), cx, repo, opts, client).await,
            |_| Ok(()),
        )
        .await?;

    Ok(())
}

async fn run(
    scope: &Scope,
    cx: &Ctxt<'_>,
    repo: &Repo,
    opts: &Opts,
    client: &octokit::Client,
) -> Result<()> {
    let Some(r) = repo.repo() else {
        return Ok(());
    };

    scope.activity("fetching workflows");

    let Some(workflows) = client.workflows_list(r.owner, r.name).await? else {
        return Err(Message::GhNoWorkflowsFound.into());
    };

    if opts.list {
        let mut o = format!("{}:", cx.display(repo.path()));

        for w in &workflows.workflows {
            o.push('\n');
            o.push_str(&serde_json::to_string_pretty(&w).context(Message::WritingOutput)?);
        }

        scope.print(List::new([o]));
    }

    if opts.enable {
        if workflows.workflows.is_empty() {
            return Err(Message::GhNoWorkflowsToEnable {
                path: cx.display(repo.path()).to_string(),
            }
            .into());
        }

        for w in &workflows.workflows {
            scope.activity(format!("enabling `{}`", w.name));

            let (status, body) = client.workflows_enable(r.owner, r.name, w.id).await?;

            scope.print(List::new([format!(
                "{}: Enabling workflow `{}`: {status}: {body}",
                cx.display(repo.path()),
                w.name
            )]));
        }
    }

    if opts.disable {
        if workflows.workflows.is_empty() {
            return Err(Message::GhNoWorkflowsToDisable {
                path: cx.display(repo.path()).to_string(),
            }
            .into());
        }

        for w in &workflows.workflows {
            scope.activity(format!("disabling `{}`", w.name));

            let (status, body) = client.workflows_disable(r.owner, r.name, w.id).await?;

            scope.print(List::new([format!(
                "{}: Disabling workflow `{}`: {status}: {body}",
                cx.display(repo.path()),
                w.name
            )]));
        }
    }

    Ok(())
}
