use std::collections::BTreeSet;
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
use crate::execution::{Execution, ExecutionItem, ExecutionSpec, ExecutionStore, RunSpec};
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
type Outcome = (RelativePathBuf, Record, u64, Found, Result<()>);

/// What there was for `--workflow` and `--job` to select from.
#[derive(Default)]
struct Found {
    /// The number of repos whose workflows were looked through.
    repos: usize,
    is_selected: bool,
    workflows: BTreeSet<String>,
    /// The jobs which there are, with the workflow of each.
    jobs: BTreeSet<(String, String)>,
}

impl Found {
    fn new(opts: &Opts, w: &LoadedWorkflows<'_, '_>) -> Self {
        let mut found = Self {
            repos: 1,
            ..Self::default()
        };

        for workflow in w.iter() {
            found.workflows.insert(workflow.id().to_owned());
            found.is_selected |= opts.job.is_none() && opts.selects_workflow(workflow.id());

            for job in workflow.jobs() {
                let names = (workflow.id().to_owned(), job.id().to_owned());
                found.jobs.insert(names);
                found.is_selected |= opts.selects_job(workflow.id(), job.id());
            }
        }

        found
    }

    fn extend(&mut self, other: Self) {
        self.repos = self.repos.saturating_add(other.repos);
        self.is_selected |= other.is_selected;
        self.workflows.extend(other.workflows);
        self.jobs.extend(other.jobs);
    }

    /// Fail if something was asked for, but there is nothing by that name.
    fn check(&self, opts: &Opts) -> Result<()> {
        if self.is_selected {
            return Ok(());
        }

        let workflows = || available("workflows", self.workflows.iter().cloned());

        let jobs = || {
            let jobs = self.jobs.iter();
            let jobs = jobs.filter(|(workflow, _)| opts.selects_workflow(workflow));
            available(
                "jobs",
                jobs.map(|(workflow, job)| format!("{workflow} / {job}")),
            )
        };

        let message = match (&opts.workflow, &opts.job) {
            (None, None) => return Ok(()),
            (Some(workflow), Some(job)) if self.workflows.contains(workflow) => {
                Message::RunNoSuchJobInWorkflow {
                    job: job.clone(),
                    workflow: workflow.clone(),
                    available: jobs(),
                }
            }
            (Some(workflow), _) => Message::RunNoSuchWorkflow {
                workflow: workflow.clone(),
                available: workflows(),
            },
            (None, Some(job)) => Message::RunNoSuchJob {
                job: job.clone(),
                available: jobs(),
            },
        };

        Err(message.into())
    }
}

/// Tell which names there are, up to a limit.
fn available(what: &str, mut names: impl Iterator<Item = String>) -> String {
    const MAX_NAMES: usize = 20;

    let shown = names.by_ref().take(MAX_NAMES).collect::<Vec<_>>();

    if shown.is_empty() {
        return format!("there are no {what}");
    }

    let shown = shown.join("`, `");

    match names.count() {
        0 => format!("the {what} are: `{shown}`"),
        rest => format!("the {what} are: `{shown}` and {rest} more"),
    }
}

impl Opts {
    /// The options as they can be shown and stored, without secrets.
    fn redacted(&self) -> Self {
        Self {
            batch_opts: self.batch_opts.redacted(),
            ..self.clone()
        }
    }

    fn selects_workflow(&self, workflow: &str) -> bool {
        self.workflow.as_deref().is_none_or(|id| id == workflow)
    }

    /// Test if a job is to be run, which is every one of a workflow if only
    /// that is asked for.
    fn selects_job(&self, workflow: &str, job: &str) -> bool {
        (self.workflow.is_some() || self.job.is_some())
            && self.selects_workflow(workflow)
            && self.job.as_deref().is_none_or(|id| id == job)
    }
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

    // When continuing, what was asked for might have been in a repo which is
    // done already.
    let is_all = existing
        .as_ref()
        .is_none_or(|existing| existing.items.len() <= repo_count);

    let mut found = Found::default();
    let label = progress_label(opts);
    let label = with_repos.cx().secrets().hide(&label).into_owned();

