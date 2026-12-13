use std::borrow::Cow;
use std::collections::{BTreeSet, HashSet};
use std::env;
use std::ffi::OsString;
use std::fmt;
use std::fs;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::rc::Rc;
use std::str;

use anyhow::{Context, Result, anyhow, bail};
use relative_path::{Component, RelativePath};

use crate::cli::ReportedError;
use crate::config::Distribution;
use crate::config::Os;
use crate::process::{Command, MergedOutput, OsArg};
use crate::rstr::{RStr, RString};
use crate::shell::Shell;
use crate::tui::{self, CommandLog};
use crate::workflows::{Matrix, Step};

use super::report::{self, Presented};
use super::scheduler::Next;
use super::{
    ActionConfig, Env, Record, Run, RunKind, RunOn, Schedule, ScheduleBasicCommand, ScheduleGroup,
    ScheduleUse, Scheduler, Session, SessionConfig,
};
use crate::tilde::Tilde;

const WINDOWS_BASH_MESSAGE: &str = r#"Bash is not installed by default on Windows!

To install it, consider:
* Run: winget install msys2.msys2
* Install manually from https://www.msys2.org/

If you install it in a non-standard location (other than C:\\msys64),
make sure that its usr/bin directory is in the system PATH."#;

enum BatchKind {
    /// A plain command run via `kick run <cmd> [args...]`.
    Command,
    /// A workflow job or GitHub action.
    Workflow { label: Option<String> },
}

/// A constructed workflow batch.
pub(crate) struct Batch {
    run_on: RunOn,
    os: Os,
    commands: Vec<Schedule>,
    matrix: Option<Matrix>,
    kind: BatchKind,
    /// Whether this batch requires host system build packages to be checked
    /// (workflows and GitHub actions do; plain `kick run <cmd>` does not).
    prepare_system: bool,
}

impl Batch {
    pub(super) fn new(
        run_on: RunOn,
        os: Os,
        commands: Vec<Schedule>,
        matrix: Option<Matrix>,
        label: Option<String>,
    ) -> Self {
        Self {
            run_on,
            os,
            commands,
            matrix,
            kind: BatchKind::Workflow { label },
            prepare_system: true,
        }
    }

    /// Construct a batch from a single use.
    pub(super) fn with_use(
        batch: &SessionConfig<'_, '_>,
        c: &ActionConfig<'_>,
        id: impl AsRef<RStr>,
    ) -> Result<Self> {
        let env = Env::new(batch, None, Some(c), c.env())?;

        let inputs = c
            .inputs()
            .map(|(key, value)| (key.to_owned(), value.to_owned()))
            .collect();

        let u = ScheduleUse::new(id.as_ref().as_rc(), Rc::new(Step::default()), None, env)
            .with_inputs(inputs);

        // What an action runs is added to the group which uses it.
        let group = ScheduleGroup::new(None, None, Rc::from([Schedule::Use(u)]));

        Ok(Self {
            run_on: RunOn::Same,
            os: batch.cx.os.clone(),
            commands: vec![Schedule::Group(group)],
            matrix: None,
            kind: BatchKind::Workflow { label: None },
            prepare_system: true,
        })
    }

    /// Construct a batch with a single command.
    pub(crate) fn command<C, A>(os: Os, command: C, args: A) -> Self
    where
        C: Into<OsArg>,
        A: IntoIterator<Item: Into<OsArg>>,
    {
        Batch {
            run_on: RunOn::Same,
            os,
            commands: vec![Schedule::BasicCommand(ScheduleBasicCommand::new(
                command, args,
            ))],
            matrix: None,
            kind: BatchKind::Command,
            prepare_system: false,
        }
    }

    /// Run the commands of a batch, showing them as part of the current task.
    pub(crate) async fn commit(
        self,
        record: &mut Record,
        c: &SessionConfig<'_, '_>,
        session: &mut Session,
    ) -> Result<()> {
        let mut scheduler = Scheduler::new();

        for (run_on, os) in self.runners(&c.run_on) {
            match run_on {
                RunOn::Same => {
                    if self.prepare_system {
                        session.is_same = true;
                    }
                }
                RunOn::Wsl(dist) => {
                    session.dists.insert(dist);
                }
            }

            for run in self.commands.iter() {
                scheduler.push_back(run.clone());
            }

            // NB: Boxed since every task and step which a future is part of
            // makes it several times larger.
            let commands =
                Box::pin(self.commit_on(record, c, session, &mut scheduler, run_on, &os));

            match self.job_name(run_on) {
                Some(name) => {
                    tui::timed_step_async(&name, async {
                        tui::set_result(commands.await?.to_string());
                        Ok::<_, anyhow::Error>(())
                    })
                    .await?;
                }
                None => {
                    commands.await?;
                }
            }
        }

        Ok(())
    }

