use std::collections::HashSet;
use std::time::Instant;

use anyhow::{Result, bail};
use clap::Parser;
use relative_path::RelativePathBuf;
use termcolor::{Buffer, StandardStream, WriteColor};

use crate::cli::WithRepos;
use crate::commands::{Batch, BatchOptions, Session};
use crate::ctxt::Ctxt;
use crate::execution::{
    Execution, ExecutionItem, ExecutionSpec, ExecutionStore, ItemStatus, RunSpec,
};
use crate::model::Repo;
use crate::release::{Date, ReleaseOpts};
use crate::tui;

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

    if opts.batch_opts.is_interactive() || repo_count <= 1 {
        let mut o = StandardStream::stdout(tui::color_choice());

        with_repos
            .run_direct_async(&label, format_args!("for: {opts:?}"), async |cx, repo| {
                let started = Instant::now();
                let result = run_direct(&mut o, cx, repo, opts, version).await;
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
                    let (stdout, stderr, result) = run_buffered(cx, repo, opts, version).await;
                    let duration_ms = started.elapsed().as_millis() as u64;
                    Ok((repo.path().to_owned(), stdout, stderr, duration_ms, result))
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

#[tracing::instrument(skip_all)]
async fn run_direct(
    o: &mut StandardStream,
    cx: &Ctxt<'_>,
    repo: &Repo,
    opts: &Opts,
    version: Option<(&str, &str)>,
) -> Result<()> {
    run_with(o, None, cx, repo, opts, version).await
}

#[tracing::instrument(skip_all)]
async fn run_buffered(
    cx: &Ctxt<'_>,
    repo: &Repo,
    opts: &Opts,
    version: Option<(&str, &str)>,
) -> (Buffer, Vec<u8>, Result<()>) {
    let mut stdout = tui::stdout_buffer();
    let mut stderr = Vec::new();
    let result = run_with(&mut stdout, Some(&mut stderr), cx, repo, opts, version).await;
    (stdout, stderr, result)
}

async fn run_with<O>(
    o: &mut O,
    mut stderr: Option<&mut Vec<u8>>,
    cx: &Ctxt<'_>,
    repo: &Repo,
    opts: &Opts,
    version: Option<(&str, &str)>,
) -> Result<()>
where
    O: ?Sized + WriteColor,
{
    let mut c = opts.batch_opts.build(cx, repo)?;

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
            bail!("Cannot specify both --first-os and --each-os");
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
            for workflow in w.iter() {
                writeln!(o, "Workflow: {}", workflow.id())?;

                for job in workflow.jobs() {
                    for matrix in job.matrices() {
                        write!(o, "  Job: {}", job.id())?;

                        if let Some(name) = matrix.name()
                            && name != job.id()
                        {
                            write!(o, " ({name})")?;
                        }

                        if matrix.matrix().is_empty() {
                            writeln!(o)?;
                        } else {
                            writeln!(o, " {}", matrix.matrix().display())?;
                        }
                    }
                }
            }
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
        if let Some(stderr_buf) = stderr.as_deref_mut() {
            batch
                .commit_buffered(o, stderr_buf, &c, &mut session)
                .await?;
        } else {
            batch.commit(o, &c, &mut session).await?;
        }
    }

    Ok(())
}
