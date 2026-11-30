use std::borrow::Cow;
use std::cell::OnceCell;
use std::collections::{BTreeSet, HashSet};
use std::env;
use std::ffi::OsString;
use std::fmt;
use std::fs::{self, File};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::rc::Rc;
use std::str;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use relative_path::{Component, RelativePath};
use termcolor::WriteColor;

use crate::Distribution;
use crate::cli::ReportedError;
use crate::config::Os;
use crate::process::{Command, OsArg};
use crate::rstr::{RStr, RString};
use crate::shell::Shell;
use crate::workflows::{Matrix, Step};

use super::{
    ActionConfig, Colors, Env, Run, RunKind, RunOn, Schedule, ScheduleBasicCommand, ScheduleUse,
    Scheduler, Session, SessionConfig,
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
        let env = Env::new(batch, None, Some(c))?;
        let label = id.as_ref().to_string();

        let u = Schedule::Use(ScheduleUse::new(
            id.as_ref().as_rc(),
            Rc::new(Step::default()),
            env,
        ));

        Ok(Self {
            run_on: RunOn::Same,
            os: batch.cx.os.clone(),
            commands: vec![u],
            matrix: None,
            kind: BatchKind::Workflow { label: Some(label) },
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

    /// Commit a batch, writing formatted output to `o`.
    ///
    /// Unless `c.interactive` is set, child stdout and stderr are captured and
    /// merged in chronological order so each command's exit status and output
    /// can be rendered compactly (and safely buffered when running repos in
    /// parallel).
    pub(crate) async fn commit<O>(
        self,
        o: &mut O,
        c: &SessionConfig<'_, '_>,
        session: &mut Session,
    ) -> Result<()>
    where
        O: ?Sized + WriteColor,
    {
        let mut scheduler = Scheduler::new();

        let scripts_dir = OnceCell::<PathBuf>::new();

        let get_scripts_dir = || -> Result<&Path> {
            if let Some(dir) = scripts_dir.get() {
                return Ok(dir);
            }

            let dir = c.cx.paths.cache.context("Missing cache directory")?;
            Ok(scripts_dir.get_or_init(|| dir.join("scripts")))
        };

        let is_plain_command = matches!(self.kind, BatchKind::Command);
        let repo_name = if c.display_path.is_empty() {
            String::from(".")
        } else {
            c.display_path.to_string()
        };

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

            if let BatchKind::Workflow { label } = &self.kind {
                write_workflow_header(
                    o,
                    &c.colors,
                    &repo_name,
                    run_on,
                    label.as_deref(),
                    self.matrix.as_ref(),
                )?;
            }

            for run in self.commands.iter() {
                scheduler.push_back(run.clone());
            }

            while let Some(run) = scheduler.advance(o, c, session, &os)? {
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

                let mut run_command;
                let mut paths = &[][..];
                let mut display_command = None;
                let script_file;
                let mut script_source = None;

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

                let mut skipped = run.skipped.as_deref();

                match run_on {
                    RunOn::Same => {
                        let skip;

                        (skip, run_command, paths, script_file) = setup_same(c, path, &run)?;

                        if skip && skipped.is_none() {
                            skipped = Some("incompatible with distro");
                        }

                        for (key, value) in env {
                            run_command.env(key, value);
                        }

                        if let Some(script) = &script_file
                            && let ScriptFileKind::Inline { contents, .. } = &script.kind
                        {
                            script_source = Some((Cow::Borrowed(contents.as_ref()), c.shell));
                        }
                    }
                    RunOn::Wsl(dist) => {
                        let Some(wsl) = c.cx.system.wsl.first() else {
                            bail!("WSL not available");
                        };

                        let mut command;
                        let wslenv;

                        (command, wslenv, script_file, script_source) =
                            setup_wsl(&run, env_keys.map(String::as_str));

                        run_command = wsl.shell(path, dist);
                        run_command.arg(&command.command);
                        run_command.args(&command.args);

                        for (key, value) in env {
                            run_command.env(key.clone(), value.clone());
                            command.env(key, value);
                        }

                        if !wslenv.is_empty() {
                            run_command.env("WSLENV", wslenv);
                        }

                        display_command = Some(command);
                    }
                };

                let mut make_script = None;

                if let Some(script_file) = &script_file {
                    let script_path = match &script_file.kind {
                        ScriptFileKind::Inline { contents, ext } => {
                            let scripts_dir = get_scripts_dir()?;

                            let sequence = session.sequence();
                            let process_id = c.process_id;

                            let id = match scheduler.id("-", run.id.as_deref()) {
                                Some(mut id) => {
                                    id.push('-');
                                    id
                                }
                                None => RString::new(),
                            };

                            let script_path = Rc::<Path>::from(
                                scripts_dir.join(format!("kick-{id}{process_id}-{sequence}.{ext}")),
                            );

                            make_script = Some((script_path.clone(), contents));
                            script_path
                        }
                        ScriptFileKind::Existing { path } => path.clone(),
                    };

                    if let Some(variable) = script_file.variable {
                        run_command.env(variable, script_path.clone());
                    }

                    if script_file.argument {
                        run_command.arg(script_path.clone());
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

                    run_command.env("PATH", paths);
                } else if matches!(run_on, RunOn::Wsl(..)) {
                    run_command.env_remove("PATH");
                }

                let indent = if is_plain_command { "" } else { "  " };

                let (display_text, step_name, command_details) = {
                    let display_impl;

                    let display: &dyn fmt::Display;
                    let shell;
                    let display_env;
                    let display_env_remove;

                    'display: {
                        if c.verbose >= 2 {
                            display_impl = run_command.display_with(c.shell).with_exposed(c.exposed);
                            display = &display_impl;
                            shell = c.shell;
                            display_env = &run_command.env;
                            display_env_remove = &run_command.env_remove;
                            break 'display;
                        }

                        let current_command = display_command.as_ref().unwrap_or(&run_command);

                        display_env = &current_command.env;
                        display_env_remove = &current_command.env_remove;

                        if let Some((ref script_source, this_shell)) = script_source {
                            display = script_source;
                            shell = this_shell;
                            break 'display;
                        }

                        display_impl = display_command
                            .as_ref()
                            .unwrap_or(&run_command)
                            .display_with(c.shell)
                            .with_exposed(c.exposed);

                        display = &display_impl;
                        shell = c.shell;
                    };

                    let display_text = if is_plain_command && c.interactive {
                        Some(display.to_string())
                    } else {
                        None
                    };

                    let step_name = if is_plain_command {
                        None
                    } else {
                        Some(step_label(
                            scheduler.name(" / ", run.name.as_deref()),
                            display,
                        ))
                    };

                    let command_details = if c.dry_run || c.verbose >= 1 {
                        Some(render_command_details(
                            c,
                            shell,
                            display,
                            display_env,
                            display_env_remove,
                        ))
                    } else {
                        None
                    };

                    (display_text, step_name, command_details)
                };

                if let Some(skipped) = skipped {
                    if is_plain_command {
                        write_plain_skipped(o, &c.colors, &repo_name, run_on, skipped)?;
                    } else {
                        write_step_skipped(
                            o,
                            &c.colors,
                            step_name.as_deref().unwrap_or_default(),
                            skipped,
                        )?;
                    }
                    continue;
                }

                if c.dry_run {
                    if is_plain_command {
                        write_plain_dry_run(o, &c.colors, &repo_name, run_on)?;
                    } else {
                        write_step_dry_run(
                            o,
                            &c.colors,
                            step_name.as_deref().unwrap_or_default(),
                        )?;
                    }

                    if let Some(details) = &command_details {
                        write_command_details(
                            o,
                            c,
                            indent,
                            details,
                            script_source.as_ref(),
                        )?;
                    }
                    continue;
                }

                truncate(run.files())?;

                make_dirs(
                    run.dirs()
                        .chain(make_script.as_ref().and_then(|(s, _)| s.parent())),
                )?;

                if let Some((p, contents)) = make_script.take() {
                    tracing::trace!(?p, "Writing temporary script");

                    fs::write(&p, contents.to_exposed().as_bytes())
                        .with_context(|| anyhow!("Failed to write script file: {}", p.tilde()))?;

                    session.remove_path(&p);
                }

                set_interactive(&mut run_command, c.interactive);

                let status = if c.interactive {
                    if is_plain_command {
                        write_plain_interactive_header(
                            o,
                            &c.colors,
                            &repo_name,
                            run_on,
                            display_text.as_deref().unwrap_or_default(),
                        )?;
                    } else {
                        write_step_running(
                            o,
                            &c.colors,
                            step_name.as_deref().unwrap_or_default(),
                        )?;
                    }

                    if c.verbose >= 1
                        && let Some(details) = &command_details
                    {
                        write_command_details(
                            o,
                            c,
                            indent,
                            details,
                            script_source.as_ref(),
                        )?;
                    }

                    let started = Instant::now();
                    let status = run_command.status()?;
                    let elapsed = started.elapsed();

                    if !status.success() {
                        if is_plain_command {
                            write_plain_status(o, &c.colors, &repo_name, run_on, status, elapsed)?;
                        } else {
                            write_step_status(
                                o,
                                &c.colors,
                                step_name.as_deref().unwrap_or_default(),
                                status,
                                elapsed,
                            )?;
                        }
                    }

                    status
                } else {
                    let started = Instant::now();
                    let merged = run_command.merged_output_async().await?;
                    let elapsed = started.elapsed();

                    if is_plain_command {
                        write_plain_status(
                            o,
                            &c.colors,
                            &repo_name,
                            run_on,
                            merged.status,
                            elapsed,
                        )?;
                    } else {
                        write_step_status(
                            o,
                            &c.colors,
                            step_name.as_deref().unwrap_or_default(),
                            merged.status,
                            elapsed,
                        )?;
                    }

                    if c.verbose >= 1
                        && let Some(details) = &command_details
                    {
                        write_command_details(
                            o,
                            c,
                            indent,
                            details,
                            script_source.as_ref(),
                        )?;
                    }

                    // For plain commands, always show merged output. For
                    // workflows/actions, show merged output on failure or when
                    // verbose (`-V` / `-VV`) is requested.
                    let show_output = is_plain_command || !merged.status.success() || c.verbose >= 1;

                    if show_output && !merged.output.is_empty() {
                        write_gutter_output(o, &c.colors, indent, &merged.output)?;
                    }

                    merged.status
                };

                if !status.success() {
                    return Err(anyhow::Error::new(ReportedError::new(status.to_string())));
                }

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

                purge_dirs(run.purge_dirs())?;
            }
        }

        Ok(())
    }

    fn runners(&self, opts: &[(RunOn, Os)]) -> BTreeSet<(RunOn, Os)> {
        let mut set = BTreeSet::new();
        set.extend(opts.iter().cloned());
        set.insert((self.run_on, self.os.clone()));
        set
    }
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

/// Truncate the given collection of files and ensure they exist, creating
/// their parent directories as needed.
fn truncate<I>(paths: I) -> Result<()>
where
    I: IntoIterator<Item: AsRef<Path>>,
{
    for path in paths {
        let path = path.as_ref();

        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)
                .with_context(|| anyhow!("Failed to create directory: {}", parent.tilde()))?;
        }

        File::create(path)
            .with_context(|| anyhow!("Failed to truncate temporary file: {}", path.tilde()))?;
    }

    Ok(())
}