    /// Run everything which is scheduled.
    async fn commit_on(
        &self,
        record: &mut Record,
        c: &SessionConfig<'_, '_>,
        session: &mut Session,
        scheduler: &mut Scheduler,
        run_on: RunOn,
        os: &Os,
    ) -> Result<Tally> {
        let is_plain_command = matches!(self.kind, BatchKind::Command);
        let mut tally = Tally::default();

        while let Some(next) = scheduler.advance(c, session, os)? {
            let run = match next {
                Next::Run(run) => run,
                Next::Skipped { name, reason } => {
                    record.skip(&name, &reason);
                    tally.skipped = tally.skipped.saturating_add(1);
                    continue;
                }
            };

            let name = scheduler.name(" › ", run.name.as_deref());

            // What a skipped step needs might not be available, so this comes
            // before setting it up.
            if let Some(reason) = skip_reason(c, &run, run_on) {
                let name = step_label(name, &skipped_summary(c, &run));
                record.skip(&name, &reason);
                tally.skipped = tally.skipped.saturating_add(1);
                continue;
            }

            let command = setup(c, session, scheduler, &run, run_on)?;
            let name = step_label(name, &command.summary(c));

            if c.dry_run {
                command.present(c).start(record);

                record.skip(&name, "dry run");
                tally.skipped = tally.skipped.saturating_add(1);
                continue;
            }

            // What the user asked for is shown by itself, and what kick or an
            // action came up with only if asked for.
            let is_shown = is_plain_command
                || matches!(run.run, RunKind::Shell { .. })
                || c.interactive
                || c.verbose >= 1;

            let show = Show {
                command: is_shown.then(|| command.present(c)),
                output: is_plain_command || c.verbose >= 1,
            };

            if is_plain_command {
                execute(record, c, session, command, &run, show, None).await?;
            } else {
                tui::timed_step_async(&name, async {
                    let status =
                        execute(record, c, session, command, &run, show, Some(&name)).await?;
                    incorporate(c, scheduler, &run, run_on)?;
                    tui::set_result(tui::describe_status(status));
                    Ok::<_, anyhow::Error>(())
                })
                .await?;
            }

            tally.run = tally.run.saturating_add(1);
        }

        Ok(tally)
    }

    /// What the commands are run as a part of, or `None` if that is told by the
    /// task already.
    fn job_name(&self, run_on: RunOn) -> Option<String> {
        let BatchKind::Workflow { label } = &self.kind else {
            return None;
        };

        let mut name = label.clone().unwrap_or_default();

        if let Some(matrix) = &self.matrix {
            name.push_str(&format!(" {}", matrix.display()));
        }

        if let Some(host) = host_name(run_on) {
            name.push_str(if name.is_empty() { "" } else { " on " });
            name.push_str(&host);
        }

        (!name.is_empty()).then_some(name)
    }

    fn runners(&self, opts: &[(RunOn, Os)]) -> BTreeSet<(RunOn, Os)> {
        let mut set = BTreeSet::new();
        set.extend(opts.iter().cloned());
        set.insert((self.run_on, self.os.clone()));
        set
    }
}

/// How many steps of a job were run.
#[derive(Default)]
struct Tally {
    run: usize,
    skipped: usize,
}

impl fmt::Display for Tally {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.run {
            0 => write!(f, "nothing run")?,
            1 => write!(f, "1 step run")?,
            n => write!(f, "{n} steps run")?,
        }

        if self.skipped > 0 {
            write!(f, ", {} skipped", self.skipped)?;
        }

        Ok(())
    }
}

/// What is shown of a command without it failing.
struct Show {
    command: Option<Presented>,
    output: bool,
}

