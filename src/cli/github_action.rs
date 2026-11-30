use std::collections::BTreeMap;
use std::time::Instant;

use anyhow::{Result, bail};
use clap::Parser;
use relative_path::RelativePathBuf;
use termcolor::{Buffer, StandardStream, WriteColor};

use crate::commands::{ActionConfig, BatchOptions, Session};
use crate::ctxt::Ctxt;
use crate::execution::{
    Execution, ExecutionItem, ExecutionSpec, ExecutionStore, GithubActionSpec, ItemStatus,
};
use crate::model::Repo;
use crate::rstr::{RStr, RString};
use crate::tui;

use crate::cli::WithRepos;

#[derive(Default, Debug, Clone, Parser)]
pub(crate) struct Opts {
    #[command(flatten)]
    pub(crate) batch_opts: BatchOptions,
    /// Identifier of the workflow to run.
    id: String,
    /// Inputs to the action in key=value form.
    input: Vec<String>,
}

pub(crate) async fn entry<'repo>(
    with_repos: &mut WithRepos<'repo>,
    opts: &Opts,
    store: &ExecutionStore,
    global_repos: bool,
) -> Result<()> {
    run_plan(with_repos, opts, store, None, global_repos).await
}

pub(crate) async fn continue_plan<'repo>(
    with_repos: &mut WithRepos<'repo>,
    spec: &GithubActionSpec,
    store: &ExecutionStore,
    execution: &mut Execution,
) -> Result<()> {
    let opts = Opts {
        batch_opts: BatchOptions::from_spec(&spec.batch)?,
        id: spec.id.clone(),
        input: spec.input.clone(),
    };
    let global = execution.global;
    run_plan(with_repos, &opts, store, Some(execution), global).await
}

async fn run_plan<'repo>(
    with_repos: &mut WithRepos<'repo>,
    opts: &Opts,
    store: &ExecutionStore,
    existing: Option<&mut Execution>,
    global_repos: bool,
) -> Result<()> {
    let repos_meta: Vec<(RelativePathBuf, String)> = with_repos
        .cx()
        .repos()
        .map(|repo| {
            let display = with_repos.cx().display(repo.path()).to_string();
            let display = if display.is_empty() {
                String::from(".")
            } else {
                display
            };
            (repo.path().to_owned(), display)
        })
        .collect();

    let repo_count = repos_meta.len();
    let label = format!("Running action `{}`", opts.id);

    let mut owned_execution = if existing.is_none() && repo_count > 0 {
        let root = with_repos.cx().paths.root();
        let root = root.canonicalize().unwrap_or_else(|_| root.to_owned());
        let spec = ExecutionSpec::GithubAction(GithubActionSpec {
            id: opts.id.clone(),
            input: opts.input.clone(),
            batch: opts.batch_opts.to_spec(),
        });
        let items = repos_meta
            .into_iter()
            .map(|(repo, display)| ExecutionItem::pending(repo, display))
            .collect();
        let exec = Execution::new(label.clone(), root, global_repos, spec, items);
        if let Err(error) = store.save(&exec) {
            tracing::debug!(?error, "Failed to save initial execution plan");
        }
        Some(exec)
    } else {
        None
    };

    let mut execution = existing.or(owned_execution.as_mut());

    if opts.batch_opts.is_interactive() || repo_count <= 1 {
        let mut o = StandardStream::stdout(tui::color_choice());

        with_repos
            .run_direct_async(&label, format_args!("for: {opts:?}"), async |cx, repo| {
                let started = Instant::now();
                let result = action_with(&mut o, None, cx, repo, opts).await;
                let duration_ms = started.elapsed().as_millis() as u64;

                if let Some(exec) = execution.as_deref_mut() {
                    let (status, error) = match &result {
                        Ok(()) => (ItemStatus::Succeeded, None),
                        Err(err) => (ItemStatus::Failed, Some(format!("{err:#}"))),
                    };
                    exec.record_outcome(
                        repo.path(),
                        status,
                        Vec::new(),
                        Vec::new(),
                        error,
                        duration_ms,
                    );
                }

                result
            })
            .await?;
    } else {
        with_repos
            .run_async(
                &label,
                format_args!("for: {opts:?}"),
                async |cx, repo| {
                    let started = Instant::now();
                    let mut stdout = tui::stdout_buffer();
                    let mut stderr = Vec::new();
                    let result = action_with(&mut stdout, Some(&mut stderr), cx, repo, opts).await;
                    let duration_ms = started.elapsed().as_millis() as u64;
                    Ok::<(RelativePathBuf, Buffer, Vec<u8>, u64, Result<()>), anyhow::Error>((
                        repo.path().to_owned(),
                        stdout,
                        stderr,
                        duration_ms,
                        result,
                    ))
                },
                |(repo_path, stdout, stderr, duration_ms, result)| {
                    tui::write_output(stdout.as_slice(), &stderr);

                    if let Some(exec) = execution.as_deref_mut() {
                        let (status, error) = match &result {
                            Ok(()) => (ItemStatus::Succeeded, None),
                            Err(err) => (ItemStatus::Failed, Some(format!("{err:#}"))),
                        };
                        exec.record_outcome(
                            &repo_path,
                            status,
                            stdout.into_inner(),
                            stderr,
                            error,
                            duration_ms,
                        );
                    }

                    result
                },
            )
            .await?;
    }

    if let Some(exec) = execution {
        if let Err(error) = store.save(exec) {
            tracing::warn!(?error, "Failed to save execution plan");
        } else if exec.has_remaining() {
            let (_, failed, pending) = exec.counts();
            tracing::info!(
                "Execution `{}` has {failed} failed, {pending} pending; inspect with `kick execution show {}` or resume with `kick execution --continue`",
                exec.id,
                exec.id
            );
        }
    }

    Ok(())
}

#[tracing::instrument(skip_all)]
async fn action_with<O>(
    o: &mut O,
    stderr: Option<&mut Vec<u8>>,
    cx: &Ctxt<'_>,
    repo: &Repo,
    opts: &Opts,
) -> Result<()>
where
    O: ?Sized + WriteColor,
{
    let id = RStr::new(&opts.id);

    let c = opts.batch_opts.build(cx, repo)?;

    let mut inputs = BTreeMap::new();

    for input in &opts.input {
        let Some((key, value)) = input.split_once('=') else {
            bail!("Inputs must be in the form of `<key>=<value>`")
        };

        inputs.insert(key.to_string(), RString::from(value));
    }

    let action = ActionConfig::new(&cx.os, id)
        .with_inputs(inputs)
        .repo_from_name();

    let batch = action.new_use_batch(&c, id)?;

    let mut session = Session::new(&c);

    if let Some(stderr_buf) = stderr {
        batch
            .commit_buffered(o, stderr_buf, &c, &mut session)
            .await?;
    } else {
        batch.commit(o, &c, &mut session).await?;
    }

    Ok(())
}
