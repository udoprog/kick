//! Deciding what a deployment changes on a machine.
//!
//! [`Install::decide`] compares what is being deployed with the [`State`] of
//! the machine, and settles on the [`Steps`] which bring it up to date. The
//! script which carries them out is a flat list of commands, so there is nothing
//! left for it to decide.

use std::collections::HashMap;
use std::fmt::{self, Write as _};
use std::path::PathBuf;

use anyhow::{Context, Result, anyhow};

use crate::config::{ConfigCommand, Deploy, SystemdScope};
use crate::packaging::Mode;
use crate::shell::Shell;

use super::Common;
use super::events::Marker;
use super::state::{Checksum, Installed, State};

const SHELL: Shell = Shell::Bash;

/// Where files are installed from.
#[derive(Clone, Copy)]
pub(super) enum Sources<'a> {
    /// Files are uploaded into the given staging directory.
    Staged(&'a str),
    /// Files are installed from where they are, as `(path, staged name)`.
    Local(&'a [(PathBuf, String)]),
}

impl Sources<'_> {
    /// The path a file is installed from.
    pub(super) fn display(&self, name: &str) -> String {
        match self {
            Sources::Staged(dir) => format!("{dir}/{name}"),
            Sources::Local(files) => files
                .iter()
                .find(|(_, n)| n == name)
                .map(|(path, _)| path.display().to_string())
                .unwrap_or_else(|| name.to_owned()),
        }
    }
}

/// What is installed on a machine.
pub(super) struct Install<'a> {
    /// The subcommand of `kick` which installs it.
    pub(super) command: &'a str,
    pub(super) opts: &'a Common,
    pub(super) config: &'a Deploy,
    /// The prefix of privileged commands.
    pub(super) sudo: &'a str,
    pub(super) scope: SystemdScope,
    /// The binary being installed, unless it is installed by `commands`.
    pub(super) binary: Option<&'a str>,
    pub(super) bin_dir: &'a str,
    /// Extra files, as `(staged file name, destination, mode)`.
    pub(super) files: &'a [(String, String, Mode)],
    pub(super) unit_dir: &'a str,
    /// The name and file name of the service, if any.
    pub(super) unit: Option<(&'a str, &'a str)>,
    /// The file name of the socket unit which activates the service, if any.
    pub(super) socket: Option<&'a str>,
    /// The sysusers.d file installed with the service, if any.
    pub(super) sysusers: Option<SysusersInstall<'a>>,
    pub(super) sources: Sources<'a>,
}

/// The sysusers.d file being installed.
#[derive(Clone, Copy)]
pub(super) struct SysusersInstall<'a> {
    /// The directory the file is installed into.
    pub(super) dir: &'a str,
    pub(super) file_name: &'a str,
    /// The users the file creates.
    pub(super) users: &'a [String],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ItemKind {
    Binary,
    File,
    Unit,
    Socket,
    Sysusers,
}

/// A file which is installed if it differs from what is already installed.
pub(super) struct Item<'a> {
    pub(super) kind: ItemKind,
    /// The name the file is staged as.
    pub(super) name: &'a str,
    /// The path the file is installed to.
    pub(super) dest: String,
    /// The directory to create first, unless `install` is left to do it.
    pub(super) dir: Option<&'a str>,
    pub(super) mode: u32,
    /// The sudo prefix needed to access the file.
    pub(super) sudo: &'a str,
}

impl Item<'_> {
    /// What the file is called when it is why the service is restarted.
    fn reason(&self) -> String {
        match self.kind {
            ItemKind::Binary => String::from("binary"),
            ItemKind::File => self.dest.clone(),
            ItemKind::Unit | ItemKind::Socket | ItemKind::Sysusers => self.name.to_owned(),
        }
    }
}

/// Why something is done.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Why {
    New,
    Changed,
    Mode(u32),
    Forced,
    MissingUser(String),
}

impl fmt::Display for Why {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Why::New => write!(f, "new"),
            Why::Changed => write!(f, "changed"),
            Why::Mode(mode) => write!(f, "mode was {mode:o}"),
            Why::Forced => write!(f, "forced"),
            Why::MissingUser(user) => write!(f, "user {user} missing"),
        }
    }
}

/// How the service came to be running.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Started {
    Started,
    Restarted,
}

impl fmt::Display for Started {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Started::Started => write!(f, "started"),
            Started::Restarted => write!(f, "restarted"),
        }
    }
}

/// What a [`Step`] does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Action {
    /// Unpack the files into the staging directory as they arrive.
    Upload {
        files: usize,
    },
    /// Stop the service since the given kind of file is replaced.
    Stop {
        service: String,
        changed: &'static str,
    },
    Install {
        dest: String,
        why: Why,
    },
    Sysusers {
        dest: String,
        why: Why,
    },
    Reload {
        changed: Vec<String>,
    },
    /// Run a configured command.
    Run {
        option: &'static str,
        line: String,
    },
    Enable {
        unit: String,
    },
    Restart {
        service: String,
        changed: Vec<String>,
    },
    Start {
        service: String,
    },
    /// Check that the service is still running.
    Check {
        service: String,
    },
    /// Remove the uploaded files.
    Cleanup,
}

impl Action {
    /// The command line it was configured with.
    pub(super) fn line(&self) -> Option<&str> {
        match self {
            Action::Run { line, .. } => Some(line),
            _ => None,
        }
    }

    /// What came out of it once its commands have succeeded, which is mostly
    /// why it was done.
    pub(super) fn result(&self) -> Option<String> {
        match self {
            Action::Stop { changed, .. } => Some(format!("{changed} changed")),
            Action::Install { why, .. } | Action::Sysusers { why, .. } => Some(why.to_string()),
            Action::Reload { changed } | Action::Restart { changed, .. } => {
                Some(format!("{} changed", changed.join(", ")))
            }
            Action::Start { .. } => Some(String::from("was not running")),
            Action::Check { .. } => Some(String::from("active")),
            Action::Upload { .. }
            | Action::Run { .. }
            | Action::Enable { .. }
            | Action::Cleanup => None,
        }
    }

    /// What it means that a command failed, if that is more than that it did.
    pub(super) fn failed(&self) -> Option<&'static str> {
        match self {
            Action::Check { .. } => Some("not active"),
            _ => None,
        }
    }
}

/// What the action is doing.
impl fmt::Display for Action {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Action::Upload { files } => write!(f, "uploading {files} {}", plural(*files)),
            Action::Stop { service, .. } => write!(f, "stopping {service}"),
            Action::Install { dest, .. } => write!(f, "installing {dest}"),
            Action::Sysusers { dest, .. } => write!(f, "running systemd-sysusers {dest}"),
            Action::Reload { .. } => write!(f, "reloading systemd"),
            Action::Run { option, .. } => write!(f, "running {option}"),
            Action::Enable { unit } => write!(f, "enabling {unit}"),
            Action::Restart { service, .. } => write!(f, "restarting {service}"),
            Action::Start { service } => write!(f, "starting {service}"),
            Action::Check { service } => write!(f, "checking that {service} is active"),
            Action::Cleanup => write!(f, "cleaning up the uploaded files"),
        }
    }
}

fn plural(files: usize) -> &'static str {
    if files == 1 { "file" } else { "files" }
}

/// Something done on the machine being deployed to.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Step {
    pub(super) action: Action,
    /// The command lines the step runs, in order.
    pub(super) commands: Vec<String>,
    /// A command line which tells more about why the last command failed. It is
    /// reported on as the command which comes after it.
    pub(super) on_failure: Option<String>,
    /// What to tell if the step fails and the next deployment doesn't make up
    /// for it, since it finds every file in place.
    pub(super) hint: Option<String>,
}