fn host_name(run_on: RunOn) -> Option<String> {
    match run_on {
        RunOn::Same => None,
        RunOn::Wsl(dist) => Some(format!("{dist} (WSL)")),
    }
}

/// A command which is ready to be run.
struct Prepared<'run> {
    command: Command,
    run_on: RunOn,
    /// The command as it is run by WSL.
    inner: Option<Command>,
    /// The script which is run by the command.
    source: Option<(Cow<'run, RStr>, Shell)>,
    /// A script to write before running the command.
    script: Option<(Rc<Path>, Box<RStr>)>,
}

impl Prepared<'_> {
    /// The command without what surrounds it.
    fn summary(&self, c: &SessionConfig<'_, '_>) -> String {
        match &self.source {
            Some((source, _)) => report::text(source, c.exposed),
            None => {
                let command = self.inner.as_ref().unwrap_or(&self.command);
                report::command_line(command, c.shell, c.exposed, false)
            }
        }
    }

    /// How the command is shown.
    ///
    /// Scripts are shown as they are written, and commands like `--verbose`
    /// does everywhere else if it is given. With `-VV` it is what is run on
    /// this system, such as the shell running the script.
    fn present(&self, c: &SessionConfig<'_, '_>) -> Presented {
        if c.verbose >= 2 {
            let mut presented = Presented::command(report::command_line(
                &self.command,
                c.shell,
                c.exposed,
                true,
            ));

            presented.script = self
                .source
                .as_ref()
                .filter(|_| self.script.is_some())
                .map(|(source, shell)| (*shell, report::text(source, c.exposed)));

            return presented;
        }

        let mut presented = match &self.source {
            Some((source, _)) => Presented::script(&report::text(source, c.exposed)),
            None => {
                let command = self.inner.as_ref().unwrap_or(&self.command);
                let full = c.verbose >= 1;
                Presented::command(report::command_line(command, c.shell, c.exposed, full))
            }
        };

        presented.host = host_name(self.run_on);
        presented
    }
}

/// Why a run is skipped, if it is.
fn skip_reason<'run>(
    c: &SessionConfig<'_, '_>,
    run: &'run Run,
    run_on: RunOn,
) -> Option<Cow<'run, str>> {
    if let Some(reason) = &run.skipped {
        return Some(Cow::Borrowed(reason));
    }

    let (RunOn::Same, RunKind::Shell { script, .. }) = (run_on, &run.run) else {
        return None;
    };

    let dists = as_same_dist_specific(c, script.to_exposed().as_ref())?;
    (!dists.contains(&c.cx.dist)).then_some(Cow::Borrowed("incompatible with distro"))
}

/// What a skipped run would have done, without looking for what it needs.
fn skipped_summary(c: &SessionConfig<'_, '_>, run: &Run) -> String {
    let command = match &run.run {
        RunKind::Shell { script, .. } => return report::text(script, c.exposed),
        RunKind::Command { command, args } => {
            let mut c = Command::new(command);
            c.args(args.as_ref());
            c
        }
        RunKind::Node { script_file, .. } => {
            let mut c = Command::new("node");
            c.arg(script_file);
            c
        }
    };

    report::command_line(&command, c.shell, c.exposed, false)
}

