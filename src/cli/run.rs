use std::collections::HashSet;
use std::io::{self, Write};
use std::iter;
use std::time::Instant;

use clap::Parser;
use fanfare::Scope;
use relative_path::RelativePathBuf;
use termcolor::{Buffer, WriteColor};

use crate::cli::WithRepos;
use crate::commands::{Batch, BatchOptions, Colors, LoadedWorkflows, Record, Session};
use crate::ctxt::Ctxt;
use crate::error::{Context, Error, Message, Result};
use crate::execution::{
    Execution, ExecutionItem, ExecutionSpec, ExecutionStore, ItemStatus, RunSpec,
};
use crate::model::Repo;
use crate::release::{Date, ReleaseOpts};
use crate::terminal;

#[derive(Default, Debug, Clone, Parser)]
pub(crate) struct Opts {
    /// Command to run.
    command: Option<String>,
    /// Arguments to pass to the run command.
    #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
    args: Vec<String>,
    #[command(flatten)]
    pub(crate) batch_opts: BatchOptions,
    /// If the specified operating system is different for the repo, execute the
    /// command using a compatibility layer which is appropriate for a supported
    /// operating system.
    ///
    /// * On Windows, if a project is Linux-specific WSL will be used.
    #[arg(long)]
    first_os: bool,
    /// Executes the command over all supported operating systems.
    #[arg(long)]
    each_os: bool,
    /// Run commands associated with a Github workflow.
    #[arg(long)]
    workflow: Option<String>,
    /// Run all commands associated with a Github workflows job.
    #[arg(long)]
    job: Option<String>,
    /// List all jobs associated with a Github workflows.
    #[arg(long)]
    list_jobs: bool,
    /// Only runs command on the current OS.
    ///
    /// When loading workflows, this causes the `runs-on` directive to be
    /// effectively ignored.
    #[arg(long)]
    same_os: bool,
    /// Environment variable to set containing the version string if a version
    /// is specified.
    ///
    /// This defaults to KICK_VERSION.
    #[arg(long)]
    version_env: Option<String>,
    /// The version produced should be in MSI format.
    #[arg(long)]
    version_msi: bool,
    #[clap(flatten)]
    release: ReleaseOpts,
}

/// What came out of running in a repo, and for how many milliseconds.
type Outcome = (RelativePathBuf, Record, u64, Result<()>);

pub(crate) async fn entry<'repo>(
    with_repos: &mut WithRepos<'repo>,
    opts: &Opts,
    store: &ExecutionStore,
    global_repos: bool,
) -> Result<()> {
    let today = Date::today()?;
    let version = opts.release.try_env_argument(with_repos.cx().env, today)?;
    let version_str = match version {
        Some(version) if opts.version_msi => Some(version.msi_version()?),
        Some(version) => Some(version.to_string()),
        None => None,
    };

    run_plan(
        with_repos,
        opts,
        version_str.as_deref(),
        store,
        None,
        global_repos,
    )
    .await
}

pub(crate) async fn continue_plan<'repo>(
    with_repos: &mut WithRepos<'repo>,
    spec: &RunSpec,
    store: &ExecutionStore,
    execution: &mut Execution,
) -> Result<()> {
    let opts = Opts {
        command: spec.command.clone(),
        args: spec.args.clone(),
        batch_opts: BatchOptions::from_spec(&spec.batch)?,
        first_os: spec.first_os,
        each_os: spec.each_os,
        workflow: spec.workflow.clone(),
        job: spec.job.clone(),
        list_jobs: spec.list_jobs,
        same_os: spec.same_os,
        version_env: spec.version_env.clone(),
        version_msi: spec.version_msi,
        release: ReleaseOpts::default(),
    };

    let global = execution.global;
    run_plan(
        with_repos,
        &opts,
        spec.version.as_deref(),
        store,
        Some(execution),
        global,
    )
    .await
}

