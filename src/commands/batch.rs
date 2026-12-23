use std::borrow::Cow;
use std::collections::{BTreeSet, HashSet};
use std::env;
use std::ffi::{OsStr, OsString};
use std::fmt;
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::rc::Rc;

use fanfare::Scope;
use relative_path::{Component, RelativePath};

use crate::config::Distribution;
use crate::config::Os;
use crate::error::{Context, Error, Message, Result};
use crate::process::{self, Command, CommandLog, MergedOutput, OsArg};
use crate::rstr::{RStr, RString, Secrets};
use crate::shell::Shell;
use crate::system::Generic;
use crate::workflows::{Matrix, Step};

use super::host::Host;
use super::report::{self, Presented};
use super::scheduler::Next;
use super::written::{parse_key_values, parse_paths};
use super::{
    ActionConfig, Env, Interpreter, Record, Run, RunKind, RunOn, Schedule, ScheduleBasicCommand,
    ScheduleGroup, ScheduleUse, Scheduler, Session, SessionConfig,
};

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

    /// Run the commands of a batch, showing them with `scope`.
    pub(crate) async fn commit(
        self,
        scope: &Scope,
        record: &mut Record,
        c: &SessionConfig<'_, '_>,
        session: &mut Session,
    ) -> Result<()> {
        let runners = self.runners(&c.run_on);
        let multiple_runners = runners.len() > 1;

        for (run_on, os) in runners {
            // NB: Every system runs a job of its own, which doesn't see what
            // the steps on another one wrote to files such as `$GITHUB_ENV`.
            let mut scheduler = Scheduler::new(run_on, os.clone());
            session.start_job()?;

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
            let mut commands = async |scope: &Scope| {
                let result = Box::pin(self.commit_on(
                    scope,
                    record,
                    c,
                    session,
                    &mut scheduler,
                    run_on,
                    multiple_runners,
                ))
                .await;

                result.map_err(|error| hide_error(c, error))
            };

            match self.job_name(run_on, &os, multiple_runners) {
                Some(name) => {
                    let is_command = matches!(self.kind, BatchKind::Command);

                    scope
                        .step(c.secrets.hide(&name))
                        .run_async(async |step| {
                            let tally = commands(&step).await?;

                            if !is_command {
                                step.result(tally);
                            }

                            Ok::<_, Error>(())
                        })
                        .await?;
                }
                None => {
                    commands(scope).await?;
                }
            }
        }

        Ok(())
    }

    /// Run everything which is scheduled.
    #[allow(clippy::too_many_arguments)]
    async fn commit_on(
        &self,
        scope: &Scope,
        record: &mut Record,
        c: &SessionConfig<'_, '_>,
        session: &mut Session,
        scheduler: &mut Scheduler,
        run_on: RunOn,
        multiple_runners: bool,
    ) -> Result<Tally> {
        let is_plain_command = matches!(self.kind, BatchKind::Command);
        // Plain commands across several repos are kept in the live progress
        // view while running and reported atomically on completion so output
        // from parallel repos never interleaves.
        let buffered = is_plain_command && !c.alone;
        let mut tally = Tally::default();

        loop {
            let next = scheduler.advance(scope, c, session);
            c.warn_unset();

            let Some(next) = next? else {
                break;
            };

            let run = match next {
                Next::Run(run) => run,
                Next::Skipped { name, reason } => {
                    let name = c.secrets.hide(&name);
                    let reason = c.secrets.hide(&reason);
                    record.skip(scope, &name, &reason);
                    tally.skipped = tally.skipped.saturating_add(1);
                    continue;
                }
            };

            let name = scheduler.name(" › ", run.name.as_deref());

            // What a skipped step needs might not be available, so this comes
            // before setting it up.
            if let Some(reason) = skip_reason(c, &run, run_on) {
                let name = step_label(&c.secrets, name, &skipped_summary(c, &run));
                record.skip(scope, &name, &c.secrets.hide(&reason));
                tally.skipped = tally.skipped.saturating_add(1);
                continue;
            }

            let command = setup(c, session, scheduler, &run, run_on)?;
            let summary = command.summary(c);
            let name = step_label(&c.secrets, name, &summary);

            if c.dry_run {
                let presented = command.present(c);

                if buffered {
                    presented.record(record);

                    if c.verbose >= 1 {
                        presented.attach(scope);
                    }
                } else {
                    presented.start(scope, record, &c.hidden());
                }

                record.skip(scope, &name, "dry run");
                tally.skipped = tally.skipped.saturating_add(1);
                continue;
            }

            if buffered {
                match host_name(run_on) {
                    Some(host) if !multiple_runners => {
                        scope.activity(format_args!("running {summary} on {host}"))
                    }
                    _ => scope.activity(format_args!("running {summary}")),
                }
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
                buffered,
                verbose_command: c.verbose >= 1,
                show_host: !multiple_runners,
            };

            if is_plain_command {
                execute(scope, record, c, session, command, &run, show, None).await?;
            } else {
                scope
                    .step(&name)
                    .run_async(async |step| {
                        let status =
                            execute(&step, record, c, session, command, &run, show, Some(&name))
                                .await
                                .map_err(|error| hide_error(c, error))?;
                        incorporate(c, &*session.host, scheduler, &run, run_on)
                            .map_err(|error| hide_error(c, error))?;
                        step.result(process::describe_status(status));
                        Ok::<_, Error>(())
                    })
                    .await?;
            }

            tally.run = tally.run.saturating_add(1);
        }

        Ok(tally)
    }

    /// What the commands are run as a part of, or `None` if that is told by the
    /// task already.
    fn job_name(&self, run_on: RunOn, os: &Os, multiple_runners: bool) -> Option<String> {
        match &self.kind {
            BatchKind::Command => {
                if !multiple_runners {
                    return None;
                }

                Some(host_name(run_on).unwrap_or_else(|| os.to_string()))
            }
            BatchKind::Workflow { label } => {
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
        }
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
    /// Attach the command's exit status and merged output to the task so they
    /// print atomically upon completion instead of emitting `$ ...` at start.
    buffered: bool,
    /// When `buffered` is set, also attach the presented `$ ...` command line.
    verbose_command: bool,
    /// When `buffered` is set, prefix output lines with the command's host.
    show_host: bool,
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
    source: Option<(Cow<'run, RStr>, Interpreter)>,
    /// A script to write before running the command.
    script: Option<(Rc<Path>, Box<RStr>)>,
}

impl Prepared<'_> {
    /// The command without what surrounds it.
    fn summary(&self, c: &SessionConfig<'_, '_>) -> String {
        match &self.source {
            Some((source, _)) => report::text(c, source),
            None => {
                let command = self.inner.as_ref().unwrap_or(&self.command);
                report::command_line(c, command, false)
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
            let mut presented = Presented::command(report::command_line(c, &self.command, true));

            presented.script = self
                .source
                .as_ref()
                .zip(self.script.as_ref())
                .map(|((_, shell), (_, script))| (shell.clone(), report::text(c, script)));

            return presented;
        }

        let mut presented = match &self.source {
            Some((source, _)) => Presented::script(&report::text(c, source)),
            None => {
                let command = self.inner.as_ref().unwrap_or(&self.command);
                let full = c.verbose >= 1;
                Presented::command(report::command_line(c, command, full))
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
        RunKind::Shell { script, .. } => return report::text(c, script),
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

    report::command_line(c, &command, false)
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

    let env = c.env.iter().map(|(k, v)| (k.clone(), OsArg::from(v)));
    let env = env.chain(run.env.iter().map(|(k, v)| (k.clone(), v.clone())));

    match run_on {
        RunOn::Same => {
            (command, paths, script_file) = setup_same(c, path, run)?;

            for (key, value) in env {
                command.env(key, value);
            }

            if let RunKind::Shell {
                script,
                interpreter,
            } = &run.run
            {
                // NB: Over what the workflow sets, which the script unsets.
                if let Interpreter::Bash { .. } = interpreter {
                    command.env("HISTFILE", "");
                }

                source = Some((Cow::Borrowed(script.as_ref()), interpreter.clone()));
            }
        }
        RunOn::Wsl(dist) => {
            let Some(wsl) = c.cx.system.wsl.first() else {
                return Err(Message::WslNotAvailable.into());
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
                let sequence = session.sequence();

                let id = match scheduler.id("-", run.id.as_deref()) {
                    Some(mut id) => {
                        id.push('-');
                        id
                    }
                    None => RString::new(),
                };

                let dot = if ext.is_empty() { "" } else { "." };
                let name = format!("kick-{id}{sequence}{dot}{ext}");
                let script_path = Rc::<Path>::from(c.session_dir()?.join(name));
                script = Some((script_path.clone(), contents));
                script_path
            }
            ScriptFileKind::Existing { path } => path,
        };

        if let Some(variable) = script_file.variable {
            command.env(variable, script_path.clone());
        }

        match script_file.argument {
            ScriptArgument::None => {}
            ScriptArgument::Last => {
                command.arg(script_path);
            }
            ScriptArgument::Within(words) => {
                let script_path = script_path.to_string_lossy();
                command.args(words.iter().map(|word| word.replace("{0}", &script_path)));
            }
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
                current_path = take_path(&mut command, &c.cx.os).or_else(|| env::var_os("PATH"));
                let current_path = current_path.as_ref().filter(|path| !path.is_empty());
                current_path.map(env::split_paths)
            }
        };

        // What steps ask for is used over everything which is already there,
        // and the latest over what was asked for before it.
        let written = scheduler.paths().iter().rev().map(PathBuf::from);

        let paths = env::join_paths(
            written
                .chain(paths.iter().cloned())
                .chain(current_path.into_iter().flatten()),
        )
        .context(Message::JoiningPaths)?;

        command.env("PATH", paths);
    } else if matches!(run_on, RunOn::Wsl(..)) {
        command.env_remove("PATH");
    }

    set_interactive(&mut command, c.interactive);
    command.shown_by_caller();

    command.hide(c.hidden());

    Ok(Prepared {
        command,
        run_on,
        inner,
        source,
        script,
    })
}

/// Take the `PATH` which is set for a command, if there is one.
fn take_path(command: &mut Command, os: &Os) -> Option<OsString> {
    let is_path = |key: &OsStr| match os {
        Os::Windows => key.eq_ignore_ascii_case("PATH"),
        _ => key == "PATH",
    };

    let mut path = None;

    command.env.retain(|(key, value)| {
        if !is_path(key) {
            return true;
        }

        path = Some(value.to_os_str().into_owned());
        false
    });

    path
}

/// Run a command to completion, showing it with `scope`.
///
/// This fails if the command does, as `name` if it is set.
#[allow(clippy::too_many_arguments)]
async fn execute(
    scope: &Scope,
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

    // NB: Plain commands have nothing in there.
    if script.is_some() || run.temp_path.is_some() {
        session.claim()?;
    }

    host.prepare(run, script)?;

    let log = if show.buffered {
        if let Some(presented) = &show.command {
            presented.record(record);
        }

        CommandLog::default()
    } else {
        match &show.command {
            Some(command) => command.start(scope, record, &c.hidden()),
            None => CommandLog::default(),
        }
    };

    let result = if c.interactive {
        host.status(scope, &mut command).map(|status| MergedOutput {
            status,
            output: Vec::new(),
        })
    } else if c.alone {
        let tee = (log.is_shown() && show.output).then(|| log.output());

        // The command might ask for something on the terminal even though it
        // has no stdin, such as `sudo` and `ssh`. There is still something to
        // tell that it is running if it is shown.
        if log.is_shown() {
            let _terminal = scope.interactive_async().await;
            host.output(&mut command, tee)
        } else {
            host.output(&mut command, tee)
        }
    } else {
        tokio::task::spawn_blocking(move || host.output(&mut command, None))
            .await
            .context(Message::CommandWorkerPanicked)?
    };

    let MergedOutput { status, output } = match result {
        Ok(merged) => merged,
        Err(error) => {
            let error = hide_error(c, error);

            if show.buffered {
                let verbose_cmd = show
                    .verbose_command
                    .then_some(())
                    .and(show.command.as_ref());
                report::not_started_attached(scope, record, verbose_cmd, &error);
                return Err(Message::ReportedCommandError {
                    detail: error.display_chain().to_string(),
                }
                .into());
            }

            log.not_started(error.root_cause());
            return Err(error);
        }
    };

    let output = if c.exposed {
        output
    } else {
        c.secrets.hide_bytes(&output)
    };

    let shown = if show.output || !status.success() {
        &output[..]
    } else {
        &[]
    };

    if show.buffered {
        let verbose_cmd = show
            .verbose_command
            .then_some(())
            .and(show.command.as_ref());
        let host = show
            .show_host
            .then(|| show.command.as_ref().and_then(|c| c.host.as_deref()))
            .flatten();
        report::finish_attached(scope, record, verbose_cmd, host, status, shown);
    } else {
        let streamed = c.alone && show.output;
        report::finish(scope, record, &log, status, shown, streamed);
    }

    if !status.success() {
        let status = process::describe_status(status);

        return Err(match name {
            Some(name) => Message::ReportedStepStatus {
                name: name.to_owned(),
                status,
            },
            None => Message::ReportedStatus { status },
        }
        .into());
    }

    Ok(status)
}

/// Hide secrets in an error, which is kept as it is if it has none.
fn hide_error(c: &SessionConfig<'_, '_>, error: Error) -> Error {
    if c.exposed {
        return error;
    }

    let chain = error.display_chain().to_string();

    let Cow::Owned(detail) = c.secrets.hide(&chain) else {
        return error;
    };

    let message = if error.is_reported() {
        Message::ReportedCommandError { detail }
    } else {
        Message::Redacted { detail }
    };

    message.into()
}

/// Take over what a command left behind for the commands which follow.
fn incorporate(
    c: &SessionConfig<'_, '_>,
    host: &dyn Host,
    scheduler: &mut Scheduler,
    run: &Run,
    run_on: RunOn,
) -> Result<()> {
    let read = |file: &Option<Rc<Path>>| {
        let contents = host.read(file.as_deref()?)?;
        let contents = String::from_utf8_lossy(&contents).into_owned();

        // PowerShell might start the file with a byte order mark.
        Some(match contents.strip_prefix('\u{feff}') {
            Some(contents) => contents.to_owned(),
            None => contents,
        })
    };

    let crlf = c.cx.os == Os::Windows && matches!(run_on, RunOn::Same);

    let key_values = |file, name: &str| {
        let contents = read(file).unwrap_or_default();

        parse_key_values(&contents, crlf, &c.secrets).with_context(|| Message::StepWrittenFile {
            name: name.to_owned(),
        })
    };

    let new_env = key_values(&run.env_file, "$GITHUB_ENV")?;
    let new_outputs = key_values(&run.output_file, "$GITHUB_OUTPUT")?;
    let mut new_paths = parse_paths(&read(&run.path_file).unwrap_or_default());

    if c.cx.os == Os::Windows && matches!(run_on, RunOn::Wsl(..)) {
        for path in &mut new_paths {
            *path = translate_path_to_windows(path)?;
        }
    }

    // NB: The values are left out, since they might be secret.
    let names = |values: &[(String, RString)]| {
        let names = values.iter().map(|(name, _)| name.clone());
        names.collect::<Vec<_>>()
    };

    tracing::debug!(
        new_env = ?names(&new_env),
        new_outputs = ?names(&new_outputs),
        new_paths = new_paths.len()
    );

    for (key, value) in new_env {
        scheduler.env_mut().insert(key, value);
    }

    for line in new_paths {
        scheduler.paths_mut().push(OsString::from(line));
    }

    // Without an id there is nothing which can refer to the outputs.
    if let Some(id) = &run.id
        && !new_outputs.is_empty()
    {
        scheduler.insert_new_outputs(id.to_exposed().as_ref(), new_outputs)?;
    }

    Ok(())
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

/// Where the path of a script goes among the arguments of what runs it.
#[derive(Debug)]
enum ScriptArgument {
    None,
    Last,
    /// In place of `{0}` in these arguments, which come last.
    Within(Rc<[RString]>),
}

#[derive(Debug)]
struct ScriptFile {
    variable: Option<&'static str>,
    argument: ScriptArgument,
    kind: ScriptFileKind,
}

impl ScriptFile {
    fn inline(
        variable: Option<&'static str>,
        argument: ScriptArgument,
        contents: Box<RStr>,
        ext: &'static str,
    ) -> Self {
        Self {
            variable,
            argument,
            kind: ScriptFileKind::Inline { contents, ext },
        }
    }

    fn path(variable: Option<&'static str>, argument: ScriptArgument, path: Rc<Path>) -> Self {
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

/// What bash is given to run a script.
///
/// An interactive bash keeps a history, which it would save the script to with
/// its secrets filled in. It is turned off here since [`bash_script`] is too
/// late if bash can't parse the first line of the script.
///
/// Bash 5.0 and older ignore this if they are interactive. So bash is also
/// started with an empty `HISTFILE`, which it leaves as it is and saves nothing
/// to.
const BASH_ARGS: [&str; 3] = ["+o", "history", "-i"];

/// What an interactive bash does before it starts the command of a step.
///
/// The command might be an interactive bash of its own, which is not to save the
/// script either. This comes after the startup files, which might set
/// `HISTFILE`.
const NO_HISTORY: &str = "export HISTFILE=; ";

/// The script as it is written for bash, which stops at the first command that
/// fails like it does on GitHub.
///
/// Bash is interactive so that the startup files of the user set up `PATH`. The
/// options are set by the script since these files aren't written for them, and
/// on its first line so that errors name the right one. The same goes for
/// `HISTFILE`, in case these files turn the history back on.
fn bash_script(script: &RStr, pipefail: bool) -> Box<RStr> {
    let mut out = RString::from(if pipefail {
        "unset HISTFILE; set -eo pipefail; "
    } else {
        "unset HISTFILE; set -e; "
    });

    out.push_rstr(script);
    out.into()
}

/// The script as it is given to PowerShell, which like on GitHub stops at the
/// first cmdlet that fails, and exits with the code of the last program.
fn powershell_script(script: &RStr) -> Box<RStr> {
    // On the first line so that errors name the right one.
    let mut out = RString::from("$ErrorActionPreference = 'stop'; ");
    out.push_rstr(script);
    // The variable isn't set unless a program was run.
    out.push_rstr("\nif ((Test-Path -LiteralPath variable:\\LASTEXITCODE)) { exit $LASTEXITCODE }");
    out.into()
}

/// The command which runs a script with PowerShell.
///
/// NB: The script isn't a file, since Windows PowerShell doesn't run any unless
/// it is set up to.
fn powershell_command(powershell: &Generic, path: &Path, script: &RStr) -> Command {
    let mut c = powershell.command_in(path);
    c.arg("-Command");
    c.arg(powershell_script(script));
    c
}

/// The extension of a script which is run by the given command, which some
/// programs insist on.
fn script_extension(words: &[RString]) -> &'static str {
    match words.first().map(|program| program.as_raw()) {
        Some("bash" | "sh") => "sh",
        Some("powershell" | "pwsh") => "ps1",
        Some("python") => "py",
        _ => "",
    }
}

/// The command as a line for bash, with `$KICK_SCRIPT_FILE` in place of `{0}`.
fn wsl_command_line(words: &[RString]) -> RString {
    let mut out = RString::from(format!("{NO_HISTORY}exec"));

    for word in words {
        out.push(' ');

        if word.is_empty() {
            out.push_rstr("''");
        }

        for (n, literal) in word.as_raw().split("{0}").enumerate() {
            if n > 0 {
                out.push_rstr("\"$KICK_SCRIPT_FILE\"");
            }

            if !literal.is_empty() {
                out.push_rstr(&*Shell::Bash.escape(literal));
            }
        }
    }

    out
}

/// Find the bash to use, telling how to install it if there is none.
fn find_bash<'a>(c: &SessionConfig<'_, 'a>) -> Result<&'a Generic> {
    let Some(bash) = c.cx.system.bash.first() else {
        if let Os::Windows = &c.cx.os {
            tracing::warn!("{WINDOWS_BASH_MESSAGE}");
        };

        return Err(Message::BashNotAvailable.into());
    };

    Ok(bash)
}

fn setup_same<'a>(
    c: &SessionConfig<'_, 'a>,
    path: &Path,
    run: &Run,
) -> Result<(Command, &'a [PathBuf], Option<ScriptFile>)> {
    match &run.run {
        RunKind::Shell {
            script,
            interpreter,
        } => match interpreter {
            Interpreter::Powershell | Interpreter::Pwsh => {
                let (found, missing) = match interpreter {
                    Interpreter::Pwsh => (&c.cx.system.pwsh, Message::PwshNotAvailable),
                    _ => (&c.cx.system.powershell, Message::PowershellNotAvailable),
                };

                let powershell = found.first().context(missing)?;
                Ok((powershell_command(powershell, path, script), &[], None))
            }
            Interpreter::Bash { pipefail } => {
                let bash = find_bash(c)?;
                let mut c = bash.command_in(path);
                c.args(BASH_ARGS);
                let script_file = ScriptFile::inline(
                    None,
                    ScriptArgument::Last,
                    bash_script(script, *pipefail),
                    "bash",
                );
                Ok((c, &bash.paths, Some(script_file)))
            }
            // Only an interactive bash reads the startup files which set up
            // `PATH`, so it is what starts `sh`.
            Interpreter::Sh => {
                let bash = find_bash(c)?;
                let mut c = bash.command_in(path);
                c.args(["-i", "-c", "exec sh -e \"$0\""]);
                let script_file =
                    ScriptFile::inline(None, ScriptArgument::Last, script.clone(), "sh");
                Ok((c, &bash.paths, Some(script_file)))
            }
            Interpreter::Command(words) => {
                let bash = find_bash(c)?;
                let mut c = bash.command_in(path);
                c.args(["-i", "-c"]);
                c.arg(format!("{NO_HISTORY}exec \"$0\" \"$@\""));
                let argument = ScriptArgument::Within(words.clone());
                let ext = script_extension(words);
                let script_file = ScriptFile::inline(None, argument, script.clone(), ext);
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
    Option<(Cow<'run, RStr>, Interpreter)>,
) {
    let mut seen = HashSet::new();
    let mut wslenv = String::new();
    let mut script_file = None;
    let mut script_source = None;

    let mut c;

    match &run.run {
        RunKind::Shell {
            script,
            interpreter,
        } => {
            match interpreter {
                Interpreter::Powershell | Interpreter::Pwsh => {
                    c = Command::new(interpreter.to_string());
                    // NB: The variables of a script given as an argument would
                    // be replaced by the shell which WSL starts.
                    c.args(["-Command", ". '$KICK_SCRIPT_FILE'"]);
                    script_file = Some(ScriptFile::inline(
                        Some("KICK_SCRIPT_FILE"),
                        ScriptArgument::None,
                        powershell_script(script),
                        "ps1",
                    ));
                }
                Interpreter::Bash { pipefail } => {
                    // NB: Set by `env` since it is up to WSL whether it passes
                    // on a variable which is empty.
                    c = Command::new("env");
                    c.args(["HISTFILE=", "bash"]);
                    c.args(BASH_ARGS);
                    c.arg("$KICK_SCRIPT_FILE");
                    script_file = Some(ScriptFile::inline(
                        Some("KICK_SCRIPT_FILE"),
                        ScriptArgument::None,
                        bash_script(script, *pipefail),
                        "bash",
                    ));
                }
                Interpreter::Sh => {
                    c = Command::new("bash");
                    c.args(["-i", "-c", "exec sh -e $KICK_SCRIPT_FILE"]);
                    script_file = Some(ScriptFile::inline(
                        Some("KICK_SCRIPT_FILE"),
                        ScriptArgument::None,
                        script.clone(),
                        "sh",
                    ));
                }
                Interpreter::Command(words) => {
                    c = Command::new("bash");
                    c.args(["-i", "-c"]);
                    c.arg(wsl_command_line(words));
                    script_file = Some(ScriptFile::inline(
                        Some("KICK_SCRIPT_FILE"),
                        ScriptArgument::None,
                        script.clone(),
                        script_extension(words),
                    ));
                }
            }

            script_source = Some((Cow::Borrowed(script.as_ref()), interpreter.clone()));
        }
        RunKind::Command { command, args } => {
            c = Command::new(command);
            c.args(args.as_ref());
        }
        RunKind::Node {
            script_file: node_script_file,
            ..
        } => {
            c = Command::new("bash");
            // NB: What is given to `-c` isn't saved to the history.
            c.args(["-i", "-c", "exec node $KICK_SCRIPT_FILE"]);
            script_file = Some(ScriptFile::path(
                Some("KICK_SCRIPT_FILE"),
                ScriptArgument::None,
                node_script_file.clone(),
            ));

            let source = RString::from("exec node $KICK_SCRIPT_FILE".to_owned());
            let interpreter = Interpreter::Bash { pipefail: false };
            script_source = Some((Cow::Owned(source), interpreter));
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
        return Err(Message::WslPathMissingMnt.into());
    }

    let drive = it.next().context(Message::WslPathMissingDrive)?;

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

fn step_label(secrets: &Secrets, name: Option<RString>, command: &str) -> String {
    if let Some(name) = name {
        return secrets.hide(&name.to_string()).into_owned();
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

    #[test]
    fn scripts_stop_at_the_first_failure() {
        for (pipefail, expected) in [
            (false, "unset HISTFILE; set -e; false\necho"),
            (true, "unset HISTFILE; set -eo pipefail; false\necho"),
        ] {
            let run = Run::script("false\necho", Interpreter::Bash { pipefail });
            let (command, _, script_file, _) = setup_wsl(&run, []);

            let args = command.args.iter().map(|arg| arg.to_exposed_lossy());
            assert_eq!(command.command.to_exposed_lossy(), "env");
            assert!(args.eq([
                "HISTFILE=",
                "bash",
                "+o",
                "history",
                "-i",
                "$KICK_SCRIPT_FILE"
            ]));

            let Some(ScriptFileKind::Inline { contents, .. }) = script_file.map(|f| f.kind) else {
                panic!("expected a script");
            };

            assert!(contents.str_eq(expected), "{contents}");
        }
    }

    const POWERSHELL_ECHO: &str = "$ErrorActionPreference = 'stop'; echo\n\
        if ((Test-Path -LiteralPath variable:\\LASTEXITCODE)) { exit $LASTEXITCODE }";

    #[test]
    fn shells_are_started_in_wsl() {
        for (interpreter, expected, contents) in [
            (
                Interpreter::Sh,
                &["bash", "-i", "-c", "exec sh -e $KICK_SCRIPT_FILE"][..],
                "echo",
            ),
            (
                Interpreter::Pwsh,
                &["pwsh", "-Command", ". '$KICK_SCRIPT_FILE'"],
                POWERSHELL_ECHO,
            ),
            (
                Interpreter::Powershell,
                &["powershell", "-Command", ". '$KICK_SCRIPT_FILE'"],
                POWERSHELL_ECHO,
            ),
        ] {
            let run = Run::script("echo", interpreter.clone());
            let (command, _, script_file, _) = setup_wsl(&run, []);

            let line = [&command.command].into_iter().chain(&command.args);
            let line = line.map(|arg| arg.to_exposed_lossy());
            assert!(line.eq(expected.iter().copied()), "{interpreter}");

            let written = script_file.map(|file| match file.kind {
                ScriptFileKind::Inline { contents, .. } => contents.to_exposed().into_owned(),
                ScriptFileKind::Existing { .. } => panic!("expected a script"),
            });

            assert_eq!(written.as_deref(), Some(contents), "{interpreter}");
        }
    }

    #[test]
    fn powershell_stops_at_the_first_failure() {
        let powershell = Generic::new("pwsh".into());
        let command = powershell_command(&powershell, Path::new("dir"), RStr::new("echo"));

        assert_eq!(command.command.to_exposed_lossy(), "pwsh");
        assert_eq!(command.current_dir.as_deref(), Some(Path::new("dir")));
        let args = command.args.iter().map(|arg| arg.to_exposed_lossy());
        assert!(args.eq(["-Command", POWERSHELL_ECHO]), "{:?}", command.args);
    }

    #[test]
    fn commands_are_started_in_wsl() {
        for (words, line, extension) in [
            (
                &["bash", "-el", "{0}"][..],
                "export HISTFILE=; exec bash -el \"$KICK_SCRIPT_FILE\"",
                "sh",
            ),
            (
                &["pwsh", "-Command", "& '{0}'"],
                "export HISTFILE=; exec pwsh -Command '& '\\'''\"$KICK_SCRIPT_FILE\"''\\'''",
                "ps1",
            ),
            (
                &["perl", "", "{0}"],
                "export HISTFILE=; exec perl '' \"$KICK_SCRIPT_FILE\"",
                "",
            ),
        ] {
            let words = words.iter().map(|&word| RString::from(word)).collect();
            let run = Run::script("echo", Interpreter::Command(words));
            let (command, wslenv, script_file, _) = setup_wsl(&run, []);

            assert_eq!(command.command.to_exposed_lossy(), "bash");
            let args = command.args.iter().map(|arg| arg.to_exposed_lossy());
            assert!(args.eq(["-i", "-c", line]), "{:?}", command.args);
            assert_eq!(wslenv, "KICK_SCRIPT_FILE/p");

            let Some(ScriptFileKind::Inline { contents, ext }) = script_file.map(|f| f.kind) else {
                panic!("expected a script");
            };

            assert!(contents.str_eq("echo"), "{contents}");
            assert_eq!(ext, extension);
        }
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
            step_label(
                &Secrets::default(),
                Some(RString::from("Build".to_owned())),
                "cargo build"
            ),
            "Build"
        );
        assert_eq!(
            step_label(&Secrets::default(), None, "\n  cargo test --workspace\n"),
            "cargo test --workspace"
        );
        let long = "a".repeat(80);
        let label = step_label(&Secrets::default(), None, &long);
        assert_eq!(label.chars().count(), 60);
        assert!(label.ends_with('…'));
    }
}