/// Set up the command of a run.
fn setup<'run>(
    c: &SessionConfig<'_, '_>,
    session: &mut Session,
    scheduler: &Scheduler,
    run: &'run Run,
    run_on: RunOn,
) -> Result<Prepared<'run>> {
    let modified;

    let path = match &run.working_directory {
        Some(working_directory) => {
            let working_directory = working_directory.to_exposed();
            let working_directory = RelativePath::new(&*working_directory);
            modified = working_directory.to_logical_path(&c.path);
            &modified
        }
        None => &c.path,
    };

    let mut command;
    let mut paths = &[][..];
    let mut inner = None;
    let script_file;
    let mut source = None;

    let env_keys = c.env_passthrough.iter();
    let env_keys = env_keys.chain(c.env.keys());
    let env_keys = env_keys.chain(run.env.keys());
    let env_keys = env_keys.chain(scheduler.env().keys());

    let env = c.env.iter().map(|(k, v)| (k.clone(), OsArg::from(v)));
    let env = env.chain(run.env.iter().map(|(k, v)| (k.clone(), v.clone())));
    let env = env.chain(
        scheduler
            .env()
            .iter()
            .map(|(k, v)| (k.clone(), OsArg::from(v))),
    );

    match run_on {
        RunOn::Same => {
            (command, paths, script_file) = setup_same(c, path, run)?;

            for (key, value) in env {
                command.env(key, value);
            }

            if let RunKind::Shell { script, shell } = &run.run {
                source = Some((Cow::Borrowed(script.as_ref()), *shell));
            }
        }
        RunOn::Wsl(dist) => {
            let Some(wsl) = c.cx.system.wsl.first() else {
                bail!("WSL not available");
            };

            let mut wsl_command;
            let wslenv;

            (wsl_command, wslenv, script_file, source) =
                setup_wsl(run, env_keys.map(String::as_str));

            command = wsl.shell(path, dist);
            command.arg(&wsl_command.command);
            command.args(&wsl_command.args);

            for (key, value) in env {
                command.env(key.clone(), value.clone());
                wsl_command.env(key, value);
            }

            if !wslenv.is_empty() {
                command.env("WSLENV", wslenv);
            }

            inner = Some(wsl_command);
        }
    };

    let mut script = None;

    if let Some(script_file) = script_file {
        let script_path = match script_file.kind {
            ScriptFileKind::Inline { contents, ext } => {
                let cache = c.cx.paths.cache.context("Missing cache directory")?;

                let sequence = session.sequence();
                let process_id = c.process_id;

                let id = match scheduler.id("-", run.id.as_deref()) {
                    Some(mut id) => {
                        id.push('-');
                        id
                    }
                    None => RString::new(),
                };

                let name = format!("kick-{id}{process_id}-{sequence}.{ext}");
                let script_path = Rc::<Path>::from(cache.join("scripts").join(name));
                script = Some((script_path.clone(), contents));
                script_path
            }
            ScriptFileKind::Existing { path } => path,
        };

        if let Some(variable) = script_file.variable {
            command.env(variable, script_path.clone());
        }

        if script_file.argument {
            command.arg(script_path);
        }
    }

    // Note that we don't want to pass PATH to WSL, it will only
    // confuse any processes running in there since those paths
    // points to OS-specified binaries.
    if !paths.is_empty() || !scheduler.paths().is_empty() {
        let current_path;

        let current_path = match run_on {
            RunOn::Wsl(..) => None,
            RunOn::Same => {
                current_path = env::var_os("PATH");
                current_path.as_ref().map(env::split_paths)
            }
        };

        let paths = env::join_paths(
            paths
                .iter()
                .cloned()
                .chain(current_path.into_iter().flatten())
                .chain(scheduler.paths().iter().cloned().map(PathBuf::from)),
        )?;

        command.env("PATH", paths);
    } else if matches!(run_on, RunOn::Wsl(..)) {
        command.env_remove("PATH");
    }

    set_interactive(&mut command, c.interactive);
    command.shown_by_caller();

    Ok(Prepared {
        command,
        run_on,
        inner,
        source,
        script,
    })
}

/// Run a command to completion.
///
/// This fails if the command does, as `name` if it is set.
async fn execute(
    record: &mut Record,
    c: &SessionConfig<'_, '_>,
    session: &mut Session,
    prepared: Prepared<'_>,
    run: &Run,
    show: Show,
    name: Option<&str>,
) -> Result<ExitStatus> {
    let Prepared {
        mut command,
        script,
        ..
    } = prepared;

    let host = session.host.clone();
    let script = script.as_ref().map(|(p, contents)| (&**p, &**contents));

    host.prepare(run, script)?;

    if let Some((path, _)) = script {
        session.remove_path(path);
    }

    let log = match &show.command {
        Some(command) => command.start(record),
        None => CommandLog::default(),
    };

    let result = if c.interactive {
        host.status(&mut command).map(|status| MergedOutput {
            status,
            output: Vec::new(),
        })
    } else if c.alone {
        let tee = (log.is_shown() && show.output).then(|| log.output());

        // The command might ask for something on the terminal even though it
        // has no stdin, such as `sudo` and `ssh`. There is still something to
        // tell that it is running if it is shown.
        if log.is_shown() {
            tui::suspend(|| host.output(&mut command, tee))
        } else {
            host.output(&mut command, tee)
        }
    } else {
        tokio::task::spawn_blocking(move || host.output(&mut command, None))
            .await
            .context("Command worker panicked")?
    };

    let MergedOutput { status, output } =
        result.inspect_err(|error| log.not_started(error.root_cause()))?;

    let shown = if show.output || !status.success() {
        &output[..]
    } else {
        &[]
    };

    let streamed = c.alone && show.output;
    report::finish(record, &log, status, shown, streamed);

    if !status.success() {
        let status = tui::describe_status(status);

        return Err(anyhow::Error::new(ReportedError::new(match name {
            Some(name) => format!("{name}: {status}"),
            None => status,
        })));
    }

    Ok(status)
}

