use std::collections::BTreeMap;
use std::time::Instant;

use crate::error::{Message, Result};
use clap::Parser;
use fanfare::Scope;
use relative_path::RelativePathBuf;

use crate::commands::{self, ActionConfig, BatchOptions, Record, Session, redact_value};
use crate::ctxt::Ctxt;
use crate::execution::{Execution, ExecutionItem, ExecutionSpec, ExecutionStore, GithubActionSpec};
use crate::model::Repo;
use crate::rstr::{RStr, RString};

use crate::cli::WithRepos;

#[derive(Default, Debug, Clone, Parser)]
pub(crate) struct Opts {
    #[command(flatten)]
    pub(crate) batch_opts: BatchOptions,
    /// The action to run, as `<owner>/<repo>[/<path>]@<version>`, such as
    /// `actions/cache/restore@v4`.
    id: String,
    /// Inputs to the action, each in `key=value` form.
    input: Vec<String>,
}

impl Opts {
    /// The options as they can be shown and stored, without secrets.
    fn redacted(&self) -> Self {
        Self {
            batch_opts: self.batch_opts.redacted(),
            input: self.input.iter().map(|s| redact_value(s)).collect(),
            ..self.clone()
        }
    }
}

/// What came out of running in a repo, and for how many milliseconds.
type Outcome = (RelativePathBuf, Record, u64, Result<()>);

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
    commands::remove_abandoned(with_repos.cx());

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
    let label = with_repos.cx().secrets().hide(&label).into_owned();

    let mut owned_execution = if existing.is_none() && repo_count > 0 {
        let cx = with_repos.cx();
        let root = cx.paths.root();
        let root = cx.fs.canonicalize(root).unwrap_or_else(|_| root.to_owned());
        let redirect = with_repos.cx().paths.redirect;
        let spec = ExecutionSpec::GithubAction(GithubActionSpec {
            id: opts.id.clone(),
            input: opts.input.clone(),
            batch: opts.batch_opts.to_spec(),
        });
        let items = repos_meta
            .into_iter()
            .map(|(repo, display)| ExecutionItem::pending(repo, display))
            .collect();
        let exec = Execution::new(label.clone(), root, redirect, global_repos, spec, items);
        if let Err(error) = store.save(&exec) {
            tracing::debug!(?error, "Failed to save initial execution plan");
        }
        Some(exec)
    } else {
        None
    };

    let mut execution = existing.or(owned_execution.as_mut());

    let what = format!("action {}", opts.id);
    let hint = format!("for: {:?}", opts.redacted());

    let mut report = |(repo, record, duration_ms, result): Outcome| -> Result<()> {
        if let Some(exec) = execution.as_deref_mut() {
            store.record(exec, &repo, &result, record.into_bytes(), duration_ms);
        }

        result
    };

    let alone = opts.batch_opts.is_interactive() || repo_count <= 1;

    let run = async |scope: &Scope, cx: &Ctxt<'_>, repo: &Repo| {
        let started = Instant::now();
        let mut record = Record::default();

        let result = action_with(scope, &mut record, cx, repo, opts, alone).await;

        let duration_ms = started.elapsed().as_millis() as u64;
        (repo.path().to_owned(), record, duration_ms, result)
    };

    if alone {
        with_repos
            .run_direct_async(what, hint, async |scope, cx, repo| {
                report(run(scope, cx, repo).await)
            })
            .await?;
    } else {
        with_repos
            .run_async(
                what,
                hint,
                async |scope, cx, repo| Ok(run(scope, cx, repo).await),
                report,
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
async fn action_with(
    scope: &Scope,
    record: &mut Record,
    cx: &Ctxt<'_>,
    repo: &Repo,
    opts: &Opts,
    alone: bool,
) -> Result<()> {
    let id = RStr::new(&opts.id);

    let mut c = opts.batch_opts.build(cx, repo)?;
    c.set_alone(alone);

    let mut inputs = BTreeMap::new();

    for input in &opts.input {
        let Some((key, value)) = input.split_once('=') else {
            return Err(Message::GithubActionBadInput.into());
        };

        inputs.insert(key.to_string(), RString::from(value));
    }

    let action = ActionConfig::new(&cx.os, id)
        .with_inputs(inputs)
        .repo_from_name();

    let batch = action.new_use_batch(&c, id)?;

    let mut session = Session::new(&c);

    batch.commit(scope, record, &c, &mut session).await?;

    Ok(())
}