    let mut owned_execution = if existing.is_none() && repo_count > 0 {
        let root = with_repos.cx().paths.root();
        let root = root.canonicalize().unwrap_or_else(|_| root.to_owned());
        let redirect = with_repos.cx().paths.redirect;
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
        let exec = Execution::new(label.clone(), root, redirect, global_repos, spec, items);
        if let Err(error) = store.save(&exec) {
            tracing::debug!(?error, "Failed to save initial execution plan");
        }
        Some(exec)
    } else {
        None
    };

    let mut execution = existing.or(owned_execution.as_mut());

    let what = task_label(opts);
    let hint = format!("for: {:?}", opts.redacted());

    let mut report = |(repo, record, duration_ms, of_repo, result): Outcome| {
        found.extend(of_repo);

        if let Some(exec) = execution.as_deref_mut() {
            store.record(exec, &repo, &result, record.into_bytes(), duration_ms);
        }

        result
    };

    let alone = opts.batch_opts.is_interactive() || repo_count <= 1;

    let run = async |scope: &Scope, cx: &Ctxt<'_>, repo: &Repo| {
        let started = Instant::now();
        let mut record = Record::default();

        // With several repos it is normal for some not to have the job.
        let mut found = Found::default();
        let is_only = is_all && repo_count == 1;

        let result = run_with(
            scope,
            &mut record,
            &mut found,
            cx,
            repo,
            opts,
            version,
            alone,
            is_only,
        )
        .await;

        let duration_ms = started.elapsed().as_millis() as u64;
        (repo.path().to_owned(), record, duration_ms, found, result)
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