/// Create the given collection of directories.
fn make_dirs<I>(paths: I) -> Result<()>
where
    I: IntoIterator<Item: AsRef<Path>>,
{
    for path in paths {
        let path = path.as_ref();

        fs::create_dir_all(path)
            .with_context(|| anyhow!("Failed to create directory: {}", path.tilde()))?;
    }

    Ok(())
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
) -> Result<(bool, Command, &'a [PathBuf], Option<ScriptFile>)> {
    let mut skip = false;

    match &run.run {
        RunKind::Shell { script, shell } => {
            if let Some(dist) = as_same_dist_specific(c, script.to_exposed().as_ref()) {
                skip = !dist.contains(&c.cx.dist);
            }

            match shell {
                Shell::Powershell => {
                    let Some(powershell) = c.cx.system.powershell.first() else {
                        bail!("PowerShell not available");
                    };

                    let mut c = powershell.command_in(path);
                    c.arg("-Command");
                    c.arg(script);
                    Ok((skip, c, &[], None))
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
                    Ok((skip, c, &bash.paths, Some(script_file)))
                }
            }
        }
        RunKind::Command { command, args } => {
            let mut c = Command::new(command);
            c.args(args.as_ref());
            c.current_dir(path);
            Ok((skip, c, &[], None))
        }
        RunKind::Node {
            node_version,
            script_file,
        } => {
            let node = c.cx.system.find_node(*node_version)?;
            let mut c = Command::new(&node.path);
            c.arg(script_file);
            c.current_dir(path);
            Ok((skip, c, &[], None))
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

fn format_duration(d: Duration) -> String {
    let ms = d.as_millis();
    if ms < 1000 {
        format!("{ms}ms")
    } else if d.as_secs() < 60 {
        format!("{:.1}s", d.as_secs_f32())
    } else {
        let total = d.as_secs();
        let mins = total / 60;
        let rem = total % 60;
        format!("{mins}m{rem:02}s")
    }
}

fn format_exit_status(status: ExitStatus) -> String {
    if let Some(code) = status.code() {
        format!("exit {code}")
    } else {
        status.to_string()
    }
}

fn step_label(name: Option<RString>, display: &dyn fmt::Display) -> String {
    if let Some(name) = name {
        return name.to_string();
    }

    let raw = display.to_string();
    let first_line = raw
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

fn write_run_on_suffix<O>(o: &mut O, colors: &Colors, run_on: RunOn) -> Result<()>
where
    O: ?Sized + WriteColor,
{
    if let RunOn::Wsl(dist) = run_on {
        o.set_color(&colors.muted)?;
        write!(o, " on ")?;
        o.reset()?;
        o.set_color(&colors.accent)?;
        write!(o, "{dist} (WSL)")?;
        o.reset()?;
    }

    Ok(())
}

fn write_workflow_header<O>(
    o: &mut O,
    colors: &Colors,
    repo_name: &str,
    run_on: RunOn,
    label: Option<&str>,
    matrix: Option<&Matrix>,
) -> Result<()>
where
    O: ?Sized + WriteColor,
{
    o.set_color(&colors.accent)?;
    write!(o, "▸ ")?;
    o.reset()?;

    o.set_color(&colors.title)?;
    write!(o, "{repo_name}")?;
    o.reset()?;

    write_run_on_suffix(o, colors, run_on)?;

    if let Some(label) = label {
        o.set_color(&colors.muted)?;
        write!(o, " · ")?;
        o.reset()?;
        o.set_color(&colors.accent)?;
        write!(o, "{label}")?;
        o.reset()?;
    }

    if let Some(matrix) = matrix {
        write!(o, " ")?;
        o.set_color(&colors.matrix)?;
        write!(o, "{}", matrix.display())?;
        o.reset()?;
    }

    writeln!(o)?;
    Ok(())
}

fn write_status_suffix<O>(
    o: &mut O,
    colors: &Colors,
    status: ExitStatus,
    elapsed: Duration,
) -> Result<()>
where
    O: ?Sized + WriteColor,
{
    let dur = format_duration(elapsed);

    if status.success() {
        o.set_color(&colors.muted)?;
        writeln!(o, " ({dur})")?;
        o.reset()?;
    } else {
        o.set_color(&colors.muted)?;
        write!(o, " (")?;
        o.reset()?;
        o.set_color(&colors.err)?;
        write!(o, "{}", format_exit_status(status))?;
        o.reset()?;
        o.set_color(&colors.muted)?;
        writeln!(o, ", {dur})")?;
        o.reset()?;
    }

    Ok(())
}

fn write_plain_status<O>(
    o: &mut O,
    colors: &Colors,
    repo_name: &str,
    run_on: RunOn,
    status: ExitStatus,
    elapsed: Duration,
) -> Result<()>
where
    O: ?Sized + WriteColor,
{
    if status.success() {
        o.set_color(&colors.ok)?;
        write!(o, "✓ ")?;
    } else {
        o.set_color(&colors.err)?;
        write!(o, "✗ ")?;
    }
    o.reset()?;

    o.set_color(&colors.title)?;
    write!(o, "{repo_name}")?;
    o.reset()?;

    write_run_on_suffix(o, colors, run_on)?;
    write_status_suffix(o, colors, status, elapsed)
}

fn write_plain_skipped<O>(
    o: &mut O,
    colors: &Colors,
    repo_name: &str,
    run_on: RunOn,
    skipped: &str,
) -> Result<()>
where
    O: ?Sized + WriteColor,
{
    o.set_color(&colors.skip_cond)?;
    write!(o, "○ ")?;
    o.reset()?;

    o.set_color(&colors.title)?;
    write!(o, "{repo_name}")?;
    o.reset()?;

    write_run_on_suffix(o, colors, run_on)?;

    write!(o, " ")?;
    o.set_color(&colors.skip_cond)?;
    writeln!(o, "(skipped: {skipped})")?;
    o.reset()?;
    Ok(())
}

fn write_plain_dry_run<O>(
    o: &mut O,
    colors: &Colors,
    repo_name: &str,
    run_on: RunOn,
) -> Result<()>
where
    O: ?Sized + WriteColor,
{
    o.set_color(&colors.warn)?;
    write!(o, "○ ")?;
    o.reset()?;

    o.set_color(&colors.title)?;
    write!(o, "{repo_name}")?;
    o.reset()?;

    write_run_on_suffix(o, colors, run_on)?;

    o.set_color(&colors.muted)?;
    writeln!(o, " (dry-run)")?;
    o.reset()?;
    Ok(())
}

fn write_plain_interactive_header<O>(
    o: &mut O,
    colors: &Colors,
    repo_name: &str,
    run_on: RunOn,
    display: &str,
) -> Result<()>
where
    O: ?Sized + WriteColor,
{
    o.set_color(&colors.accent)?;
    write!(o, "▸ ")?;
    o.reset()?;

    o.set_color(&colors.title)?;
    write!(o, "{repo_name}")?;
    o.reset()?;

    write_run_on_suffix(o, colors, run_on)?;

    o.set_color(&colors.muted)?;
    writeln!(o, " · {display}")?;
    o.reset()?;
    Ok(())
}

fn write_step_status<O>(
    o: &mut O,
    colors: &Colors,
    step_name: &str,
    status: ExitStatus,
    elapsed: Duration,
) -> Result<()>
where
    O: ?Sized + WriteColor,
{
    write!(o, "  ")?;
    if status.success() {
        o.set_color(&colors.ok)?;
        write!(o, "✓ ")?;
    } else {
        o.set_color(&colors.err)?;
        write!(o, "✗ ")?;
    }
    o.reset()?;

    if !status.success() {
        o.set_color(&colors.title)?;
        write!(o, "{step_name}")?;
        o.reset()?;
    } else {
        write!(o, "{step_name}")?;
    }

    write_status_suffix(o, colors, status, elapsed)
}

fn write_step_skipped<O>(o: &mut O, colors: &Colors, step_name: &str, skipped: &str) -> Result<()>
where
    O: ?Sized + WriteColor,
{
    write!(o, "  ")?;
    o.set_color(&colors.skip_cond)?;
    write!(o, "○ ")?;
    o.reset()?;

    o.set_color(&colors.muted)?;
    write!(o, "{step_name} ")?;
    o.reset()?;

    o.set_color(&colors.skip_cond)?;
    writeln!(o, "(skipped: {skipped})")?;
    o.reset()?;
    Ok(())
}

fn write_step_dry_run<O>(o: &mut O, colors: &Colors, step_name: &str) -> Result<()>
where
    O: ?Sized + WriteColor,
{
    write!(o, "  ")?;
    o.set_color(&colors.warn)?;
    write!(o, "○ ")?;
    o.reset()?;

    write!(o, "{step_name}")?;

    o.set_color(&colors.muted)?;
    writeln!(o, " (dry-run)")?;
    o.reset()?;
    Ok(())
}

fn write_step_running<O>(o: &mut O, colors: &Colors, step_name: &str) -> Result<()>
where
    O: ?Sized + WriteColor,
{
    write!(o, "  ")?;
    o.set_color(&colors.accent)?;
    write!(o, "▸ ")?;
    o.reset()?;
    o.set_color(&colors.title)?;
    writeln!(o, "{step_name}")?;
    o.reset()?;
    Ok(())
}

fn render_command_details(
    c: &SessionConfig<'_, '_>,
    shell: Shell,
    display: &dyn fmt::Display,
    display_env: &[(OsString, OsArg)],
    display_env_remove: &[OsString],
) -> String {
    use std::fmt::Write as _;

    let mut rendered = String::new();

    match shell {
        Shell::Bash => {
            if c.verbose >= 2 {
                for (key, value) in display_env {
                    let key = key.to_string_lossy();
                    let value = if c.exposed {
                        value.to_exposed_lossy()
                    } else {
                        value.to_string_lossy()
                    };
                    let value = shell.escape(value.as_ref());
                    let _ = write!(rendered, "{key}={value} ");
                }

                for key in display_env_remove {
                    let key = key.to_string_lossy();
                    let _ = write!(rendered, "{key}=\"\" ");
                }
            }

            let _ = write!(rendered, "{display}");
        }
        Shell::Powershell => {
            if c.verbose >= 2 && !display_env.is_empty() {
                let _ = writeln!(rendered, "powershell -Command {{");

                for (key, value) in display_env {
                    let key = key.to_string_lossy();
                    let value = if c.exposed {
                        value.to_exposed_lossy()
                    } else {
                        value.to_string_lossy()
                    };
                    let value = shell.escape_string(value.as_ref());

                    if shell.is_env_literal(key.as_ref()) {
                        let _ = writeln!(rendered, r#"  $Env:{key}={value};"#);
                    } else {
                        let _ = writeln!(rendered, r#"  ${{Env:{key}={value}}};"#);
                    }
                }

                for key in display_env_remove {
                    let key = key.to_string_lossy();
                    let _ = writeln!(rendered, r#"  Remove-Item Env:{key};"#);
                }

                let _ = writeln!(rendered, "  {display}");
                let _ = write!(rendered, "}}");
            } else {
                let _ = write!(rendered, "{display}");
            }
        }
    }

    rendered
}

fn write_command_details<O>(
    o: &mut O,
    c: &SessionConfig<'_, '_>,
    indent: &str,
    rendered: &str,
    script_source: Option<&(Cow<'_, RStr>, Shell)>,
) -> Result<()>
where
    O: ?Sized + WriteColor,
{
    for (idx, line) in rendered.lines().enumerate() {
        write!(o, "{indent}")?;
        o.set_color(&c.colors.muted)?;
        if idx == 0 {
            write!(o, "│ $ ")?;
        } else {
            write!(o, "│   ")?;
        }
        writeln!(o, "{line}")?;
        o.reset()?;
    }

    if c.verbose >= 2
        && let Some((source, shell)) = script_source
    {
        write!(o, "{indent}")?;
        o.set_color(&c.colors.muted)?;
        writeln!(o, "│ # {shell} script:")?;
        o.reset()?;
        write_gutter_output(o, &c.colors, indent, source.to_string().as_bytes())?;
    }

    Ok(())
}

fn write_gutter_output<O>(o: &mut O, colors: &Colors, indent: &str, bytes: &[u8]) -> Result<()>
where
    O: ?Sized + WriteColor,
{
    if bytes.is_empty() {
        return Ok(());
    }

    let trimmed = bytes.strip_suffix(b"\n").unwrap_or(bytes);
    let trimmed = trimmed.strip_suffix(b"\r").unwrap_or(trimmed);

    for line in trimmed.split(|&b| b == b'\n') {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        o.reset()?;
        write!(o, "{indent}")?;
        o.set_color(&colors.muted)?;
        write!(o, "│")?;
        o.reset()?;
        if !line.is_empty() {
            write!(o, " ")?;
            o.write_all(line)?;
        }
        writeln!(o)?;
    }

    o.reset()?;
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn reads_eof(interactive: bool) -> Command {
        let mut command = Command::new("sh");
        command.args(["-c", "if read line; then exit 1; else exit 0; fi"]);
        set_interactive(&mut command, interactive);
        command
    }

    fn pagers(command: &mut Command) -> String {
        command.args([
            "-c",
            "printf '%s,%s' \"${GIT_PAGER-unset}\" \"${PAGER-unset}\"",
        ]);
        let output = command.output().unwrap();
        assert!(output.status.success());
        String::from_utf8(output.stdout).unwrap()
    }

    #[test]
    fn stdin_is_closed_by_default() {
        let mut command = reads_eof(false);
        assert!(command.has_stdin());
        assert!(command.status().unwrap().success());
    }

    #[test]
    fn interactive_inherits_stdin() {
        assert!(!reads_eof(true).has_stdin());
    }

    #[test]
    fn pagers_are_disabled_by_default() {
        let mut command = Command::new("sh");
        set_interactive(&mut command, false);
        assert_eq!(pagers(&mut command), "cat,cat");
    }

    #[test]
    fn explicit_pager_is_kept() {
        let mut command = Command::new("sh");
        command.env("PAGER", "more");
        set_interactive(&mut command, false);
        assert_eq!(pagers(&mut command), "cat,more");
    }

    #[test]
    fn interactive_keeps_pagers() {
        let mut command = Command::new("sh");
        set_interactive(&mut command, true);
        assert!(command.env.is_empty());
    }

    #[test]
    fn format_durations() {
        assert_eq!(format_duration(Duration::from_millis(0)), "0ms");
        assert_eq!(format_duration(Duration::from_millis(42)), "42ms");
        assert_eq!(format_duration(Duration::from_millis(1250)), "1.2s");
        assert_eq!(format_duration(Duration::from_secs(65)), "1m05s");
    }

    #[test]
    fn plain_status_and_gutter_output() {
        use std::os::unix::process::ExitStatusExt;
        use termcolor::Buffer;

        let colors = Colors::new();
        let mut buf = Buffer::no_color();

        write_plain_status(
            &mut buf,
            &colors,
            "repos/foo",
            RunOn::Same,
            ExitStatus::from_raw(0),
            Duration::from_millis(15),
        )
        .unwrap();
        write_gutter_output(&mut buf, &colors, "", b"line 1\r\n\r\nline 2\n").unwrap();

        write_plain_status(
            &mut buf,
            &colors,
            "repos/bar",
            RunOn::Same,
            ExitStatus::from_raw(2 << 8),
            Duration::from_millis(1200),
        )
        .unwrap();
        write_gutter_output(&mut buf, &colors, "", b"boom").unwrap();

        assert_eq!(
            String::from_utf8(buf.into_inner()).unwrap(),
            "✓ repos/foo (15ms)\n│ line 1\n│\n│ line 2\n✗ repos/bar (exit 2, 1.2s)\n│ boom\n"
        );
    }

    #[test]
    fn workflow_header_and_steps_formatting() {
        use std::os::unix::process::ExitStatusExt;
        use termcolor::Buffer;

        let colors = Colors::new();
        let mut buf = Buffer::no_color();

        write_workflow_header(
            &mut buf,
            &colors,
            "repos/foo",
            RunOn::Same,
            Some("ci / build"),
            None,
        )
        .unwrap();
        write_step_status(
            &mut buf,
            &colors,
            "Checkout",
            ExitStatus::from_raw(0),
            Duration::from_millis(80),
        )
        .unwrap();
        write_step_skipped(&mut buf, &colors, "Clippy", "incompatible with distro").unwrap();
        write_step_status(
            &mut buf,
            &colors,
            "Test",
            ExitStatus::from_raw(101 << 8),
            Duration::from_millis(2500),
        )
        .unwrap();
        write_gutter_output(&mut buf, &colors, "  ", b"test foo ... FAILED\n").unwrap();

        assert_eq!(
            String::from_utf8(buf.into_inner()).unwrap(),
            "▸ repos/foo · ci / build\n  ✓ Checkout (80ms)\n  ○ Clippy (skipped: incompatible with distro)\n  ✗ Test (exit 101, 2.5s)\n  │ test foo ... FAILED\n"
        );
    }

    #[test]
    fn step_label_falls_back_to_truncated_command() {
        assert_eq!(
            step_label(Some(RString::from("Build".to_owned())), &"cargo build"),
            "Build"
        );
        assert_eq!(step_label(None, &"\n  cargo test --workspace\n"), "cargo test --workspace");
        let long = "a".repeat(80);
        let label = step_label(None, &long);
        assert_eq!(label.chars().count(), 60);
        assert!(label.ends_with('…'));
    }
}