/// Take over what a command left behind for the commands which follow.
fn incorporate(
    c: &SessionConfig<'_, '_>,
    scheduler: &mut Scheduler,
    run: &Run,
    run_on: RunOn,
) -> Result<()> {
    let mut new_env = Vec::new();
    let mut new_paths = Vec::new();
    let mut new_outputs = Vec::new();

    if let Some(env_file) = &run.env_file
        && let Ok(contents) = fs::read(env_file)
    {
        new_env = parse_key_values(&contents)?;
    }

    if let Some(path_file) = &run.path_file
        && let Ok(contents) = fs::read(path_file)
    {
        new_paths = parse_lines(&contents)?;

        if c.cx.os == Os::Windows && matches!(run_on, RunOn::Wsl(..)) {
            for path in &mut new_paths {
                *path = translate_path_to_windows(path)?;
            }
        }
    }

    if let Some(output_file) = &run.output_file
        && let Ok(contents) = fs::read(output_file)
    {
        new_outputs = parse_key_values(&contents)?;
    }

    tracing::debug!(?new_env, ?new_paths, ?new_outputs);

    for (key, value) in new_env {
        scheduler.env_mut().insert(key, value);
    }

    for line in new_paths {
        scheduler.paths_mut().push(OsString::from(line));
    }

    if !new_outputs.is_empty() {
        if let Some(id) = &run.id {
            let id = id.to_exposed();
            scheduler
                .insert_new_outputs(id.as_ref(), &new_outputs)
                .with_context(|| anyhow!("New outputs {new_outputs:?}"))?;
        } else {
            tracing::warn!("Outputs produced, but no id to store them");
        }
    }

    purge_dirs(run.purge_dirs())
}

/// Commands run with stdin closed and pagers disabled unless `interactive` is
/// set, in which case they inherit both. Pagers read keys from the terminal
/// rather than stdin, so closing stdin alone does not stop them. A pager set
/// explicitly in the command's environment is kept.
fn set_interactive(command: &mut Command, interactive: bool) {
    if interactive {
        return;
    }

    command.stdin(Stdio::null());

    for key in ["GIT_PAGER", "PAGER"] {
        if !command.env.iter().any(|(k, _)| k == key) {
            command.env(key, "cat");
        }
    }
}

/// Purge directories.
fn purge_dirs<I>(paths: I) -> Result<()>
where
    I: IntoIterator<Item: AsRef<Path>>,
{
    for path in paths {
        let path = path.as_ref();

        match fs::remove_dir_all(path) {
            Ok(()) => {
                tracing::debug!(?path, "Removed directory");
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                return Err(e)
                    .with_context(|| anyhow!("Failed to remove directory: {}", path.tilde()));
            }
        }
    }

    Ok(())
}

fn parse_key_values(contents: &[u8]) -> Result<Vec<(String, String)>> {
    process_lines(contents, |line| {
        let (key, value) = line.split_once('=')?;

        let key = key.trim();
        let value = value.trim();

        if key.is_empty() || value.is_empty() {
            return None;
        }

        Some((key.to_owned(), value.to_owned()))
    })
}

fn parse_lines(contents: &[u8]) -> Result<Vec<String>> {
    process_lines(contents, |line| {
        let line = line.trim();

        if line.is_empty() {
            return None;
        }

        Some(line.to_owned())
    })
}

fn process_lines<F, O>(contents: &[u8], mut f: F) -> Result<Vec<O>>
where
    F: FnMut(&str) -> Option<O>,
{
    let mut out = Vec::new();
    let mut reader = BufReader::new(contents);
    let mut line = Vec::new();

    loop {
        line.clear();

        if reader.read_until(b'\n', &mut line)? == 0 {
            break;
        }

        let Ok(line) = str::from_utf8(&line) else {
            continue;
        };

        if let Some(o) = f(line) {
            out.push(o);
        }
    }

    Ok(out)
}

