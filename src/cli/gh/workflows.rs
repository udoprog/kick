use std::io::Write;

use anyhow::{Result, bail, ensure};
use clap::Parser;

use crate::cli::WithRepos;
use crate::ctxt::Ctxt;
use crate::model::Repo;
use crate::octokit;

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
            "Github API (release)",
            format_args!("Github API (release): {opts:?}"),
            async |cx, repo| run(cx, repo, opts, client).await,
            |_| Ok(()),
        )
        .await?;

    Ok(())
}

async fn run(cx: &Ctxt<'_>, repo: &Repo, opts: &Opts, client: &octokit::Client) -> Result<()> {
    let Some(r) = repo.repo() else {
        return Ok(());
    };

    let Some(workflows) = client.workflows_list(r.owner, r.name).await? else {
        bail!("No workflows found");
    };

    if opts.list {
        println!("{}:", cx.display(repo.path()));

        let mut o = std::io::stdout().lock();

        for w in &workflows.workflows {
            serde_json::to_writer_pretty(&mut o, &w)?;
            writeln!(o)?;
        }
    }

    if opts.enable {
        ensure!(
            !workflows.workflows.is_empty(),
            "{}: No workflows to enable",
            cx.display(repo.path())
        );

        for w in &workflows.workflows {
            let (status, body) = client.workflows_enable(r.owner, r.name, w.id).await?;

            println!(
                "{}: Enabling workflow `{}`: {status}: {body}",
                cx.display(repo.path()),
                w.name
            );
        }
    }

    if opts.disable {
        ensure!(
            !workflows.workflows.is_empty(),
            "{}: No workflows to disable",
            cx.display(repo.path())
        );

        for w in &workflows.workflows {
            let (status, body) = client.workflows_disable(r.owner, r.name, w.id).await?;

            println!(
                "{}: Disabling workflow `{}`: {status}: {body}",
                cx.display(repo.path()),
                w.name
            );
        }
    }

    Ok(())
}