impl Step {
    fn new(action: Action, commands: impl IntoIterator<Item = String>) -> Self {
        Self {
            action,
            commands: commands.into_iter().collect(),
            on_failure: None,
            hint: None,
        }
    }
}

/// Whether the service is running once a step has failed.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Running {
    No,
    Maybe,
    Yes,
}

/// Everything done on the machine being deployed to.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Steps {
    pub(super) steps: Vec<Step>,
    /// Every file, and why it is installed unless it is left alone.
    pub(super) files: Vec<(String, Option<Why>)>,
    /// The staged names of the files which are installed.
    pub(super) installed: Vec<String>,
    /// What has been done once every step has succeeded.
    pub(super) summary: String,
}

impl<'a> Install<'a> {
    /// The service, if the deployment is allowed to start and stop it.
    pub(super) fn service(&self) -> Option<&'a str> {
        self.unit
            .map(|(name, _)| name)
            .filter(|_| !self.opts.no_restart)
    }

    /// Whether the service is started if it isn't running.
    ///
    /// A service activated by a socket is not expected to be running, so it is
    /// left to the socket to start it.
    pub(super) fn starts_service(&self) -> bool {
        self.service().is_some() && self.socket.is_none()
    }

    pub(super) fn users(&self) -> &'a [String] {
        self.sysusers.map_or(&[], |conf| conf.users)
    }

    /// The sudo prefix of everything which has to do with units.
    ///
    /// A user unit belongs to the user being deployed as, so neither it nor
    /// its manager has any use for sudo, and `sudo systemctl --user` would talk
    /// to the wrong manager.
    fn unit_sudo(&self) -> &'a str {
        match self.scope {
            SystemdScope::System => self.sudo,
            SystemdScope::User => "",
        }
    }

    fn systemd(&self, program: &str) -> String {
        match self.scope {
            SystemdScope::System => format!("{}{program}", self.sudo),
            SystemdScope::User => format!("{program} --user"),
        }
    }

    pub(super) fn systemctl(&self) -> String {
        self.systemd("systemctl")
    }

    /// The files being installed, in order.
    pub(super) fn items(&self) -> Vec<Item<'a>> {
        let unit_sudo = self.unit_sudo();
        let mut items = Vec::new();

        if let Some(name) = self.binary {
            items.push(Item {
                kind: ItemKind::Binary,
                name,
                dest: format!("{}/{name}", self.bin_dir),
                dir: Some(self.bin_dir),
                mode: 0o755,
                sudo: self.sudo,
            });
        }

        for (name, dest, mode) in self.files {
            items.push(Item {
                kind: ItemKind::File,
                name,
                dest: dest.clone(),
                dir: None,
                mode: mode.permissions(),
                sudo: self.sudo,
            });
        }

        let unit = self.unit.map(|(_, name)| (ItemKind::Unit, name));
        let socket = self.socket.map(|name| (ItemKind::Socket, name));

        for (kind, name) in unit.into_iter().chain(unit.and(socket)) {
            items.push(Item {
                kind,
                name,
                dest: format!("{}/{name}", self.unit_dir),
                dir: Some(self.unit_dir),
                mode: 0o644,
                sudo: unit_sudo,
            });
        }

        if let Some(conf) = self.sysusers {
            items.push(Item {
                kind: ItemKind::Sysusers,
                name: conf.file_name,
                dest: format!("{}/{}", conf.dir, conf.file_name),
                dir: Some(conf.dir),
                mode: 0o644,
                sudo: unit_sudo,
            });
        }

        items
    }

    /// Why an item has to be installed, or `None` if it is already in place.
    ///
    /// The mode is compared as well as the contents, since kick sets it. The
    /// owner is not, since kick leaves it to whoever installs the file, and a
    /// file which is chowned after it is installed would otherwise count as
    /// changed on every deployment.
    fn differs(
        &self,
        item: &Item<'_>,
        checksum: Option<&Checksum>,
        installed: &Installed,
    ) -> Option<Why> {
        match installed {
            Installed::Missing => Some(Why::New),
            Installed::File {
                checksum: installed,
                mode,
            } if checksum == Some(installed) => {
                if *mode != item.mode {
                    Some(Why::Mode(*mode))
                } else {
                    self.opts.force.then_some(Why::Forced)
                }
            }
            Installed::File { .. } | Installed::Other => Some(Why::Changed),
        }
    }

    /// Decide what to do about the state of the machine, where `checksums` are
    /// those of the files being deployed by their staged name.
    pub(super) fn decide(
        &self,
        checksums: &HashMap<String, Checksum>,
        state: &State,
    ) -> Result<Steps> {
        let systemctl = self.systemctl();

        let mut items = Vec::new();

        for (index, item) in self.items().into_iter().enumerate() {
            let installed = state
                .files
                .get(index)
                .with_context(|| anyhow!("Missing state of {}", item.dest))?;

            let why = self.differs(&item, checksums.get(item.name), installed);
            items.push((item, why));
        }

        let why = |kind: ItemKind| {
            items
                .iter()
                .find(|(item, _)| item.kind == kind)
                .and_then(|(_, why)| why.clone())
        };

        let changed = items
            .iter()
            .filter(|(_, why)| why.is_some())
            .map(|(item, _)| item)
            .collect::<Vec<_>>();

        let mut steps = Vec::new();

        // NB: The staged files arrive as a tar archive on stdin, and are
        // unpacked before anything else so that a failed transfer leaves the
        // running service alone.
        if let Sources::Staged(dir) = self.sources
            && !changed.is_empty()
        {
            let dir = SHELL.escape(dir);

            steps.push(Step::new(
                Action::Upload {
                    files: changed.len(),
                },
                [format!("mkdir -p {dir}"), format!("tar -x -f - -C {dir}")],
            ));
        }

        steps.extend(self.stop(&systemctl, why(ItemKind::Binary), why(ItemKind::Socket)));

        for (item, why) in &items {
            if let Some(why) = why {
                steps.push(self.install(item, why));
            }
        }

        // NB: The users have to exist before a unit which runs as them is
        // (re)started. A user can be missing although the file is in place,
        // such as on a machine where it was put there by hand.
        let missing = self
            .users()
            .iter()
            .zip(&state.users)
            .find(|(_, exists)| !**exists)
            .map(|(user, _)| Why::MissingUser(user.clone()));

        let users_missing = missing.is_some();

        if let Some(conf) = self.sysusers
            && let Some(why) = why(ItemKind::Sysusers).or(missing)
        {
            let dest = format!("{}/{}", conf.dir, conf.file_name);
            let sudo = self.unit_sudo();
            let line = format!("{sudo}systemd-sysusers {}", SHELL.escape(&dest));
            steps.push(Step::new(Action::Sysusers { dest, why }, [line]));
        }

        let units = changed
            .iter()
            .filter(|item| matches!(item.kind, ItemKind::Unit | ItemKind::Socket))
            .map(|item| item.reason())
            .collect::<Vec<_>>();

        if !units.is_empty() {
            let line = format!("{systemctl} daemon-reload");
            steps.push(Step::new(Action::Reload { changed: units }, [line]));
        }

        // NB: The configured commands are part of starting the service, so a
        // deployment which leaves the service alone skips them too, and so
        // does one where nothing changed. With nothing to compare there is no
        // way to tell, so they always run.
        let run = !self.opts.no_restart && (items.is_empty() || !changed.is_empty());

        if run {
            self.run(&mut steps, "post_install", &self.config.post_install);
        }

        steps.extend(self.enable(&systemctl));

        let reasons = changed.iter().map(|item| item.reason()).collect::<Vec<_>>();
        let started = self.start(&mut steps, &systemctl, reasons, state.active);

        // NB: Without a unit there is nothing to start, so the commands run
        // back to back once everything has been installed.
        let run = match self.unit {
            Some(..) => started.is_some(),
            None => run,
        };

        if run {
            self.run(&mut steps, "post_start", &self.config.post_start);
        }

        // NB: Only staged copies are removed, a local deployment installs from
        // the originals.
        if let Sources::Staged(..) = self.sources
            && !changed.is_empty()
        {
            let lines = changed.iter().map(|item| {
                let path = self.sources.display(item.name);
                format!("rm -f {}", SHELL.escape(&path))
            });

            steps.push(Step::new(Action::Cleanup, lines));
        }

        // NB: With nothing to compare, every deployment does everything.
        if !items.is_empty() {
            self.hints(&mut steps, state.active, users_missing);
        }

        let installed = changed.iter().map(|item| item.name.to_owned()).collect();
        let summary = self.summary(items.len(), changed.len(), started);

        Ok(Steps {
            steps,
            installed,
            summary,
            files: items
                .into_iter()
                .map(|(item, why)| (item.dest, why))
                .collect(),
        })
    }

    /// Stop the service ahead of installing anything, if it has to be.
    ///
    /// With a socket unit that is when the socket changed, since whatever is
    /// listening on an unchanged socket keeps working while the binary is
    /// replaced and the service is restarted once it is in place. Without one
    /// it is when the binary is replaced, and anything else which changed is
    /// picked up by restarting the service at the end.
    fn stop(&self, systemctl: &str, binary: Option<Why>, socket: Option<Why>) -> Option<Step> {
        let service = self.service()?;

        // NB: This fails for a unit which doesn't exist yet.
        let stop = |unit: &str| {
            format!(
                "{systemctl} stop {} 2>/dev/null || true",
                SHELL.escape(unit)
            )
        };

        let (changed, commands) = match self.socket {
            Some(unit) => {
                socket?;
                ("socket", vec![stop(service), stop(unit)])
            }
            None => {
                binary?;
                ("binary", vec![stop(service)])
            }
        };

        let service = service.to_owned();
        Some(Step::new(Action::Stop { service, changed }, commands))
    }

    fn install(&self, item: &Item<'_>, why: &Why) -> Step {
        let Item {
            name,
            dest,
            dir,
            mode,
            sudo,
            ..
        } = item;

        let source = self.sources.display(name);
        let paths = format!("{} {}", SHELL.escape(&source), SHELL.escape(dest));

        let commands = match dir {
            Some(dir) => vec![
                format!("{sudo}mkdir -p {}", SHELL.escape(dir)),
                format!("{sudo}install -m {mode:04o} {paths}"),
            ],
            None => vec![format!("{sudo}install -D -m {mode:04o} {paths}")],
        };

        let action = Action::Install {
            dest: dest.clone(),
            why: why.clone(),
        };

        Step::new(action, commands)
    }

    /// Run configured commands.
    ///
    /// They are command lines for the shell running the script, so they are
    /// used as written and the sudo prefix goes in front of them. That way the
    /// shell expands `~` and `$HOME` for the user being deployed as before sudo
    /// runs.
    fn run(&self, steps: &mut Vec<Step>, option: &'static str, commands: &[ConfigCommand]) {
        for c in commands {
            let sudo = if c.sudo { self.sudo } else { "" };
            let line = format!("{sudo}{}", c.to_shell(SHELL));

            let action = Action::Run {
                option,
                line: line.clone(),
            };

            steps.push(Step::new(action, [line]));
        }
    }

    fn enabled(&self) -> bool {
        self.config
            .systemd
            .as_ref()
            .and_then(|s| s.enable)
            .unwrap_or(true)
    }

    fn enable(&self, systemctl: &str) -> Option<Step> {
        let (name, _) = self.unit?;
        let enable = self.enabled();

        // NB: It is the socket which is enabled rather than the service, since
        // the service is started by connections to the socket.
        let (unit, verb) = match (self.socket, enable, self.opts.no_restart) {
            (Some(socket), true, false) => (socket, "enable --now"),
            (Some(socket), true, true) => (socket, "enable"),
            (Some(socket), false, false) => (socket, "start"),
            (None, true, _) => (name, "enable"),
            (Some(_), false, true) | (None, false, _) => return None,
        };

        let line = format!("{systemctl} {verb} {}", SHELL.escape(unit));
        let unit = unit.to_owned();
        Some(Step::new(Action::Enable { unit }, [line]))
    }

    /// Restart the service if anything changed, or start it if it should be
    /// running but isn't, and check that it stays up.
    fn start(
        &self,
        steps: &mut Vec<Step>,
        systemctl: &str,
        changed: Vec<String>,
        active: bool,
    ) -> Option<Started> {
        let name = self.service()?;
        let escaped = SHELL.escape(name);
        let service = name.to_owned();

        let started = if !changed.is_empty() {
            let line = format!("{systemctl} restart {escaped}");
            steps.push(Step::new(Action::Restart { service, changed }, [line]));
            Started::Restarted
        } else if self.starts_service() && !active {
            let line = format!("{systemctl} start {escaped}");
            steps.push(Step::new(Action::Start { service }, [line]));
            Started::Started
        } else {
            return None;
        };

        let action = Action::Check {
            service: name.to_owned(),
        };

        let commands = [
            String::from("sleep 1"),
            format!("{systemctl} is-active --quiet {escaped}"),
        ];

        let journalctl = self.systemd("journalctl");

        steps.push(Step {
            on_failure: Some(format!("{journalctl} -u {escaped} -n 20 --no-pager")),
            ..Step::new(action, commands)
        });

        Some(started)
    }

    /// Add hints to the steps which come after every file has been installed.
    fn hints(&self, steps: &mut [Step], active: bool, users_missing: bool) {
        let first = steps
            .iter()
            .rposition(|step| matches!(step.action, Action::Install { .. }))
            .map_or(0, |last| last.saturating_add(1));

        let stopped = steps
            .iter()
            .any(|step| matches!(step.action, Action::Stop { .. }));

        let hints = (first..steps.len())
            .map(|index| {
                let left = steps.get(index..).unwrap_or_default();
                self.hint(left, active, stopped, users_missing)
            })
            .collect::<Vec<_>>();

        for (step, hint) in steps.iter_mut().skip(first).zip(hints) {
            step.hint = hint;
        }
    }

    /// What to tell if the first of the steps which are `left` fails, where
    /// the service was running to begin with if `active` is set.
    fn hint(
        &self,
        left: &[Step],
        active: bool,
        stopped: bool,
        users_missing: bool,
    ) -> Option<String> {
        let failed = &left.first()?.action;
        let was_running = active && !stopped;

        // NB: Restarting can be refused, which leaves the old version running,
        // and a service which failed its check might be restarted by systemd.
        let running = match failed {
            Action::Check { .. } => Running::Maybe,
            Action::Restart { .. } if was_running => Running::Maybe,
            Action::Restart { .. } | Action::Start { .. } => Running::No,
            Action::Run {
                option: "post_start",
                ..
            } => Running::Yes,
            _ if was_running => Running::Yes,
            _ => Running::No,
        };

        // Whether the next deployment starts the service, which comes with
        // everything that follows from it.
        let starts = self.starts_service() && running == Running::No;
        let mut skipped = Vec::<String>::new();

        for step in left {
            let what = match &step.action {
                // A user which is missing is reason enough to run it.
                Action::Sysusers { .. } if !users_missing => String::from("run systemd-sysusers"),
                // NB: `systemctl enable` reloads systemd as well, and is part
                // of every deployment.
                Action::Reload { .. } if !self.enabled() => String::from("reload systemd"),
                Action::Run {
                    option: "post_start",
                    ..
                } if starts => continue,
                Action::Run { option, .. } => format!("run {option}"),
                // A service which was stopped along with its socket is started
                // by the socket, unless that is what failed.
                Action::Restart { service, .. }
                    if !starts && (self.socket.is_none() || !stopped || *failed == step.action) =>
                {
                    format!("restart {service}")
                }
                // Nothing but a restart checks a service with a socket.
                Action::Check { service } if self.socket.is_some() && *failed == step.action => {
                    format!("restart {service}")
                }
                _ => continue,
            };

            if !skipped.contains(&what) {
                skipped.push(what);
            }
        }

        let last = skipped.pop()?;

        let skipped = match &skipped[..] {
            [] => last,
            rest => format!("{} or {last}", rest.join(", ")),
        };

        let condition = match self.service() {
            Some(service) if self.starts_service() && running == Running::Maybe => {
                format!(" if {service} is running")
            }
            _ => String::new(),
        };

        let command = self.command;
        let no_restart = if self.opts.no_restart {
            " --no-restart"
        } else {
            ""
        };

        Some(format!(
            "the files are already installed, so the next `kick {command}` won't \
            {skipped}{condition}, but `kick {command} --force{no_restart}` does"
        ))
    }

    fn summary(&self, total: usize, changed: usize, started: Option<Started>) -> String {
        let files = plural(total);

        let mut summary = match (total, changed) {
            (0, _) => String::from("installed"),
            (_, 0) => format!("up to date, {total} {files} unchanged"),
            _ => format!("changed {changed} of {total} {files}"),
        };

        if let Some((name, _)) = self.unit {
            summary.push_str(&match started {
                Some(started) => format!(", {name} {started}"),
                None if self.opts.no_restart => {
                    format!(", {name} not restarted (--no-restart)")
                }
                None => format!(", {name} not restarted"),
            });
        }

        summary
    }
}