    // A repo which couldn't be looked through has failed already.
    if is_all && repo_count > 1 && found.repos == repo_count {
        found.check(opts)?;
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
#[allow(clippy::too_many_arguments)]
async fn run_with(
    scope: &Scope,
    record: &mut Record,
    found: &mut Found,
    cx: &Ctxt<'_>,
    repo: &Repo,
    opts: &Opts,
    version: Option<(&str, &str)>,
    alone: bool,
    is_only: bool,
) -> Result<()> {
    let mut c = opts.batch_opts.build(cx, repo)?;
    c.set_alone(alone);

    if let Some((env, version)) = version {
        c.set_env(env, version);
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

        *found = Found::new(opts, &w);

        if is_only {
            found.check(opts)?;
        }

        for workflow in w.iter() {
            for job in workflow.jobs() {
                if !opts.selects_job(workflow.id(), job.id()) {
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

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::process::ExitCode;
    use std::sync::atomic::AtomicBool;
    use std::sync::{Arc, Mutex};

    use clap::Parser;

    use super::{ExecutionStore, Opts, available, entry};
    use crate::cli::WithRepos;
    use crate::config::{self, Distribution, Os};
    use crate::ctxt::{Ctxt, Paths};
    use crate::env::Env;
    use crate::model::{Repo, RepoSource};
    use crate::overlay::Overlay;
    use crate::repo_sets::RepoSets;
    use crate::system::{Generic, System};
    use crate::templates::Templating;
    use crate::terminal;

    /// Dry run `kick run` with the given arguments over repos which each have a
    /// workflow with a job, returning what is shown and why it failed.
    fn run(repos: &[(&str, &str, &str)], args: &[&str]) -> (String, Option<String>) {
        let dir = tempfile::tempdir().unwrap();
        let root = Path::new("/nonexistent");
        let templating = Templating::new().unwrap();
        let defaults = config::defaults();

        let paths = Paths {
            root,
            current: None,
            config: None,
            cache: Some(Path::new("/nonexistent/cache")),
            redirect: None,
            home: None,
        };

        let loaded = config::load_all_with(paths, &templating, &defaults, None);
        let mut sets = RepoSets::new(root.join("sets"), root.join("tmp-sets")).unwrap();
        let store = ExecutionStore::new(None, dir.path());
        let overlay = Overlay::new();

        for (repo, workflow, job) in repos {
            let path = root.join(format!("{repo}/.github/workflows/{workflow}.yml"));
            let source = format!(
                "jobs: {{{job}: {{runs-on: ubuntu-latest, steps: [{{run: echo {repo}}}]}}}}"
            );
            overlay.write(&path, source.into_bytes(), 0).unwrap();
        }

        let repos = repos
            .iter()
            .map(|&(repo, ..)| Repo::new([RepoSource::Config(repo.into())], repo.into(), None))
            .collect::<Vec<_>>();

        let mut system = System::default();
        system.bash.push(Generic::new("bash".into()));

        let args = ["run", "--dry-run"].iter().chain(args);
        let opts = Opts::try_parse_from(args).unwrap();

        let run = async |scope| {
            let cx = Ctxt {
                term: Arc::new(AtomicBool::new(false)),
                system: &system,
                git_credentials: &None,
                os: Os::Linux,
                dist: Distribution::Other,
                paths,
                config: &loaded.config,
                repos: &repos,
                rustc_version: None,
                warnings: Mutex::default(),
                changes: Mutex::default(),
                env: &Env::new(),
                overlay,
            };

            let mut with_repos = WithRepos::new(&scope, cx, &mut sets, 1);
            let result = entry(&mut with_repos, &opts, &store, false).await;
            let error = result.err().map(|error| error.display_chain().to_string());
            (error, with_repos.cx().outcome())
        };

        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();

        let ((error, outcome), shown) = runtime.block_on(terminal::capture_async(0, run));
        let failed = error.is_some() || outcome != ExitCode::SUCCESS;
        let shown = shown.to_string();
        (shown.clone(), failed.then(|| error.unwrap_or(shown)))
    }

    #[test]
    fn name_which_matches_nothing_fails() {
        let one = &[("a", "ci", "test")][..];
        let two = &[("a", "ci", "test"), ("b", "release", "build")][..];

        for (repos, args, expected) in [
            (
                one,
                &["--job", "nope"][..],
                "There is no job `nope`, the jobs are: `ci / test`",
            ),
            (
                one,
                &["--workflow", "nope"],
                "There is no workflow `nope`, the workflows are: `ci`",
            ),
            (
                one,
                &["--workflow", "nope", "--job", "test"],
                "There is no workflow `nope`, the workflows are: `ci`",
            ),
            (
                two,
                &["--job", "nope"],
                "There is no job `nope`, the jobs are: `ci / test`, `release / build`",
            ),
            (
                two,
                &["--workflow", "nope"],
                "There is no workflow `nope`, the workflows are: `ci`, `release`",
            ),
            (
                two,
                &["--workflow", "ci", "--job", "build"],
                "There is no job `build` in workflow `ci`, the jobs are: `ci / test`",
            ),
        ] {
            let (shown, error) = run(repos, args);
            let error = error.unwrap();
            assert!(error.contains(expected), "{args:?}: {error}");
            assert!(!shown.contains("echo"), "{args:?}: {shown}");
        }
    }

    #[test]
    fn name_only_has_to_match_in_one_of_the_repos() {
        let repos = [("a", "ci", "test"), ("b", "release", "build")];

        for args in [
            &["--job", "test"][..],
            &["--workflow", "ci"],
            &["--workflow", "ci", "--job", "test"],
        ] {
            let (shown, error) = run(&repos, args);
            assert_eq!(error, None, "{args:?}");
            assert!(shown.contains("echo a"), "{args:?}: {shown}");
            assert!(!shown.contains("echo b"), "{args:?}: {shown}");
        }
    }

    #[test]
    fn redacted_hides_values_of_environment() {
        let args = ["run", "-E", "SECRET=hunter2", "-E", "PASSED", "true"];
        let opts = Opts::try_parse_from(args).unwrap();

        let shown = format!("{:?}", opts.redacted());
        assert!(!shown.contains("hunter2"), "{shown}");
        assert!(shown.contains(r#"["SECRET=***", "PASSED"]"#), "{shown}");
    }

    #[test]
    fn available_names_are_limited() {
        let names = |n: usize| (0..n).map(|n| n.to_string());
        assert_eq!(available("jobs", names(0)), "there are no jobs");
        assert_eq!(available("jobs", names(2)), "the jobs are: `0`, `1`");
        assert!(available("jobs", names(22)).ends_with("`18`, `19` and 2 more"));
    }
}