#[derive(Debug)]
enum ScriptFileKind {
    Inline {
        contents: Box<RStr>,
        ext: &'static str,
    },
    Existing {
        path: Rc<Path>,
    },
}

#[derive(Debug)]
struct ScriptFile {
    variable: Option<&'static str>,
    argument: bool,
    kind: ScriptFileKind,
}

impl ScriptFile {
    fn inline(
        variable: Option<&'static str>,
        argument: bool,
        contents: Box<RStr>,
        ext: &'static str,
    ) -> Self {
        Self {
            variable,
            argument,
            kind: ScriptFileKind::Inline { contents, ext },
        }
    }

    fn path(variable: Option<&'static str>, argument: bool, path: Rc<Path>) -> Self {
        Self {
            variable,
            argument,
            kind: ScriptFileKind::Existing { path },
        }
    }
}

fn as_same_dist_specific(c: &SessionConfig<'_, '_>, command: &str) -> Option<Vec<Distribution>> {
    if c.cx.os != Os::Linux {
        return None;
    }

    let mut it = command
        .split_whitespace()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .skip_while(|s| s.starts_with('-'));

    let head = it.next()?;

    let command = if head == "sudo" { it.next()? } else { head };

    match command {
        "apt" => Some(vec![Distribution::Debian, Distribution::Ubuntu]),
        "dnf" => Some(vec![Distribution::Fedora]),
        "yum" => Some(vec![Distribution::Fedora]),
        _ => None,
    }
}

fn setup_same<'a>(
    c: &SessionConfig<'_, 'a>,
    path: &Path,
    run: &Run,
) -> Result<(Command, &'a [PathBuf], Option<ScriptFile>)> {
    match &run.run {
        RunKind::Shell { script, shell } => match shell {
            Shell::Powershell => {
                let Some(powershell) = c.cx.system.powershell.first() else {
                    bail!("PowerShell not available");
                };

                let mut c = powershell.command_in(path);
                c.arg("-Command");
                c.arg(script);
                Ok((c, &[], None))
            }
            Shell::Bash => {
                let Some(bash) = c.cx.system.bash.first() else {
                    if let Os::Windows = &c.cx.os {
                        tracing::warn!("{WINDOWS_BASH_MESSAGE}");
                    };

                    bail!("Bash is not available");
                };

                let mut c = bash.command_in(path);
                c.args(["-i"]);
                let script_file = ScriptFile::inline(None, true, script.clone(), "bash");
                Ok((c, &bash.paths, Some(script_file)))
            }
        },
        RunKind::Command { command, args } => {
            let mut c = Command::new(command);
            c.args(args.as_ref());
            c.current_dir(path);
            Ok((c, &[], None))
        }
        RunKind::Node {
            node_version,
            script_file,
        } => {
            let node = c.cx.system.find_node(*node_version)?;
            let mut c = Command::new(&node.path);
            c.arg(script_file);
            c.current_dir(path);
            Ok((c, &[], None))
        }
    }
}

