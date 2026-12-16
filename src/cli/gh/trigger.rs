use std::collections::BTreeMap;

use crate::error::{Context, Message, Result};
use clap::Parser;
use fanfare::{List, Scope};

use crate::cli::WithRepos;
use crate::ctxt::Ctxt;
use crate::model::Repo;
use crate::octokit;
use crate::tui;

#[derive(Debug, Parser)]
pub(super) struct Opts {
    /// The workflow to trigger, as its file name such as `release.yml` (the
    /// extension may be left out) or its numeric id.
    workflow: String,
    /// The branch or tag to run the workflow on. Defaults to the default
    /// branch of the repository on GitHub.
    #[arg(long, value_name = "ref")]
    r#ref: Option<String>,
    /// An input to the workflow, in the form `<key>=<value>`. May be given
    /// multiple times.
    #[arg(short = 'f', long = "input", value_name = "key=value", value_parser = parse_input)]
    inputs: Vec<(String, String)>,
    /// Allow triggering the workflow in more than one repo, by giving the
    /// phrase which is asked for without this option, like
    /// `trigger-3-repos`.
    #[arg(long, value_name = "WHAT")]
    allow_dangerous: Option<String>,
}

/// Fail if this would trigger the workflow in more than one repo without being
/// allowed to.
fn confirm(cx: &Ctxt<'_>, opts: &Opts, workflow: &str) -> Result<()> {
    super::confirm(
        cx,
        opts.allow_dangerous.as_deref(),
        "trigger a workflow",
        |count| format!("trigger-{count}-repos"),
        |_| {
            vec![match &opts.r#ref {
                Some(git_ref) => format!("`{workflow}` on `{git_ref}`"),
                None => format!("`{workflow}` on its default branch"),
            }]
        },
    )
}

/// Parse a `<key>=<value>` input.
fn parse_input(input: &str) -> Result<(String, String)> {
    let Some((key, value)) = input.split_once('=') else {
        return Err(Message::GhBadWorkflowInput {
            input: input.to_owned(),
        }
        .into());
    };

    let key = key.trim();

    if key.is_empty() {
        return Err(Message::GhEmptyWorkflowInputKey {
            input: input.to_owned(),
        }
        .into());
    }

    Ok((key.to_string(), value.to_string()))
}

/// Normalize a workflow name, so that `release` refers to `release.yml`.
fn workflow_name(workflow: &str) -> String {
    let is_id = !workflow.is_empty() && workflow.bytes().all(|b| b.is_ascii_digit());

    if is_id || workflow.ends_with(".yml") || workflow.ends_with(".yaml") {
        workflow.to_string()
    } else {
        format!("{workflow}.yml")
    }
}

pub(super) async fn entry(
    opts: &Opts,
    with_repos: &mut WithRepos<'_>,
    client: &octokit::Client,
) -> Result<()> {
    let workflow = workflow_name(&opts.workflow);
    confirm(with_repos.cx(), opts, &workflow)?;

    let inputs = opts.inputs.iter().cloned().collect::<BTreeMap<_, _>>();

    with_repos
        .run_async(
            "gh trigger",
            format_args!("Github API (trigger): {opts:?}"),
            async |cx, repo| run(&tui::scope(), cx, repo, opts, &workflow, &inputs, client).await,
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
    workflow: &str,
    inputs: &BTreeMap<String, String>,
    client: &octokit::Client,
) -> Result<()> {
    let Some(r) = repo.repo() else {
        return Ok(());
    };

    let path = cx.display(repo.path());

    let git_ref = match &opts.r#ref {
        Some(git_ref) => git_ref.clone(),
        None => {
            scope.activity("fetching the default branch");

            let repository = client.repository(r.owner, r.name).await.with_context(|| {
                Message::GhGettingDefaultBranch {
                    path: path.to_string(),
                }
            })?;

            let Some(repository) = repository else {
                return Err(Message::GhRepoNotFound {
                    path: path.to_string(),
                    owner: r.owner.to_owned(),
                    name: r.name.to_owned(),
                }
                .into());
            };

            repository.default_branch
        }
    };

    scope.activity(format!("triggering {workflow} on {git_ref}"));

    client
        .workflow_dispatch(r.owner, r.name, workflow, &git_ref, inputs)
        .await
        .with_context(|| Message::GhTriggeringWorkflow {
            path: path.to_string(),
            workflow: workflow.to_owned(),
            git_ref: git_ref.clone(),
        })?;

    let mut line = format!("{path}: Triggered workflow `{workflow}` on `{git_ref}`");

    if !inputs.is_empty() {
        let inputs = inputs
            .iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect::<Vec<_>>()
            .join(", ");

        line.push_str(&format!(" with {inputs}"));
    }

    scope.print(List::new([line]));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{parse_input, workflow_name};

    #[test]
    fn parse_inputs() {
        assert_eq!(
            parse_input("version=1.2.3").unwrap(),
            ("version".to_string(), "1.2.3".to_string())
        );
        assert_eq!(
            parse_input("flags=a=b").unwrap(),
            ("flags".to_string(), "a=b".to_string())
        );
        assert_eq!(
            parse_input("empty=").unwrap(),
            ("empty".to_string(), String::new())
        );
        assert!(parse_input("novalue").is_err());
        assert!(parse_input("=value").is_err());
    }

    #[test]
    fn workflow_names() {
        assert_eq!(workflow_name("release"), "release.yml");
        assert_eq!(workflow_name("release.yml"), "release.yml");
        assert_eq!(workflow_name("ci.yaml"), "ci.yaml");
        assert_eq!(workflow_name("1234"), "1234");
    }
}