async fn run_plan<'repo>(
    with_repos: &mut WithRepos<'repo>,
    opts: &Opts,
    version_value: Option<&str>,
    store: &ExecutionStore,
    existing: Option<&mut Execution>,
    global_repos: bool,
) -> Result<()> {
    let version_env = opts.version_env.as_deref().unwrap_or("KICK_VERSION");
    let version = version_value.map(|v| (version_env, v));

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
    let label = progress_label(opts);

    let mut owned_execution = if existing.is_none() && repo_count > 0 {
        let root = with_repos.cx().paths.root();
        let root = root.canonicalize().unwrap_or_else(|_| root.to_owned());
        let spec = ExecutionSpec::Run(RunSpec {
            command: opts.command.clone(),
            args: opts.args.clone(),
            batch: opts.batch_opts.to_spec(),
            first_os: opts.first_os,
            each_os: opts.each_os,
            workflow: opts.workflow.clone(),
            job: opts.job.clone(),
            list_jobs: opts.list_jobs,
            same_os: opts.same_os,
            version_env: opts.version_env.clone(),
            version_msi: opts.version_msi,
            version: version_value.map(str::to_owned),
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

    let what = task_label(opts);
    let hint = format!("for: {opts:?}");

    let mut report = |(repo, record, duration_ms, result): Outcome| {
        if let Some(exec) = execution.as_deref_mut() {
            let (status, error) = match &result {
                Ok(()) => (ItemStatus::Succeeded, None),
                Err(err) => (ItemStatus::Failed, Some(err.display_chain().to_string())),
            };

            exec.record_outcome(
                &repo,
                status,
                record.into_bytes(),
                Vec::new(),
                error,
                duration_ms,
            );
        }

        result
    };

    let alone = opts.batch_opts.is_interactive() || repo_count <= 1;

    let run = async |scope: &Scope, cx: &Ctxt<'_>, repo: &Repo| {
        let started = Instant::now();
        let mut record = Record::default();

        let result = run_with(scope, &mut record, cx, repo, opts, version, alone).await;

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

fn progress_label(opts: &Opts) -> String {
    if let Some(command) = &opts.command {
        if opts.args.is_empty() {
            format!("Running `{command}`")
        } else {
            format!("Running `{command} {}`", opts.args.join(" "))
        }
    } else if let Some(workflow) = &opts.workflow {
        format!("Running workflow `{workflow}`")
    } else if let Some(job) = &opts.job {
        format!("Running job `{job}`")
    } else if opts.list_jobs {
        String::from("Listing jobs")
    } else {
        String::from("Running commands")
    }
}

/// What is being run, as it is shown to the user.
fn task_label(opts: &Opts) -> String {
    /// Longer commands are cut off.
    const MAX_CHARS: usize = 60;

    let label = if let Some(command) = &opts.command {
        iter::once(command)
            .chain(&opts.args)
            .map(String::as_str)
            .collect::<Vec<_>>()
            .join(" ")
    } else {
        match (&opts.workflow, &opts.job) {
            (Some(workflow), Some(job)) => format!("job {workflow} / {job}"),
            (Some(workflow), None) => format!("workflow {workflow}"),
            (None, Some(job)) => format!("job {job}"),
            (None, None) => String::from("list jobs"),
        }
    };

    match label.char_indices().nth(MAX_CHARS) {
        Some((end, _)) => format!("{}…", label.get(..end).unwrap_or_default()),
        None => label,
    }
}

#[tracing::instrument(skip_all)]
async fn run_with(
    scope: &Scope,
    record: &mut Record,
    cx: &Ctxt<'_>,
    repo: &Repo,
    opts: &Opts,
    version: Option<(&str, &str)>,
    alone: bool,
) -> Result<()> {
    let mut c = opts.batch_opts.build(cx, repo)?;
    c.set_alone(alone);

    if let Some((env, version)) = version {
        c.set_env(env, version);
    }

    let mut all_workflows = false;
    let mut filter_workflows = HashSet::new();
    let mut all_jobs = false;
    let mut filter_jobs = HashSet::new();

    if let Some(workflow) = &opts.workflow {
        filter_workflows.insert(workflow.clone());
        all_jobs = true;
    }

    if let Some(job) = &opts.job {
        filter_jobs.insert(job.clone());
        // NB: If no workflow is specified we must enable all workflows to
        // ensure that the specified job is run.
        all_workflows = opts.workflow.is_none();
        all_jobs = false;
    }

    if opts.first_os || opts.each_os {
        if opts.first_os && opts.each_os {
            return Err(Error::new(Message::RunConflictingOsFlags));
        }

        let limit = if opts.first_os { 1 } else { usize::MAX };

        for os in cx.config.os(repo).into_iter().take(limit) {
            c.add_os(os)?;
        }
    }

    let mut batches = Vec::new();

    if let Some(command) = &opts.command {
        batches.push(Batch::command(cx.os.clone(), command, &opts.args));
    }

    if opts.workflow.is_some() || opts.job.is_some() || opts.list_jobs {
        let w = c.load_github_workflows(repo)?;

        if opts.list_jobs {
            let mut o = terminal::stdout_buffer();
            list_jobs(&mut o, cx, repo, &w).context(Message::WritingOutput)?;
            terminal::write_output(scope, o.as_slice(), &[]);
            record.output(o.as_slice());
        }

        if opts.workflow.is_some() || opts.job.is_some() {
            for workflow in w.iter() {
                if !all_workflows && !filter_workflows.contains(workflow.id()) {
                    continue;
                }

                for job in workflow.jobs() {
                    if !all_jobs && !filter_jobs.contains(job.id()) {
                        continue;
                    }

                    if let Some(uses) = job.uses() {
                        tracing::warn!(
                            "{} / {}: Skipped, running the reusable workflow `{uses}` isn't supported",
                            workflow.id(),
                            job.id(),
                        );
                        continue;
                    }

                    for matrix in job.matrices() {
                        match matrix.build(None, opts.same_os, &cx.os) {
                            Ok(batch) => {
                                batches.push(batch);
                            }
                            Err(error) => {
                                tracing::warn!(
                                    workflow.id = workflow.id(),
                                    job.id = job.id(),
                                    matrix = ?matrix.matrix(),
                                    ?error,
                                    "Failed to build job",
                                );
                            }
                        }
                    }
                }
            }
        }
    }

    let mut session = Session::new(&c);

    for batch in batches {
        batch.commit(scope, record, &c, &mut session).await?;
    }

    Ok(())
}

/// Write the jobs of the given workflows.
fn list_jobs(
    o: &mut Buffer,
    cx: &Ctxt<'_>,
    repo: &Repo,
    w: &LoadedWorkflows<'_, '_>,
) -> io::Result<()> {
    let colors = Colors::new();
    let repo_display = cx.display(repo.path()).to_string();
    let repo_display = if repo_display.is_empty() {
        "."
    } else {
        repo_display.as_str()
    };

    let workflows: Vec<_> = w.iter().collect();
    if !workflows.is_empty() {
        o.set_color(&colors.accent)?;
        write!(o, "▸ ")?;
        o.reset()?;
        o.set_color(&colors.title)?;
        writeln!(o, "{repo_display}")?;
        o.reset()?;
    }

    for workflow in workflows {
        write!(o, "  ")?;
        o.set_color(&colors.accent)?;
        writeln!(o, "{}", workflow.id())?;
        o.reset()?;

        let mut entries = Vec::new();
        for job in workflow.jobs() {
            let job_id = job.id().to_owned();

            if let Some(uses) = job.uses() {
                let name = format!("not supported, uses {uses}");
                entries.push((job_id, Some(name), None));
                continue;
            }

            for matrix in job.matrices() {
                let name = matrix
                    .name()
                    .filter(|n| *n != job_id.as_str())
                    .map(|n| n.to_string());
                let matrix_str = if matrix.matrix().is_empty() {
                    None
                } else {
                    Some(matrix.matrix().display().to_string())
                };
                entries.push((job_id.clone(), name, matrix_str));
            }
        }

        let len = entries.len();
        for (idx, (job_id, name, matrix_str)) in entries.into_iter().enumerate() {
            let connector = if idx + 1 == len { "└─" } else { "├─" };
            write!(o, "    ")?;
            o.set_color(&colors.muted)?;
            write!(o, "{connector} ")?;
            o.reset()?;

            o.set_color(&colors.title)?;
            write!(o, "{job_id}")?;
            o.reset()?;

            if let Some(name) = name {
                o.set_color(&colors.muted)?;
                write!(o, " ({name})")?;
                o.reset()?;
            }

            if let Some(matrix_str) = matrix_str {
                write!(o, " ")?;
                o.set_color(&colors.matrix)?;
                write!(o, "{matrix_str}")?;
                o.reset()?;
            }

            writeln!(o)?;
        }
    }

    Ok(())
}