fn setup_wsl<'run, 'a>(
    run: &'run Run,
    env: impl IntoIterator<Item = &'a str>,
) -> (
    Command,
    String,
    Option<ScriptFile>,
    Option<(Cow<'run, RStr>, Shell)>,
) {
    let mut seen = HashSet::new();
    let mut wslenv = String::new();
    let mut script_file = None;
    let mut script_source = None;

    let mut c;

    match &run.run {
        RunKind::Shell { script, shell } => match shell {
            Shell::Powershell => {
                c = Command::new("powershell");
                c.args(["-Command"]);
                c.arg(script);

                script_source = Some((Cow::Borrowed(script.as_ref()), Shell::Powershell));
            }
            Shell::Bash => {
                c = Command::new("bash");
                c.args(["-i", "$KICK_SCRIPT_FILE"]);
                script_file = Some(ScriptFile::inline(
                    Some("KICK_SCRIPT_FILE"),
                    false,
                    script.clone(),
                    "bash",
                ));
                script_source = Some((Cow::Borrowed(script.as_ref()), Shell::Bash));
            }
        },
        RunKind::Command { command, args } => {
            c = Command::new(command);
            c.args(args.as_ref());
        }
        RunKind::Node {
            script_file: node_script_file,
            ..
        } => {
            c = Command::new("bash");
            c.args(["-i", "-c", "exec node $KICK_SCRIPT_FILE"]);
            script_file = Some(ScriptFile::path(
                Some("KICK_SCRIPT_FILE"),
                false,
                node_script_file.clone(),
            ));

            let source = RString::from("exec node $KICK_SCRIPT_FILE".to_owned());
            script_source = Some((Cow::Owned(source), Shell::Bash));
        }
    }

    for e in env {
        if !wslenv.is_empty() {
            wslenv.push(':');
        }

        if !seen.insert(e) {
            continue;
        }

        wslenv.push_str(e);

        if run.env_is_file.contains(e) {
            wslenv.push_str("/p");
        }
    }

    if let Some(ScriptFile {
        variable: Some(variable),
        ..
    }) = &script_file
    {
        if !wslenv.is_empty() {
            wslenv.push(':');
        }

        wslenv.push_str(variable);
        wslenv.push_str("/p");
    }

    (c, wslenv, script_file, script_source)
}

fn translate_path_to_windows(path: &str) -> Result<String> {
    let mut it = RelativePath::new(path)
        .components()
        .filter(|c| !c.as_str().is_empty());

    if !matches!(it.next(), Some(Component::Normal("mnt"))) {
        bail!("Path does not start with `mnt`");
    }

    let drive = it.next().context("Missing drive letter")?;

    let mut out = String::with_capacity(path.len());

    for c in drive.as_str().chars() {
        out.extend(c.to_uppercase());
    }

    out.push(':');

    for c in it {
        out.push('\\');
        out.push_str(c.as_str());
    }

    Ok(out)
}

fn step_label(name: Option<RString>, command: &str) -> String {
    if let Some(name) = name {
        return name.to_string();
    }

    let first_line = command
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("(command)");

    const MAX_CHARS: usize = 60;
    if first_line.chars().count() <= MAX_CHARS {
        first_line.to_owned()
    } else {
        let mut truncated: String = first_line.chars().take(MAX_CHARS - 1).collect();
        truncated.push('…');
        truncated
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn env(command: &Command) -> Vec<(String, String)> {
        command
            .env
            .iter()
            .map(|(key, value)| {
                (
                    key.to_string_lossy().into_owned(),
                    value.to_exposed_lossy().into_owned(),
                )
            })
            .collect()
    }

    fn pair(key: &str, value: &str) -> (String, String) {
        (key.to_owned(), value.to_owned())
    }

    #[test]
    fn stdin_is_configured_by_default() {
        let mut command = Command::new("program");
        set_interactive(&mut command, false);
        assert!(command.has_stdin());
    }

    #[test]
    fn interactive_inherits_stdin() {
        let mut command = Command::new("program");
        set_interactive(&mut command, true);
        assert!(!command.has_stdin());
    }

    #[test]
    fn pagers_are_disabled_by_default() {
        let mut command = Command::new("program");
        set_interactive(&mut command, false);
        assert_eq!(
            env(&command),
            [pair("GIT_PAGER", "cat"), pair("PAGER", "cat")]
        );
    }

    #[test]
    fn explicit_pager_is_kept() {
        let mut command = Command::new("program");
        command.env("PAGER", "more");
        set_interactive(&mut command, false);
        assert_eq!(
            env(&command),
            [pair("PAGER", "more"), pair("GIT_PAGER", "cat")]
        );
    }

    #[test]
    fn interactive_keeps_pagers() {
        let mut command = Command::new("program");
        set_interactive(&mut command, true);
        assert!(command.env.is_empty());
    }

    #[test]
    fn step_label_falls_back_to_truncated_command() {
        assert_eq!(
            step_label(Some(RString::from("Build".to_owned())), "cargo build"),
            "Build"
        );
        assert_eq!(
            step_label(None, "\n  cargo test --workspace\n"),
            "cargo test --workspace"
        );
        let long = "a".repeat(80);
        let label = step_label(None, &long);
        assert_eq!(label.chars().count(), 60);
        assert!(label.ends_with('…'));
    }
}
