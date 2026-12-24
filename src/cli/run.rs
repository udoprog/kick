use std::collections::BTreeSet;
use std::io::{self, Write};
use std::iter;
use std::time::Instant;

use clap::Parser;
use fanfare::Scope;
use relative_path::RelativePathBuf;
use termcolor::{Buffer, WriteColor};

use crate::cli::WithRepos;
use crate::commands::{self, Batch, BatchOptions, Colors, LoadedWorkflows, Record, Session};
use crate::ctxt::Ctxt;
use crate::error::{Context, Error, Message, Result};
use crate::execution::{Execution, ExecutionItem, ExecutionSpec, ExecutionStore, RunSpec};
use crate::model::Repo;
use crate::release::{Date, ReleaseOpts};
use crate::terminal;
use crate::tilde::Tilde;
use crate::workflows::Filtered;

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
    /// Run all commands associated with a job in a Github workflow.
    #[arg(long)]
    job: Option<String>,
    /// List all jobs in the Github workflows.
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
    /// The workflows which couldn't be read.
    unread: BTreeSet<String>,
    /// What came out of filtering the matrices of the selected jobs.
    filtered: Filtered,
    /// The number of combinations which are left of these matrices.
    combinations: usize,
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

                if opts.selects_job(workflow.id(), job.id()) {
                    found.is_selected = true;
                    found.filtered.extend(job.filtered());
                    found.combinations = found.combinations.saturating_add(job.combinations());
                }
            }
        }

        found
    }

    fn extend(&mut self, other: Self) {
        self.repos = self.repos.saturating_add(other.repos);
        self.is_selected |= other.is_selected;
        self.workflows.extend(other.workflows);
        self.jobs.extend(other.jobs);
        self.unread.extend(other.unread);
        self.filtered.extend(&other.filtered);
        self.combinations = self.combinations.saturating_add(other.combinations);
    }

    /// Fail if something was asked for, but there is nothing by that name.
    fn check(&self, opts: &Opts) -> Result<()> {
        if self.is_selected {
            return self.check_filters(opts);
        }

        // What was asked for might be in one of these.
        let with_unread = |available_names: String| {
            if self.unread.is_empty() {
                return available_names;
            }

            let unread = self.unread.iter().cloned();
            let unread = available("workflows which couldn't be read", unread);
            format!("{available_names}, and {unread}")
        };

        let workflows = || with_unread(available("workflows", self.workflows.iter().cloned()));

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
                available: with_unread(jobs()),
            },
        };

        Err(message.into())
    }

    /// Fail if a filter matches nothing in the jobs which are selected, or if
    /// nothing is left of them.
    fn check_filters(&self, opts: &Opts) -> Result<()> {
        if opts.workflow.is_none() && opts.job.is_none() {
            return Ok(());
        }

        let filters = || opts.batch_opts.matrix_filters();

        for (key, value) in filters() {
            let mut matched = self.filtered.matched.iter();

            if matched.any(|(k, v)| k == key && v == value) {
                continue;
            }

            let values = self.filtered.values.iter();
            let values = values.filter(|(k, _)| k == key);
            let values = values.map(|(_, value)| value.clone());

            return Err(Message::RunNoSuchMatrixValue {
                filter: format!("{key}={value}"),
                available: available(&format!("values of `{key}`"), values),
            }
            .into());
        }

        if self.combinations == 0 && self.filtered.removed > 0 {
            let filters = filters().map(|(key, value)| format!("{key}={value}"));
            let filters = filters.collect::<Vec<_>>().join("`, `");
            return Err(Message::RunNoMatrixCombination { filters }.into());
        }

        Ok(())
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

    // When continuing, what was asked for might have been in a repo which is
    // done already.
    let is_all = existing
        .as_ref()
        .is_none_or(|existing| existing.items.len() <= repo_count);

    let mut found = Found::default();
    let label = progress_label(opts);
    let label = with_repos.cx().secrets().hide(&label).into_owned();

    let mut owned_execution = if existing.is_none() && repo_count > 0 {
        let cx = with_repos.cx();
        let root = cx.paths.root();
        let root = cx.fs.canonicalize(root).unwrap_or_else(|_| root.to_owned());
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
    let hidden = c.hidden();

    if let Some(command) = &opts.command {
        batches.push(Batch::command(cx.os.clone(), command, &opts.args));
    }

    if opts.workflow.is_some() || opts.job.is_some() || opts.list_jobs {
        let mut w = c.load_github_workflows(repo)?;
        let unread = warn_unread(cx, opts, &mut w)?;

        if opts.list_jobs {
            let mut o = terminal::stdout_buffer();
            list_jobs(&mut o, cx, repo, &w).context(Message::WritingOutput)?;
            let listed = hidden.hide_bytes(o.as_slice());
            terminal::write_output(scope, &listed, &[]);
            record.output(&listed);
        }

        *found = Found::new(opts, &w);
        found.unread = unread;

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
                                matrix = %hidden.hide(&format!("{:?}", matrix.matrix())),
                                error = %hidden.hide(&format!("{error:?}")),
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

/// Warn about files which aren't used and workflows which couldn't be read,
/// returning the latter.
///
/// This fails if one of them was asked for, or if there are no others.
fn warn_unread(
    cx: &Ctxt<'_>,
    opts: &Opts,
    w: &mut LoadedWorkflows<'_, '_>,
) -> Result<BTreeSet<String>> {
    for (path, used) in w.left_out() {
        tracing::warn!(
            "{}: Not used, since there is also `{}`",
            cx.to_path(path).tilde(),
            used.file_name().unwrap_or(used.as_str()),
        );
    }

    let mut unread = BTreeSet::new();

    for (workflow, error) in w.take_unread() {
        if opts.workflow.as_ref() == Some(&workflow) {
            return Err(error).context(Message::RunUnreadWorkflow { workflow });
        }

        tracing::warn!(
            "Skipped a workflow which couldn't be read: {}",
            error.display_chain()
        );

        unread.insert(workflow);
    }

    if opts.workflow.is_none() && w.is_empty() && !unread.is_empty() {
        return Err(Message::RunNoReadableWorkflow.into());
    }

    Ok(unread)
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
            let connector = if idx.saturating_add(1) == len {
                "└─"
            } else {
                "├─"
            };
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
    use terrarium::{Filesystem, Memory};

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
        let files = repos.iter().map(|(repo, workflow, job)| {
            let source = format!(
                "jobs: {{{job}: {{runs-on: ubuntu-latest, steps: [{{run: echo {repo}}}]}}}}"
            );
            (*repo, format!("{workflow}.yml"), source)
        });

        run_files(&files.collect::<Vec<_>>(), args)
    }

    /// Like [`run`], but with the name and the contents of each workflow, where
    /// those of the same repo come after each other.
    fn run_files(files: &[(&str, String, String)], args: &[&str]) -> (String, Option<String>) {
        let fs = Filesystem::from(Memory::new());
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

        let loaded = config::load_all_with(&fs, paths, &templating, &defaults, None);
        let mut sets = RepoSets::new(&fs, "/sets", "/tmp-sets").unwrap();
        let store = ExecutionStore::new(&fs, None, root);
        let overlay = Overlay::new(&fs);

        for (repo, name, source) in files {
            let path = root.join(format!("{repo}/.github/workflows/{name}"));
            overlay
                .write(&path, source.clone().into_bytes(), 0)
                .unwrap();
        }

        let mut repos = files.iter().map(|&(repo, ..)| repo).collect::<Vec<_>>();
        repos.dedup();

        let repos = repos
            .into_iter()
            .map(|repo| Repo::new([RepoSource::Config(repo.into())], repo.into(), None))
            .collect::<Vec<_>>();

        let mut system = System::default();
        system.bash.push(Generic::new("bash".into()));

        let args = ["run", "--dry-run"].iter().chain(args);
        let opts = Opts::try_parse_from(args).unwrap();

        let run = async |scope| {
            let cx = Ctxt {
                fs: &fs,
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

    fn file<'a>(repo: &'a str, name: &str, source: &str) -> (&'a str, String, String) {
        (repo, name.to_owned(), source.to_owned())
    }

    /// Valid on GitHub, but the runner is only known once another job is done.
    const UNREAD: &str = "
jobs:
  late:
    runs-on: ${{ fromJSON(needs.x.outputs.y) }}
    steps: [{run: echo late}]
";

    const CI: &str = "jobs: {test: {runs-on: ubuntu-latest, steps: [{run: echo ran}]}}";

    #[test]
    fn workflow_which_cannot_be_read_does_not_stop_the_others() {
        let files = [file("a", "bad.yml", UNREAD), file("a", "ci.yml", CI)];

        for args in [&["--workflow", "ci"][..], &["--job", "test"]] {
            let (shown, error) = run_files(&files, args);
            assert_eq!(error, None, "{args:?}");
            assert!(shown.contains("echo ran"), "{args:?}: {shown}");
            assert!(shown.contains("bad.yml"), "{args:?}: {shown}");
            assert!(shown.contains("Building job `late`"), "{args:?}: {shown}");
        }

        let (shown, error) = run_files(&files, &["--list-jobs"]);
        assert_eq!(error, None);
        assert!(shown.contains("test"), "{shown}");

        for (args, expected) in [
            (&["--workflow", "bad"][..], "Could not read workflow `bad`"),
            (
                &["--job", "late"],
                "There is no job `late`, the jobs are: `ci / test`, and the workflows which \
                 couldn't be read are: `bad`",
            ),
            (
                &["--workflow", "nope"],
                "There is no workflow `nope`, the workflows are: `ci`, and the workflows which \
                 couldn't be read are: `bad`",
            ),
        ] {
            let (shown, error) = run_files(&files, args);
            let error = error.unwrap();
            assert!(error.contains(expected), "{args:?}: {error}");
            assert!(!shown.contains("echo ran"), "{args:?}: {shown}");
        }
    }

    #[test]
    fn nothing_but_workflows_which_cannot_be_read_fails() {
        let files = [file("a", "bad.yml", UNREAD), file("a", "worse.yml", "- a")];

        for args in [&["--job", "late"][..], &["--list-jobs"]] {
            let (shown, error) = run_files(&files, args);
            let error = error.unwrap();
            assert!(
                error.contains("None of the workflows could be read"),
                "{args:?}: {error}"
            );
            assert!(shown.contains("Root is not a mapping"), "{args:?}: {shown}");
        }
    }

    #[test]
    fn workflow_which_cannot_be_read_only_matters_in_its_repo() {
        let files = [
            file("a", "bad.yml", UNREAD),
            file("a", "ci.yml", CI),
            file("b", "bad.yml", CI),
        ];

        let (shown, error) = run_files(&files, &["--workflow", "ci"]);
        assert_eq!(error, None, "{shown}");
        assert!(shown.contains("echo ran"), "{shown}");

        let (shown, error) = run_files(&files, &["--workflow", "bad"]);
        assert!(error.is_some());
        assert!(shown.contains("Could not read workflow `bad`"), "{shown}");
        assert!(shown.contains("echo ran"), "{shown}");
    }

    #[test]
    fn filter_which_matches_nothing_fails() {
        let ci = "
jobs:
  test:
    runs-on: ubuntu-latest
    strategy: {matrix: {os: [linux, mac], v: [1, 2], exclude: [{os: mac, v: 1}]}}
    steps: [{run: 'echo ${{ matrix.os }} ${{ matrix.v }}'}]
  other:
    runs-on: ubuntu-latest
    strategy: {matrix: {os: [bsd]}}
    steps: [{run: 'echo ${{ matrix.os }}'}]
  plain:
    runs-on: ubuntu-latest
    steps: [{run: echo plain}]
";

        let one = [file("a", "ci.yml", ci)];
        let two = [file("a", "ci.yml", ci), file("b", "ci.yml", CI)];

        for files in [&one[..], &two] {
            for (args, expected) in [
                (
                    &["--job", "test", "--matrix-filter", "os=typo"][..],
                    "No matrix has `os=typo`, the values of `os` are: `linux`, `mac`",
                ),
                (
                    &["--workflow", "ci", "--matrix-filter", "os=typo"],
                    "No matrix has `os=typo`, the values of `os` are: `bsd`, `linux`, `mac`",
                ),
                (
                    &["--job", "test", "--matrix-filter", "typo=linux"],
                    "No matrix has `typo=linux`, there are no values of `typo`",
                ),
            ] {
                let (_, error) = run_files(files, args);
                let error = error.unwrap_or_default();
                assert!(error.contains(expected), "{args:?}: {error}");
            }

            // Only one of the jobs has the value.
            let args = ["--workflow", "ci", "--matrix-filter", "os=bsd"];
            let (shown, error) = run_files(files, &args);
            assert_eq!(error, None, "{shown}");
            assert!(shown.contains("echo bsd"), "{shown}");
            assert!(shown.contains("echo plain"), "{shown}");
            assert!(!shown.contains("echo linux"), "{shown}");
        }
    }

    #[test]
    fn filters_which_leave_nothing_together_fail() {
        let ci = "
jobs:
  test:
    runs-on: ubuntu-latest
    strategy: {matrix: {os: [linux, mac], v: [1, 2], exclude: [{os: mac, v: 1}]}}
    steps: [{run: echo ran}]
";

        let filters = ["--matrix-filter=os=mac", "--matrix-filter=v=1"];
        let (shown, error) = run_files(
            &[file("a", "ci.yml", ci)],
            &["--job=test", filters[0], filters[1]],
        );

        let expected = "No matrix has a combination which matches every filter: `os=mac`, `v=1`";
        assert!(error.unwrap().contains(expected), "{shown}");
    }

    #[test]
    fn workflow_which_another_file_is_used_for_is_warned_about() {
        let other = CI.replace("ran", "other");
        let files = [file("a", "ci.yaml", &other), file("a", "ci.yml", CI)];

        let (shown, error) = run_files(&files, &["--job", "test"]);
        assert_eq!(error, None);
        assert!(
            shown.contains("ci.yaml: Not used, since there is also `ci.yml`"),
            "{shown}"
        );
        assert!(shown.contains("echo ran"), "{shown}");
        assert!(!shown.contains("echo other"), "{shown}");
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