impl Steps {
    /// The command lines of every step, in order.
    pub(super) fn commands(&self) -> impl Iterator<Item = &str> {
        self.steps
            .iter()
            .flat_map(|step| step.commands.iter().map(String::as_str))
    }

    /// What differs in a few words, unless there are no files to compare.
    pub(super) fn compared(&self) -> Option<String> {
        let total = self.files.len();
        let files = plural(total);

        match self.installed.len() {
            _ if total == 0 => None,
            0 => Some(format!("{total} {files} unchanged")),
            changed => Some(format!("{changed} of {total} {files} to install")),
        }
    }

    /// The script which carries out the steps, reporting each command as it
    /// starts and ends behind the given marker.
    pub(super) fn script(&self, marker: &Marker) -> Result<String> {
        let mut script = String::from("set -eu\n");

        // NB: The marker is split up so that it isn't found in anything which
        // prints the script, such as `ps`.
        let (head, tail) = marker.split();
        writeln!(
            script,
            r#"kick_event() {{ printf '%s%s %s\n' '{head}' '{tail}' "$1"; }}"#
        )?;

        // NB: The shell exits on the command which fails, so this is the only
        // place left to report its exit code from.
        writeln!(script, r#"trap 'kick_event "exit $?"' EXIT"#)?;

        // NB: What a command prints on stderr would otherwise arrive on its
        // own, and couldn't be told from what other commands print.
        writeln!(script, "exec 2>&1")?;

        for (index, step) in self.steps.iter().enumerate() {
            let last = step.commands.len().checked_sub(1);

            for (n, line) in step.commands.iter().enumerate() {
                writeln!(script, "kick_event 'start {index} {n}'")?;

                match &step.on_failure {
                    Some(on_failure) if Some(n) == last => {
                        let next = step.commands.len();
                        writeln!(script, "if {line}; then :; else")?;
                        writeln!(script, "  kick_code=$?")?;
                        writeln!(script, "  kick_event \"end {index} {n} $kick_code\"")?;
                        writeln!(script, "  kick_event 'start {index} {next}'")?;
                        writeln!(script, "  kick_more=0")?;
                        writeln!(script, "  {on_failure} || kick_more=$?")?;
                        writeln!(script, "  kick_event \"end {index} {next} $kick_more\"")?;
                        writeln!(script, "  exit \"$kick_code\"")?;
                        writeln!(script, "fi")?;
                    }
                    _ => writeln!(script, "{line}")?,
                }

                writeln!(script, "kick_event 'end {index} {n} 0'")?;
            }
        }

        Ok(script)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::fmt::Write as _;
    use std::path::PathBuf;

    use crate::cli::deploy::Common;
    use crate::cli::deploy::events::Marker;
    use crate::cli::deploy::state::{Checksum, Installed, State};
    use crate::config::{CommandLine, ConfigCommand, Deploy, Systemd, SystemdScope};
    use crate::packaging::Mode;

    use super::{Action, Install, Sources, Steps, SysusersInstall};

    fn checksum(contents: &str) -> Checksum {
        Checksum::of(contents.as_bytes()).unwrap()
    }

    fn file(contents: &str, mode: u32) -> Installed {
        Installed::File {
            checksum: checksum(contents),
            mode,
        }
    }

    fn command(line: &str, sudo: bool) -> ConfigCommand {
        ConfigCommand {
            line: CommandLine::Line(line.to_owned()),
            sudo,
        }
    }

    /// The checksums of files which contain their own names.
    fn checksums(install: &Install<'_>) -> HashMap<String, Checksum> {
        install
            .items()
            .iter()
            .map(|item| (item.name.to_owned(), checksum(item.name)))
            .collect()
    }

    /// The state of a machine where everything is in place and running.
    fn up_to_date(install: &Install<'_>) -> State {
        State {
            files: install
                .items()
                .iter()
                .map(|item| file(item.name, item.mode))
                .collect(),
            active: true,
            users: vec![true; install.users().len()],
        }
    }

    fn decide(install: &Install<'_>, state: &State) -> Steps {
        install.decide(&checksums(install), state).unwrap()
    }

    fn first(install: &Install<'_>) -> Steps {
        decide(install, &State::nothing(install))
    }

    fn commands(steps: &Steps) -> Vec<&str> {
        steps.commands().collect()
    }

    /// What each step does and what comes out of it if every command succeeds,
    /// followed by the summary.
    fn report(steps: &Steps) -> String {
        let mut out = String::new();

        for step in &steps.steps {
            write!(out, "{}", step.action).unwrap();

            let line = step.action.line().map(str::to_owned);

            if let Some(result) = line.or_else(|| step.action.result()) {
                write!(out, ": {result}").unwrap();
            }

            out.push('\n');
        }

        writeln!(out, "{}", steps.summary).unwrap();
        out
    }

    /// A binary and a system unit over ssh.
    fn track<'a>(opts: &'a Common, config: &'a Deploy) -> Install<'a> {
        Install {
            command: "deploy",
            opts,
            config,
            sudo: "sudo -n ",
            scope: SystemdScope::System,
            binary: Some("track"),
            bin_dir: "/usr/local/bin",
            files: &[],
            unit_dir: "/etc/systemd/system",
            unit: Some(("track", "track.service")),
            socket: None,
            sysusers: None,
            sources: Sources::Staged(".kick-deploy"),
        }
    }

    /// Runs `f` with a binary, a file and a user unit installed locally, with
    /// a `post_install` command.
    fn kanban<T>(opts: &Common, f: impl FnOnce(&Install<'_>) -> T) -> T {
        let config = Deploy {
            post_install: vec![command("echo hook", false)],
            ..Deploy::default()
        };

        let files = [(
            String::from("kanban.toml"),
            String::from("etc/kanban.toml"),
            Mode::READ_WRITE,
        )];

        let uploads = ["kanban", "kanban.toml", "kanban.service"]
            .map(|name| (PathBuf::from("src").join(name), name.to_owned()));

        f(&Install {
            sudo: "",
            scope: SystemdScope::User,
            binary: Some("kanban"),
            bin_dir: "bin",
            files: &files,
            unit_dir: "units",
            unit: Some(("kanban", "kanban.service")),
            sources: Sources::Local(&uploads),
            ..track(opts, &config)
        })
    }

    /// The whole script for the most common deployment, a binary and a system
    /// unit over ssh.
    #[test]
    fn script() {
        let (opts, config) = (Common::default(), Deploy::default());
        let steps = first(&track(&opts, &config));
        let script = steps.script(&Marker::new(0xabcd)).unwrap();

        let expected = r#"trap 'kick_event "exit $?"' EXIT
exec 2>&1
kick_event 'start 0 0'
mkdir -p .kick-deploy
kick_event 'end 0 0 0'
kick_event 'start 0 1'
tar -x -f - -C .kick-deploy
kick_event 'end 0 1 0'
kick_event 'start 1 0'
sudo -n systemctl stop track 2>/dev/null || true
kick_event 'end 1 0 0'
kick_event 'start 2 0'
sudo -n mkdir -p /usr/local/bin
kick_event 'end 2 0 0'
kick_event 'start 2 1'
sudo -n install -m 0755 .kick-deploy/track /usr/local/bin/track
kick_event 'end 2 1 0'
kick_event 'start 3 0'
sudo -n mkdir -p /etc/systemd/system
kick_event 'end 3 0 0'
kick_event 'start 3 1'
sudo -n install -m 0644 .kick-deploy/track.service /etc/systemd/system/track.service
kick_event 'end 3 1 0'
kick_event 'start 4 0'
sudo -n systemctl daemon-reload
kick_event 'end 4 0 0'
kick_event 'start 5 0'
sudo -n systemctl enable track
kick_event 'end 5 0 0'
kick_event 'start 6 0'
sudo -n systemctl restart track
kick_event 'end 6 0 0'
kick_event 'start 7 0'
sleep 1
kick_event 'end 7 0 0'
kick_event 'start 7 1'
if sudo -n systemctl is-active --quiet track; then :; else
  kick_code=$?
  kick_event "end 7 1 $kick_code"
  kick_event 'start 7 2'
  kick_more=0
  sudo -n journalctl -u track -n 20 --no-pager || kick_more=$?
  kick_event "end 7 2 $kick_more"
  exit "$kick_code"
fi
kick_event 'end 7 1 0'
kick_event 'start 8 0'
rm -f .kick-deploy/track
kick_event 'end 8 0 0'
kick_event 'start 8 1'
rm -f .kick-deploy/track.service
kick_event 'end 8 1 0'
"#;

        let (preamble, rest) = script.split_once("trap ").unwrap();

        assert_eq!(
            preamble,
            "set -eu\nkick_event() { printf '%s%s %s\\n' 'kick-00000000000' '00000000000000000abcd' \"$1\"; }\n"
        );
        assert_eq!(format!("trap {rest}"), expected);
    }

    #[test]
    fn installs_everything_at_first() {
        kanban(&Common::default(), |install| {
            let steps = first(install);

            assert_eq!(
                report(&steps),
                "\
stopping kanban: binary changed
installing bin/kanban: new
installing etc/kanban.toml: new
installing units/kanban.service: new
reloading systemd: kanban.service changed
running post_install: echo hook
enabling kanban
restarting kanban: binary, etc/kanban.toml, kanban.service changed
checking that kanban is active: active
changed 3 of 3 files, kanban restarted
"
            );

            assert_eq!(
                commands(&steps),
                [
                    "systemctl --user stop kanban 2>/dev/null || true",
                    "mkdir -p bin",
                    "install -m 0755 src/kanban bin/kanban",
                    "install -D -m 0644 src/kanban.toml etc/kanban.toml",
                    "mkdir -p units",
                    "install -m 0644 src/kanban.service units/kanban.service",
                    "systemctl --user daemon-reload",
                    "echo hook",
                    "systemctl --user enable kanban",
                    "systemctl --user restart kanban",
                    "sleep 1",
                    "systemctl --user is-active --quiet kanban",
                ]
            );
        });
    }

    #[test]
    fn leaves_everything_alone_when_up_to_date() {
        kanban(&Common::default(), |install| {
            let steps = decide(install, &up_to_date(install));

            assert_eq!(
                report(&steps),
                "\
enabling kanban
up to date, 3 files unchanged, kanban not restarted
"
            );
            assert_eq!(commands(&steps), ["systemctl --user enable kanban"]);
            assert!(steps.installed.is_empty());
        });
    }

    /// The service is stopped before its binary is replaced.
    #[test]
    fn changed_binary() {
        kanban(&Common::default(), |install| {
            let mut state = up_to_date(install);
            state.files[0] = file("old", 0o755);
            let steps = decide(install, &state);

            assert_eq!(
                report(&steps),
                "\
stopping kanban: binary changed
installing bin/kanban: changed
running post_install: echo hook
enabling kanban
restarting kanban: binary changed
checking that kanban is active: active
changed 1 of 3 files, kanban restarted
"
            );
            assert_eq!(
                commands(&steps),
                [
                    "systemctl --user stop kanban 2>/dev/null || true",
                    "mkdir -p bin",
                    "install -m 0755 src/kanban bin/kanban",
                    "echo hook",
                    "systemctl --user enable kanban",
                    "systemctl --user restart kanban",
                    "sleep 1",
                    "systemctl --user is-active --quiet kanban",
                ]
            );
            assert_eq!(steps.installed, ["kanban"]);
        });
    }

    /// A changed unit reloads systemd and restarts the service, without
    /// stopping it up front.
    #[test]
    fn changed_unit() {
        kanban(&Common::default(), |install| {
            let mut state = up_to_date(install);
            state.files[2] = file("old", 0o644);
            let steps = decide(install, &state);

            assert_eq!(
                report(&steps),
                "\
installing units/kanban.service: changed
reloading systemd: kanban.service changed
running post_install: echo hook
enabling kanban
restarting kanban: kanban.service changed
checking that kanban is active: active
changed 1 of 3 files, kanban restarted
"
            );
            assert_eq!(
                commands(&steps),
                [
                    "mkdir -p units",
                    "install -m 0644 src/kanban.service units/kanban.service",
                    "systemctl --user daemon-reload",
                    "echo hook",
                    "systemctl --user enable kanban",
                    "systemctl --user restart kanban",
                    "sleep 1",
                    "systemctl --user is-active --quiet kanban",
                ]
            );
        });
    }

    /// A file restarts the service whether it is its contents, its mode or
    /// what kind of file it is which differs.
    #[test]
    fn changed_file() {
        for (installed, why) in [
            (Installed::Missing, "new"),
            (file("old", 0o644), "changed"),
            (file("old", 0o600), "changed"),
            (file("kanban.toml", 0o600), "mode was 600"),
            (file("kanban.toml", 0o4644), "mode was 4644"),
            (Installed::Other, "changed"),
        ] {
            kanban(&Common::default(), |install| {
                let mut state = up_to_date(install);
                state.files[1] = installed;
                let steps = decide(install, &state);

                assert_eq!(
                    report(&steps),
                    format!(
                        "\
installing etc/kanban.toml: {why}
running post_install: echo hook
enabling kanban
restarting kanban: etc/kanban.toml changed
checking that kanban is active: active
changed 1 of 3 files, kanban restarted
"
                    )
                );
                assert_eq!(steps.installed, ["kanban.toml"]);
            });
        }
    }

    /// A service which isn't running is started even if nothing changed, but
    /// the `post_install` commands don't run.
    #[test]
    fn starts_a_service_which_is_not_running() {
        kanban(&Common::default(), |install| {
            let state = State {
                active: false,
                ..up_to_date(install)
            };
            let steps = decide(install, &state);

            assert_eq!(
                report(&steps),
                "\
enabling kanban
starting kanban: was not running
checking that kanban is active: active
up to date, 3 files unchanged, kanban started
"
            );
            assert_eq!(
                commands(&steps),
                [
                    "systemctl --user enable kanban",
                    "systemctl --user start kanban",
                    "sleep 1",
                    "systemctl --user is-active --quiet kanban",
                ]
            );
        });
    }

    /// Forcing counts everything as changed, but says why it would have been
    /// installed anyway.
    #[test]
    fn force_installs_everything() {
        let opts = Common {
            force: true,
            ..Common::default()
        };

        kanban(&opts, |install| {
            let mut state = up_to_date(install);
            state.files[1] = file("old", 0o644);

            assert_eq!(
                report(&decide(install, &state)),
                "\
stopping kanban: binary changed
installing bin/kanban: forced
installing etc/kanban.toml: changed
installing units/kanban.service: forced
reloading systemd: kanban.service changed
running post_install: echo hook
enabling kanban
restarting kanban: binary, etc/kanban.toml, kanban.service changed
checking that kanban is active: active
changed 3 of 3 files, kanban restarted
"
            );
        });
    }

    #[test]
    fn missing_state_is_an_error() {
        let (opts, config) = (Common::default(), Deploy::default());
        let install = track(&opts, &config);
        let error = install
            .decide(&checksums(&install), &State::default())
            .unwrap_err();
        assert_eq!(error.to_string(), "Missing state of /usr/local/bin/track");

        // Without a checksum to compare with, a file counts as changed.
        let steps = install
            .decide(&HashMap::new(), &up_to_date(&install))
            .unwrap();
        assert_eq!(steps.installed, ["track", "track.service"]);
    }

    /// systemd-sysusers only runs when its file changed or a user it creates is
    /// missing, and before the service is restarted.
    #[test]
    fn sysusers_only_runs_when_needed() {
        let (opts, config) = (Common::default(), Deploy::default());
        let users = [String::from("track"), String::from("trackers")];

        let install = Install {
            sysusers: Some(SysusersInstall {
                dir: "/etc/sysusers.d",
                file_name: "track.conf",
                users: &users,
            }),
            ..track(&opts, &config)
        };

        let steps = first(&install);

        assert_eq!(
            report(&steps),
            "\
uploading 3 files
stopping track: binary changed
installing /usr/local/bin/track: new
installing /etc/systemd/system/track.service: new
installing /etc/sysusers.d/track.conf: new
running systemd-sysusers /etc/sysusers.d/track.conf: new
reloading systemd: track.service changed
enabling track
restarting track: binary, track.service, track.conf changed
checking that track is active: active
cleaning up the uploaded files
changed 3 of 3 files, track restarted
"
        );
        assert_eq!(
            commands(&steps)[7..12],
            [
                "sudo -n mkdir -p /etc/sysusers.d",
                "sudo -n install -m 0644 .kick-deploy/track.conf /etc/sysusers.d/track.conf",
                "sudo -n systemd-sysusers /etc/sysusers.d/track.conf",
                "sudo -n systemctl daemon-reload",
                "sudo -n systemctl enable track",
            ]
        );

        // Nothing changed and the users exist.
        let steps = decide(&install, &up_to_date(&install));
        assert_eq!(commands(&steps), ["sudo -n systemctl enable track"]);

        // A user is missing although the file is unchanged.
        let mut state = up_to_date(&install);
        state.users[1] = false;
        let steps = decide(&install, &state);

        assert_eq!(
            report(&steps),
            "\
running systemd-sysusers /etc/sysusers.d/track.conf: user trackers missing
enabling track
up to date, 3 files unchanged, track not restarted
"
        );
        assert_eq!(
            commands(&steps),
            [
                "sudo -n systemd-sysusers /etc/sysusers.d/track.conf",
                "sudo -n systemctl enable track",
            ]
        );

        // The file changed, which is reason enough.
        let mut state = up_to_date(&install);
        state.files[2] = file("old", 0o644);
        state.users[0] = false;
        let report = report(&decide(&install, &state));
        assert!(
            report.contains("running systemd-sysusers /etc/sysusers.d/track.conf: changed\n"),
            "{report}"
        );
    }

    /// The binary still needs sudo, but nothing belonging to a user unit does.
    #[test]
    fn user_unit_without_sudo() {
        let (opts, config) = (Common::default(), Deploy::default());
        let steps = first(&Install {
            scope: SystemdScope::User,
            unit_dir: "/home/me/.config/systemd/user",
            ..track(&opts, &config)
        });

        assert_eq!(
            commands(&steps)[2..],
            [
                "systemctl --user stop track 2>/dev/null || true",
                "sudo -n mkdir -p /usr/local/bin",
                "sudo -n install -m 0755 .kick-deploy/track /usr/local/bin/track",
                "mkdir -p /home/me/.config/systemd/user",
                "install -m 0644 .kick-deploy/track.service /home/me/.config/systemd/user/track.service",
                "systemctl --user daemon-reload",
                "systemctl --user enable track",
                "systemctl --user restart track",
                "sleep 1",
                "systemctl --user is-active --quiet track",
                "rm -f .kick-deploy/track",
                "rm -f .kick-deploy/track.service",
            ]
        );

        let journal = steps.steps.iter().find_map(|s| s.on_failure.as_deref());
        assert_eq!(journal, Some("journalctl --user -u track -n 20 --no-pager"));
    }

    /// The service and the socket are only stopped if the socket changed, and
    /// an unchanged deployment leaves the service alone since the socket starts
    /// it.
    #[test]
    fn socket() {
        let (opts, config) = (Common::default(), Deploy::default());

        let install = Install {
            socket: Some("track.socket"),
            ..track(&opts, &config)
        };

        let steps = first(&install);
        let report = report(&steps);
        assert!(
            report.contains("stopping track: socket changed\n"),
            "{report}"
        );

        let first = commands(&steps);
        assert_eq!(
            first[2..4],
            [
                "sudo -n systemctl stop track 2>/dev/null || true",
                "sudo -n systemctl stop track.socket 2>/dev/null || true",
            ]
        );
        assert_eq!(
            first[10..14],
            [
                "sudo -n systemctl daemon-reload",
                "sudo -n systemctl enable --now track.socket",
                "sudo -n systemctl restart track",
                "sleep 1",
            ]
        );

        // A changed binary only restarts the service once it is in place.
        let mut state = up_to_date(&install);
        state.files[0] = file("old", 0o755);
        assert_eq!(
            commands(&decide(&install, &state)),
            [
                "mkdir -p .kick-deploy",
                "tar -x -f - -C .kick-deploy",
                "sudo -n mkdir -p /usr/local/bin",
                "sudo -n install -m 0755 .kick-deploy/track /usr/local/bin/track",
                "sudo -n systemctl enable --now track.socket",
                "sudo -n systemctl restart track",
                "sleep 1",
                "sudo -n systemctl is-active --quiet track",
                "rm -f .kick-deploy/track",
            ]
        );

        let state = State {
            active: false,
            ..up_to_date(&install)
        };
        let steps = decide(&install, &state);
        assert_eq!(
            commands(&steps),
            ["sudo -n systemctl enable --now track.socket"]
        );
        assert_eq!(
            steps.summary,
            "up to date, 3 files unchanged, track not restarted"
        );
    }

    /// Without restarting, everything is installed and enabled but nothing is
    /// stopped or started, and no configured commands run.
    #[test]
    fn no_restart() {
        let opts = Common {
            no_restart: true,
            ..Common::default()
        };

        let config = Deploy {
            post_install: vec![command("echo installed", false)],
            post_start: vec![command("echo started", false)],
            ..Deploy::default()
        };

        for (socket, unit) in [(None, "track"), (Some("track.socket"), "track.socket")] {
            let steps = first(&Install {
                socket,
                ..track(&opts, &config)
            });

            let lines = commands(&steps);

            assert_eq!(
                lines
                    .iter()
                    .copied()
                    .filter(|l| l.contains("systemctl"))
                    .collect::<Vec<_>>(),
                [
                    "sudo -n systemctl daemon-reload",
                    &format!("sudo -n systemctl enable {unit}"),
                ]
            );
            assert!(!lines.iter().any(|l| l.contains("echo")), "{lines:?}");
            assert!(
                steps
                    .summary
                    .ends_with(", track not restarted (--no-restart)"),
                "{}",
                steps.summary
            );
        }
    }

    /// Without being enabled, the service is still started, through its socket
    /// if it has one.
    #[test]
    fn not_enabled() {
        let opts = Common::default();

        let config = Deploy {
            systemd: Some(Systemd {
                enable: Some(false),
                ..Systemd::default()
            }),
            ..Deploy::default()
        };

        let install = track(&opts, &config);
        assert!(commands(&decide(&install, &up_to_date(&install))).is_empty());

        let install = Install {
            socket: Some("track.socket"),
            ..install
        };
        assert_eq!(
            commands(&decide(&install, &up_to_date(&install))),
            ["sudo -n systemctl start track.socket"]
        );
    }

    fn configured() -> Deploy {
        Deploy {
            post_install: vec![
                command("systemd-sysusers", true),
                command("track --db ~/track.db install", false),
            ],
            post_start: vec![command("echo started", false)],
            ..Deploy::default()
        }
    }

    /// `post_install` runs once everything is installed, and `post_start` once
    /// the service has been started.
    #[test]
    fn configured_commands() {
        let (opts, config) = (Common::default(), configured());
        let install = track(&opts, &config);
        let steps = first(&install);

        assert_eq!(
            commands(&steps)[7..],
            [
                "sudo -n systemctl daemon-reload",
                "sudo -n systemd-sysusers",
                "track --db ~/track.db install",
                "sudo -n systemctl enable track",
                "sudo -n systemctl restart track",
                "sleep 1",
                "sudo -n systemctl is-active --quiet track",
                "echo started",
                "rm -f .kick-deploy/track",
                "rm -f .kick-deploy/track.service",
            ]
        );

        let report = report(&steps);
        assert!(
            report.contains(
                "\
running post_install: sudo -n systemd-sysusers
running post_install: track --db ~/track.db install
enabling track
restarting track: binary, track.service changed
checking that track is active: active
running post_start: echo started
"
            ),
            "{report}"
        );

        // Starting the service is enough for `post_start`.
        let state = State {
            active: false,
            ..up_to_date(&install)
        };
        assert_eq!(
            commands(&decide(&install, &state)),
            [
                "sudo -n systemctl enable track",
                "sudo -n systemctl start track",
                "sleep 1",
                "sudo -n systemctl is-active --quiet track",
                "echo started",
            ]
        );
    }

    /// Without a unit the commands run back to back if anything changed, or
    /// always if there is nothing to compare.
    #[test]
    fn configured_commands_without_a_unit() {
        let (opts, config) = (Common::default(), configured());
        let hooks = [
            "sudo -n systemd-sysusers",
            "track --db ~/track.db install",
            "echo started",
        ];

        let uploads = [(PathBuf::from("/src/track"), String::from("track"))];

        let install = Install {
            unit: None,
            sources: Sources::Local(&uploads),
            ..track(&opts, &config)
        };

        let steps = first(&install);
        assert_eq!(
            commands(&steps)[..2],
            [
                "sudo -n mkdir -p /usr/local/bin",
                "sudo -n install -m 0755 /src/track /usr/local/bin/track",
            ]
        );
        assert_eq!(commands(&steps)[2..], hooks);
        assert_eq!(steps.summary, "changed 1 of 1 file");

        let steps = decide(&install, &up_to_date(&install));
        assert!(commands(&steps).is_empty());
        assert_eq!(steps.summary, "up to date, 1 file unchanged");

        let install = Install {
            binary: None,
            sources: Sources::Staged(".kick-deploy"),
            ..install
        };

        let steps = first(&install);
        assert_eq!(commands(&steps), hooks);
        assert_eq!(steps.summary, "installed");
    }

    /// What the hint of each step says that the next deployment won't do.
    fn skipped(steps: &Steps) -> Vec<(String, Option<&str>)> {
        steps
            .steps
            .iter()
            .filter(|step| !matches!(step.action, Action::Upload { .. } | Action::Cleanup))
            .map(|step| {
                let hint = step.hint.as_deref().map(|hint| {
                    hint.strip_prefix(
                        "the files are already installed, so the next `kick deploy` won't ",
                    )
                    .and_then(|hint| hint.strip_suffix(", but `kick deploy --force` does"))
                    .unwrap()
                });

                (step.action.to_string(), hint)
            })
            .collect()
    }

    #[track_caller]
    fn assert_skipped(steps: &Steps, expected: &[(&str, Option<&str>)]) {
        let actual = skipped(steps);
        let actual = actual
            .iter()
            .map(|(action, hint)| (action.as_str(), *hint))
            .collect::<Vec<_>>();
        assert_eq!(actual, expected);

        for step in &steps.steps {
            if matches!(step.action, Action::Upload { .. } | Action::Cleanup) {
                assert_eq!(step.hint, None, "{}", step.action);
            }
        }
    }

    const SYSUSERS: &str = "running systemd-sysusers /etc/sysusers.d/track.conf";

    /// The service is stopped to replace its binary, so the next deployment
    /// starts it. It also enables the unit, which reloads systemd.
    #[test]
    fn hints_when_the_service_was_stopped() {
        let (opts, config) = (Common::default(), configured());
        let users = [String::from("track")];

        for scope in [SystemdScope::System, SystemdScope::User] {
            let install = Install {
                scope,
                sysusers: Some(SysusersInstall {
                    dir: "/etc/sysusers.d",
                    file_name: "track.conf",
                    users: &users,
                }),
                ..track(&opts, &config)
            };

            let installing = [
                ("stopping track", None),
                ("installing /usr/local/bin/track", None),
                ("installing /etc/systemd/system/track.service", None),
                ("installing /etc/sysusers.d/track.conf", None),
            ];

            let rest = [
                ("reloading systemd", Some("run post_install")),
                ("running post_install", Some("run post_install")),
                ("running post_install", Some("run post_install")),
                ("enabling track", None),
                ("restarting track", None),
                (
                    "checking that track is active",
                    Some("run post_start if track is running"),
                ),
                ("running post_start", Some("run post_start")),
            ];

            // The user is still missing, so it is created by the next one.
            let sysusers = [(SYSUSERS, Some("run post_install"))];
            assert_skipped(
                &first(&install),
                &[&installing[..], &sysusers, &rest].concat(),
            );

            let state = State {
                active: true,
                users: vec![true],
                ..State::nothing(&install)
            };
            let sysusers = [(SYSUSERS, Some("run systemd-sysusers or run post_install"))];
            assert_skipped(
                &decide(&install, &state),
                &[&installing[..], &sysusers, &rest].concat(),
            );
        }
    }

    /// A service which is left running while its unit is replaced keeps running
    /// the old version until it is restarted.
    #[test]
    fn hints_when_the_service_is_left_running() {
        let (opts, config) = (Common::default(), configured());
        let install = track(&opts, &config);
        let mut state = up_to_date(&install);
        state.files[1] = file("old", 0o644);

        let rest = Some("run post_install, restart track or run post_start");

        assert_skipped(
            &decide(&install, &state),
            &[
                ("installing /etc/systemd/system/track.service", None),
                ("reloading systemd", rest),
                ("running post_install", rest),
                ("running post_install", rest),
                ("enabling track", Some("restart track or run post_start")),
                (
                    "restarting track",
                    Some("restart track or run post_start if track is running"),
                ),
                (
                    "checking that track is active",
                    Some("run post_start if track is running"),
                ),
                ("running post_start", Some("run post_start")),
            ],
        );

        // It wasn't running, so the next deployment starts it.
        state.active = false;
        let steps = decide(&install, &state);
        assert_eq!(
            skipped(&steps)[4..6],
            [
                (String::from("enabling track"), None),
                (String::from("restarting track"), None),
            ]
        );
    }

    /// The next deployment never starts a service with a socket. Once stopped
    /// it is started by the socket, which the next deployment does start.
    #[test]
    fn hints_with_a_socket() {
        let (opts, config) = (Common::default(), configured());

        let install = Install {
            socket: Some("track.socket"),
            ..track(&opts, &config)
        };

        let mut state = up_to_date(&install);
        state.files[0] = file("old", 0o755);

        let rest = Some("run post_install, restart track or run post_start");
        let restart = Some("restart track or run post_start");

        let started = [
            ("restarting track", restart),
            ("checking that track is active", restart),
            ("running post_start", Some("run post_start")),
        ];

        assert_skipped(
            &decide(&install, &state),
            &[
                &[
                    ("installing /usr/local/bin/track", None),
                    ("running post_install", rest),
                    ("running post_install", rest),
                    ("enabling track.socket", restart),
                ][..],
                &started,
            ]
            .concat(),
        );

        let rest = Some("run post_install or run post_start");

        assert_skipped(
            &first(&install),
            &[
                &[
                    ("stopping track", None),
                    ("installing /usr/local/bin/track", None),
                    ("installing /etc/systemd/system/track.service", None),
                    ("installing /etc/systemd/system/track.socket", None),
                    ("reloading systemd", rest),
                    ("running post_install", rest),
                    ("running post_install", rest),
                    ("enabling track.socket", Some("run post_start")),
                ][..],
                &started,
            ]
            .concat(),
        );
    }

    /// Nothing else reloads systemd if the unit isn't enabled.
    #[test]
    fn hints_when_not_enabled() {
        let config = Deploy {
            systemd: Some(Systemd {
                enable: Some(false),
                ..Systemd::default()
            }),
            ..Deploy::default()
        };

        let opts = Common::default();
        let steps = first(&track(&opts, &config));
        assert_eq!(
            skipped(&steps)[3],
            (String::from("reloading systemd"), Some("reload systemd"))
        );

        // What is suggested doesn't restart the service either.
        let opts = Common {
            no_restart: true,
            ..Common::default()
        };
        let steps = first(&Install {
            command: "install",
            ..track(&opts, &config)
        });
        assert_eq!(
            steps
                .steps
                .iter()
                .filter_map(|s| s.hint.as_deref())
                .collect::<Vec<_>>(),
            [
                "the files are already installed, so the next `kick install` won't reload systemd, but `kick install --force --no-restart` does"
            ]
        );
    }

    /// Nothing changed, so whatever fails is done again, except for what comes
    /// after the service has been started.
    #[test]
    fn hints_when_up_to_date() {
        let (opts, config) = (Common::default(), configured());
        let install = track(&opts, &config);
        let state = State {
            active: false,
            ..up_to_date(&install)
        };

        assert_skipped(
            &decide(&install, &state),
            &[
                ("enabling track", None),
                ("starting track", None),
                (
                    "checking that track is active",
                    Some("run post_start if track is running"),
                ),
                ("running post_start", Some("run post_start")),
            ],
        );
    }

    #[test]
    fn hints_without_a_unit() {
        let (opts, config) = (Common::default(), configured());

        let install = Install {
            unit: None,
            ..track(&opts, &config)
        };

        let both = Some("run post_install or run post_start");

        assert_skipped(
            &first(&install),
            &[
                ("installing /usr/local/bin/track", None),
                ("running post_install", both),
                ("running post_install", both),
                ("running post_start", Some("run post_start")),
            ],
        );

        // With nothing to compare, the commands always run.
        let install = Install {
            binary: None,
            ..install
        };

        assert_skipped(
            &first(&install),
            &[
                ("running post_install", None),
                ("running post_install", None),
                ("running post_start", None),
            ],
        );
    }

    /// Paths and list-form commands are quoted so that the shell reads them
    /// literally, whatever quotes, `!`, `$` or whitespace they contain.
    #[test]
    fn awkward_paths_and_arguments() {
        let awkward = "it's \"a\" $HOME `x` \\ done!";
        let quoted = r#"it'\''s "a" $HOME `x` \ done!"#;

        let opts = Common::default();

        let config = Deploy {
            post_install: vec![ConfigCommand {
                line: CommandLine::Args(
                    ["printf", awkward, "tab\there", "new\nline", ""]
                        .map(String::from)
                        .to_vec(),
                ),
                sudo: false,
            }],
            ..Deploy::default()
        };

        let files = [(
            String::from("awkward.conf"),
            format!("/etc/{awkward}/dest!.conf"),
            "600".parse::<Mode>().unwrap(),
        )];

        let uploads = [(
            PathBuf::from(format!("/src/{awkward}.conf")),
            String::from("awkward.conf"),
        )];

        let steps = first(&Install {
            binary: None,
            files: &files,
            unit: None,
            sources: Sources::Local(&uploads),
            ..track(&opts, &config)
        });

        assert_eq!(
            commands(&steps),
            [
                format!(
                    "sudo -n install -D -m 0600 '/src/{quoted}.conf' '/etc/{quoted}/dest!.conf'"
                ),
                format!("printf '{quoted}' 'tab\there' 'new\nline' ''"),
            ]
        );

        assert!(
            report(&steps).starts_with(&format!("installing /etc/{awkward}/dest!.conf: new\n"))
        );
    }
}
