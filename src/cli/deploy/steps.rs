//! Deciding what a deployment changes on a machine.
//!
//! [`Install::decide`] compares what is being deployed with the [`State`] of
//! the machine, and settles on the [`Steps`] which bring it up to date. The
//! script which carries them out is a flat list of commands, so there is nothing
//! left for it to decide.

use std::collections::HashMap;
use std::fmt::{self, Write as _};
use std::path::PathBuf;

use crate::error::{Context, Error, Message, Result};
use sha2::{Digest, Sha256};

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
    /// The selected profile, if any.
    pub(super) profile: Option<&'a str>,
    pub(super) opts: &'a Common,
    pub(super) config: &'a Deploy,
    /// The prefix of privileged commands.
    pub(super) sudo: &'a str,
    pub(super) scope: SystemdScope,
    /// The binaries being installed, none if they are installed by
    /// `commands`.
    pub(super) binaries: &'a [&'a str],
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
    /// The last deployment installed files, but didn't get to the end.
    Unfinished,
}

impl fmt::Display for Why {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Why::New => write!(f, "new"),
            Why::Changed => write!(f, "changed"),
            Why::Mode(mode) => write!(f, "mode was {mode:o}"),
            Why::Forced => write!(f, "forced"),
            Why::MissingUser(user) => write!(f, "user {user} missing"),
            Why::Unfinished => write!(f, "didn't finish last time"),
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
    /// Leave the marker which says that the deployment hasn't finished.
    Begin,
    /// Reload systemd since the given units changed, or the last deployment
    /// didn't finish if there are none.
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
    /// Restart the service for the same reasons as [`Action::Reload`].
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
    /// Remove the marker left by [`Action::Begin`].
    Finish,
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
                Some(match &changed[..] {
                    [] => Why::Unfinished.to_string(),
                    changed => format!("{} changed", changed.join(", ")),
                })
            }
            Action::Start { .. } => Some(String::from("was not running")),
            Action::Check { .. } => Some(String::from("active")),
            Action::Upload { .. }
            | Action::Run { .. }
            | Action::Enable { .. }
            | Action::Begin
            | Action::Finish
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
            Action::Begin => write!(f, "leaving a marker until everything is done"),
            Action::Finish => write!(f, "removing the marker"),
            Action::Cleanup => write!(f, "cleaning up the uploaded files"),
        }
    }
}

/// Join words as in `a, b and c`.
fn join(words: &[String], last: &str) -> String {
    match words {
        [] => String::new(),
        [word] => word.clone(),
        [rest @ .., word] => format!("{} {last} {word}", rest.join(", ")),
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
    /// What to tell if the step fails about the state the machine is left in,
    /// and about what the next deployment does.
    pub(super) hint: Option<String>,
    /// What to tell instead if the connection is lost, in which case the script
    /// might have got further than the last step it reported.
    pub(super) lost: Option<String>,
}

impl Step {
    fn new(action: Action, commands: impl IntoIterator<Item = String>) -> Self {
        Self {
            action,
            commands: commands.into_iter().collect(),
            on_failure: None,
            hint: None,
            lost: None,
        }
    }
}

/// Everything done on the machine being deployed to.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Steps {
    pub(super) steps: Vec<Step>,
    /// Every file, and why it is installed unless it is left alone.
    pub(super) files: Vec<(String, Option<Why>)>,
    /// The staged names of the files which are installed.
    pub(super) installed: Vec<String>,
    /// Whether the last deployment didn't finish.
    pub(super) unfinished: bool,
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

    /// The marker which is on the machine for as long as a deployment hasn't
    /// finished, as a directory and a file name, or `None` if there is nothing
    /// it would be needed for.
    ///
    /// The directory is written for the shell to expand, since only the machine
    /// knows where the state of the user is. The name is safe to use in double
    /// quotes.
    ///
    /// What is being deployed is told apart by the profile and the path of its
    /// unit, or else of the first thing installed. Neither depends on where it
    /// is deployed from, nor on which other files come with it.
    pub(super) fn marker(&self) -> Option<(String, String)> {
        let follows = self.unit.is_some()
            || !self.config.post_install.is_empty()
            || !self.config.post_start.is_empty();

        if !follows {
            return None;
        }

        let items = self.items();
        let unit = items.iter().find(|item| item.kind == ItemKind::Unit);
        let item = unit.or(items.first())?;

        let mut hasher = Sha256::new();
        hasher.update(self.profile.unwrap_or_default());
        hasher.update([0]);
        hasher.update(&item.dest);

        let name = item
            .name
            .chars()
            .take(64)
            .map(|c| match c {
                'a'..='z' | 'A'..='Z' | '0'..='9' | '.' | '-' | '_' => c,
                _ => '_',
            })
            .collect::<String>();

        let hash = hasher
            .finalize()
            .iter()
            .take(8)
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>();

        Some((
            format!(
                "${{XDG_STATE_HOME:-$HOME/.local/state}}/kick/{}",
                self.command
            ),
            format!("{name}-{hash}"),
        ))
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

        for &name in self.binaries {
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

        // NB: What is left to do is part of starting the service, so a
        // deployment which leaves the service alone also leaves it to the next
        // one.
        let unfinished = state.unfinished && !self.opts.no_restart;

        let mut items = Vec::new();

        for (index, item) in self.items().into_iter().enumerate() {
            let installed =
                state
                    .files
                    .get(index)
                    .with_context(|| Message::DeployMissingItemState {
                        dest: item.dest.clone(),
                    })?;

            let why = self.differs(&item, checksums.get(item.name), installed);
            items.push((item, why));
        }

        // NB: There can be several binaries, any one of which changing is
        // reason enough.
        let why = |kind: ItemKind| {
            items
                .iter()
                .filter(|(item, _)| item.kind == kind)
                .find_map(|(_, why)| why.clone())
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

        let begin = steps.len();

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
            && let Some(why) = why(ItemKind::Sysusers)
                .or(missing)
                .or(unfinished.then_some(Why::Unfinished))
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

        if !units.is_empty() || (unfinished && self.unit.is_some()) {
            let line = format!("{systemctl} daemon-reload");
            steps.push(Step::new(Action::Reload { changed: units }, [line]));
        }

        // NB: The configured commands are part of starting the service, so a
        // deployment which leaves the service alone skips them too, and so
        // does one where nothing changed since the last one which finished. With
        // nothing to compare there is no way to tell, so they always run.
        let run = !self.opts.no_restart && (items.is_empty() || !changed.is_empty() || unfinished);

        if run {
            self.run(&mut steps, "post_install", &self.config.post_install);
        }

        steps.extend(self.enable(&systemctl));

        let mut reasons = Vec::new();

        for reason in changed.iter().map(|item| item.reason()) {
            if !reasons.contains(&reason) {
                reasons.push(reason);
            }
        }

        let started = self.start(&mut steps, &systemctl, reasons, unfinished, state.active);

        // NB: Without a unit there is nothing to start, so the commands run
        // back to back once everything has been installed.
        let run = match self.unit {
            Some(..) => started.is_some(),
            None => run,
        };

        if run {
            self.run(&mut steps, "post_start", &self.config.post_start);
        }

        let marked = self.mark(&mut steps, begin, state.unfinished);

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
            self.hints(&mut steps, marked, users_missing);
            self.stopped(&mut steps);
        }

        let installed = changed.iter().map(|item| item.name.to_owned()).collect();
        let summary = self.summary(items.len(), changed.len(), unfinished, started);

        Ok(Steps {
            steps,
            installed,
            unfinished: state.unfinished,
            summary,
            files: items
                .into_iter()
                .map(|(item, why)| (item.dest, why))
                .collect(),
        })
    }

    /// Have the marker on the machine from the step at `begin`, which is ahead
    /// of everything which changes what is deployed, until everything which the
    /// next deployment would otherwise skip has succeeded.
    ///
    /// Not being able to leave it fails the deployment while there is still
    /// nothing to make up for.
    ///
    /// Returns whether the marker is there if a step in between fails.
    fn mark(&self, steps: &mut Vec<Step>, begin: usize, unfinished: bool) -> bool {
        let Some((dir, name)) = self.marker() else {
            return false;
        };

        // NB: It would have the next deployment do what this one was told not
        // to, and one which is there is about more than this one does.
        if self.opts.no_restart {
            return unfinished;
        }

        let forgotten = steps
            .iter()
            .any(|step| matches!(step.action, Action::Run { .. } | Action::Restart { .. }));

        if !unfinished && !forgotten {
            return false;
        }

        if !unfinished {
            let commands = [
                format!("mkdir -p \"{dir}\""),
                format!("touch \"{dir}/{name}\""),
            ];
            steps.insert(begin, Step::new(Action::Begin, commands));
        }

        let line = format!("rm -f \"{dir}/{name}\"");
        steps.push(Step::new(Action::Finish, [line]));
        true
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

    /// Restart the service if anything changed or the last deployment didn't
    /// finish, or start it if it should be running but isn't, and check that it
    /// stays up.
    fn start(
        &self,
        steps: &mut Vec<Step>,
        systemctl: &str,
        changed: Vec<String>,
        unfinished: bool,
        active: bool,
    ) -> Option<Started> {
        let name = self.service()?;
        let escaped = SHELL.escape(name);
        let service = name.to_owned();

        let started = if !changed.is_empty() || unfinished {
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

    /// Add hints to the steps which come after every file has been installed,
    /// where the marker is on the machine if `marked` is set.
    fn hints(&self, steps: &mut [Step], marked: bool, users_missing: bool) {
        let first = steps
            .iter()
            .rposition(|step| matches!(step.action, Action::Install { .. } | Action::Begin))
            .map_or(0, |last| last.saturating_add(1));

        let hints = (first..steps.len())
            .map(|index| match marked {
                true => Some(self.resumed()),
                false => self.skipped(steps.get(index..)?, users_missing),
            })
            .collect::<Vec<_>>();

        for (step, hint) in steps.iter_mut().skip(first).zip(hints) {
            if !matches!(step.action, Action::Cleanup) {
                step.hint = hint;
            }
        }
    }

    /// Say that the service is down if a step fails after it has been stopped
    /// and before it has been started again.
    ///
    /// The marker is always there by then, since stopping the service comes with
    /// restarting it.
    fn stopped(&self, steps: &mut [Step]) {
        let Some(service) = self.service() else {
            return;
        };

        if !steps
            .iter()
            .any(|s| matches!(s.action, Action::Stop { .. }))
        {
            return;
        }

        let resumed = self.resumed();
        let mut socket = self.socket;
        let mut stopped = false;

        for step in steps {
            // NB: Nothing is stopped until everything has arrived.
            if let Action::Upload { .. } = step.action {
                continue;
            }

            let (units, are) = match socket {
                Some(socket) => (format!("{service} and {socket}"), "are"),
                None => (service.to_owned(), "is"),
            };

            if stopped {
                step.hint = Some(format!("{units} {are} stopped; {resumed}"));
            }

            step.lost = Some(format!("{units} might be stopped; {resumed}"));

            match step.action {
                Action::Stop { .. } => stopped = true,
                // NB: This is what starts the socket.
                Action::Enable { .. } => socket = None,
                Action::Restart { .. } => return,
                _ => {}
            }
        }
    }

    /// What the next deployment does since it finds the marker.
    fn resumed(&self) -> String {
        let mut does = Vec::new();

        if self.sysusers.is_some() {
            does.push(String::from("runs systemd-sysusers"));
        }

        if self.unit.is_some() {
            does.push(String::from("reloads systemd"));
        }

        if !self.config.post_install.is_empty() {
            does.push(String::from("runs post_install"));
        }

        if let Some((service, _)) = self.unit {
            does.push(format!("restarts {service}"));
        }

        if !self.config.post_start.is_empty() {
            does.push(String::from("runs post_start"));
        }

        format!(
            "the next `kick {}` {}, even if no file has changed",
            self.command,
            join(&does, "and")
        )
    }

    /// What the next deployment won't do if the first of the steps which are
    /// `left` fails without leaving a marker.
    ///
    /// Only `--no-restart` leaves no marker for anything which matters, so this
    /// has nothing to do with starting the service.
    fn skipped(&self, left: &[Step], users_missing: bool) -> Option<String> {
        let skipped = left
            .iter()
            .filter_map(|step| match step.action {
                // A user which is missing is reason enough to run it.
                Action::Sysusers { .. } if !users_missing => {
                    Some(String::from("run systemd-sysusers"))
                }
                // NB: `systemctl enable` reloads systemd as well, and is part
                // of every deployment.
                Action::Reload { .. } if !self.enabled() => Some(String::from("reload systemd")),
                _ => None,
            })
            .collect::<Vec<_>>();

        if skipped.is_empty() {
            return None;
        }

        let command = self.command;

        Some(format!(
            "the files are already installed, so the next `kick {command}` won't {}, \
            but `kick {command} --force --no-restart` does",
            join(&skipped, "or")
        ))
    }

    fn summary(
        &self,
        total: usize,
        changed: usize,
        unfinished: bool,
        started: Option<Started>,
    ) -> String {
        let files = plural(total);

        let mut summary = match (total, changed) {
            (0, _) => String::from("installed"),
            (_, 0) if unfinished => {
                format!("finished what was left, {total} {files} unchanged")
            }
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

        let mut compared = match self.installed.len() {
            _ if total == 0 => return None,
            0 => format!("{total} {files} unchanged"),
            changed => format!("{changed} of {total} {files} to install"),
        };

        if self.unfinished {
            compared.push_str(&format!(", {}", Why::Unfinished));
        }

        Some(compared)
    }

    /// The script which carries out the steps, reporting each command as it
    /// starts and ends behind the given marker.
    pub(super) fn script(&self, marker: &Marker) -> Result<String> {
        let mut script = String::from("set -eu\n");
        self.write_script(&mut script, marker)
            .map_err(|fmt::Error| Error::new(Message::DeployWritingScript))?;
        Ok(script)
    }

    fn write_script(&self, script: &mut String, marker: &Marker) -> fmt::Result {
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

                // NB: `set -e` ignores a command which fails on the left of
                // `&&`, so the exit code of the whole line is checked too. It
                // isn't done by wrapping the line in an `if`, since that would
                // turn `set -e` off for all of it.
                if let Action::Run { .. } = step.action {
                    writeln!(script, "kick_code=$?")?;
                    writeln!(script, "[ \"$kick_code\" -eq 0 ] || exit \"$kick_code\"")?;
                }

                writeln!(script, "kick_event 'end {index} {n} 0'")?;
            }
        }

        Ok(())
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

    use super::{Action, Install, Sources, Step, Steps, SysusersInstall};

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
            unfinished: false,
        }
    }

    fn decide(install: &Install<'_>, state: &State) -> Steps {
        install.decide(&checksums(install), state).unwrap()
    }

    fn first(install: &Install<'_>) -> Steps {
        decide(install, &State::nothing(install))
    }

    /// The directory of the marker of a deployment.
    const STATE: &str = "${XDG_STATE_HOME:-$HOME/.local/state}/kick/deploy";

    fn is_marker(step: &Step) -> bool {
        matches!(step.action, Action::Begin | Action::Finish)
    }

    /// The commands of every step other than the ones for the marker.
    fn commands(steps: &Steps) -> Vec<&str> {
        steps
            .steps
            .iter()
            .filter(|step| !is_marker(step))
            .flat_map(|step| step.commands.iter().map(String::as_str))
            .collect()
    }

    /// What each step does, including the ones for the marker.
    fn actions(steps: &Steps) -> Vec<String> {
        steps.steps.iter().map(|s| s.action.to_string()).collect()
    }

    /// What each step other than the ones for the marker does and what comes
    /// out of it if every command succeeds, followed by the summary.
    fn report(steps: &Steps) -> String {
        let mut out = String::new();

        for step in steps.steps.iter().filter(|step| !is_marker(step)) {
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
            profile: None,
            opts,
            config,
            sudo: "sudo -n ",
            scope: SystemdScope::System,
            binaries: &["track"],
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
            binaries: &["kanban"],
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
mkdir -p "${XDG_STATE_HOME:-$HOME/.local/state}/kick/deploy"
kick_event 'end 1 0 0'
kick_event 'start 1 1'
touch "${XDG_STATE_HOME:-$HOME/.local/state}/kick/deploy/track.service-71020625c7be6c88"
kick_event 'end 1 1 0'
kick_event 'start 2 0'
sudo -n systemctl stop track 2>/dev/null || true
kick_event 'end 2 0 0'
kick_event 'start 3 0'
sudo -n mkdir -p /usr/local/bin
kick_event 'end 3 0 0'
kick_event 'start 3 1'
sudo -n install -m 0755 .kick-deploy/track /usr/local/bin/track
kick_event 'end 3 1 0'
kick_event 'start 4 0'
sudo -n mkdir -p /etc/systemd/system
kick_event 'end 4 0 0'
kick_event 'start 4 1'
sudo -n install -m 0644 .kick-deploy/track.service /etc/systemd/system/track.service
kick_event 'end 4 1 0'
kick_event 'start 5 0'
sudo -n systemctl daemon-reload
kick_event 'end 5 0 0'
kick_event 'start 6 0'
sudo -n systemctl enable track
kick_event 'end 6 0 0'
kick_event 'start 7 0'
sudo -n systemctl restart track
kick_event 'end 7 0 0'
kick_event 'start 8 0'
sleep 1
kick_event 'end 8 0 0'
kick_event 'start 8 1'
if sudo -n systemctl is-active --quiet track; then :; else
  kick_code=$?
  kick_event "end 8 1 $kick_code"
  kick_event 'start 8 2'
  kick_more=0
  sudo -n journalctl -u track -n 20 --no-pager || kick_more=$?
  kick_event "end 8 2 $kick_more"
  exit "$kick_code"
fi
kick_event 'end 8 1 0'
kick_event 'start 9 0'
rm -f "${XDG_STATE_HOME:-$HOME/.local/state}/kick/deploy/track.service-71020625c7be6c88"
kick_event 'end 9 0 0'
kick_event 'start 10 0'
rm -f .kick-deploy/track
kick_event 'end 10 0 0'
kick_event 'start 10 1'
rm -f .kick-deploy/track.service
kick_event 'end 10 1 0'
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

    /// Several binaries are each installed and compared on their own.
    #[test]
    fn several_binaries() {
        let (opts, config) = (Common::default(), Deploy::default());

        let uploads =
            ["app", "tool"].map(|name| (PathBuf::from("src").join(name), name.to_owned()));

        let install = Install {
            command: "install",
            sudo: "",
            scope: SystemdScope::User,
            binaries: &["app", "tool"],
            bin_dir: "bin",
            unit: None,
            sources: Sources::Local(&uploads),
            ..track(&opts, &config)
        };

        let steps = first(&install);

        assert_eq!(
            report(&steps),
            "\
installing bin/app: new
installing bin/tool: new
changed 2 of 2 files
"
        );
        assert_eq!(
            commands(&steps),
            [
                "mkdir -p bin",
                "install -m 0755 src/app bin/app",
                "mkdir -p bin",
                "install -m 0755 src/tool bin/tool",
            ]
        );

        let mut state = up_to_date(&install);
        state.files[1] = file("old", 0o755);
        let steps = decide(&install, &state);

        assert_eq!(
            report(&steps),
            "\
installing bin/tool: changed
changed 1 of 2 files
"
        );
        assert_eq!(steps.installed, ["tool"]);

        // NB: A unit runs one binary, but the service is stopped for whichever
        // binary changed, and says so once.
        let install = Install {
            unit: Some(("app", "app.service")),
            ..install
        };

        let mut state = up_to_date(&install);
        state.files[1] = file("old", 0o755);
        let steps = decide(&install, &state);
        assert!(report(&steps).starts_with("stopping app: binary changed\n"));

        state.files[0] = file("old", 0o755);
        let steps = decide(&install, &state);
        assert!(
            report(&steps).contains("restarting app: binary changed\n"),
            "{}",
            report(&steps)
        );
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
            binaries: &[],
            sources: Sources::Staged(".kick-deploy"),
            ..install
        };

        let steps = first(&install);
        assert_eq!(commands(&steps), hooks);
        assert_eq!(steps.summary, "installed");
    }

    /// The marker is there from before anything is changed until everything
    /// which depends on it has succeeded.
    #[test]
    fn marker_surrounds_what_it_stands_for() {
        let (opts, config) = (Common::default(), configured());
        let install = track(&opts, &config);

        let steps = first(&install);
        assert_eq!(
            actions(&steps),
            [
                "uploading 2 files",
                "leaving a marker until everything is done",
                "stopping track",
                "installing /usr/local/bin/track",
                "installing /etc/systemd/system/track.service",
                "reloading systemd",
                "running post_install",
                "running post_install",
                "enabling track",
                "restarting track",
                "checking that track is active",
                "running post_start",
                "removing the marker",
                "cleaning up the uploaded files",
            ]
        );
        assert!(!steps.unfinished);

        let marker = format!("{STATE}/track.service-71020625c7be6c88");
        assert_eq!(
            steps.steps[1].commands,
            [
                format!("mkdir -p \"{STATE}\""),
                format!("touch \"{marker}\"")
            ]
        );
        assert_eq!(steps.steps[12].commands, [format!("rm -f \"{marker}\"")]);

        // Failing to leave it changes nothing, so there is nothing to tell.
        assert_eq!(steps.steps[1].hint, None);
    }

    /// Nothing is written to the machine if the next deployment makes up for
    /// any failure without it.
    #[test]
    fn marker_is_only_left_when_needed() {
        let marks = |steps: &Steps| steps.steps.iter().any(is_marker);

        let (opts, hooks, none) = (Common::default(), configured(), Deploy::default());
        let install = track(&opts, &hooks);
        let inactive = State {
            active: false,
            ..up_to_date(&install)
        };

        assert!(!marks(&decide(&install, &up_to_date(&install))));

        // Starting the service comes with `post_start`, which wouldn't run
        // again once it is running.
        assert!(marks(&decide(&install, &inactive)));
        assert!(!marks(&decide(&track(&opts, &none), &inactive)));

        // Only a binary.
        let install = Install {
            unit: None,
            ..track(&opts, &none)
        };
        assert_eq!(install.marker(), None);
        assert!(!marks(&first(&install)));

        // With nothing to compare, the commands always run.
        let install = Install {
            unit: None,
            binaries: &[],
            ..track(&opts, &hooks)
        };
        assert_eq!(install.marker(), None);
        assert!(!marks(&first(&install)));
    }

    /// The marker is told apart by what is deployed and how, but not by what
    /// is deployed along with it.
    #[test]
    fn marker_for_each_deployment() {
        let (opts, config) = (Common::default(), configured());
        let install = track(&opts, &config);
        let marker = install.marker().unwrap();

        let files = [(
            String::from("a \"$b\".conf"),
            String::from("/etc/a.conf"),
            Mode::READ_WRITE,
        )];

        let same = Install {
            files: &files,
            bin_dir: "/opt/bin",
            ..install
        };
        assert_eq!(same.marker().unwrap(), marker);

        let others = [
            Install {
                command: "install",
                ..install
            },
            Install {
                profile: Some("staging"),
                ..install
            },
            Install {
                unit: Some(("other", "other.service")),
                ..install
            },
            Install {
                unit_dir: "/home/me/.config/systemd/user",
                ..install
            },
            Install {
                unit: None,
                ..install
            },
            Install {
                unit: None,
                bin_dir: "/opt/bin",
                ..install
            },
            Install {
                unit: None,
                binaries: &[],
                files: &files,
                ..install
            },
        ];

        let mut markers = others
            .iter()
            .map(|install| install.marker().unwrap())
            .chain([marker])
            .collect::<Vec<_>>();

        // The name is used in double quotes.
        assert!(markers[6].1.starts_with("a___b_.conf-"), "{markers:?}");

        markers.sort();
        markers.dedup();
        assert_eq!(markers.len(), 8, "{markers:?}");
    }

    /// Everything which comes after installing the files is done again, but
    /// the files are left alone.
    #[test]
    fn finishes_the_last_deployment() {
        let (opts, config) = (Common::default(), configured());
        let users = [String::from("track")];

        let install = Install {
            sysusers: Some(SysusersInstall {
                dir: "/etc/sysusers.d",
                file_name: "track.conf",
                users: &users,
            }),
            ..track(&opts, &config)
        };

        // Whether the service is running makes no difference.
        for active in [true, false] {
            let state = State {
                active,
                unfinished: true,
                ..up_to_date(&install)
            };

            let steps = decide(&install, &state);

            assert_eq!(
                report(&steps),
                "\
running systemd-sysusers /etc/sysusers.d/track.conf: didn't finish last time
reloading systemd: didn't finish last time
running post_install: sudo -n systemd-sysusers
running post_install: track --db ~/track.db install
enabling track
restarting track: didn't finish last time
checking that track is active: active
running post_start: echo started
finished what was left, 3 files unchanged, track restarted
"
            );
            assert!(steps.installed.is_empty());
            assert_eq!(
                steps.compared().unwrap(),
                "3 files unchanged, didn't finish last time"
            );

            // The marker is already there, and goes away once it is done.
            let actions = actions(&steps);
            assert!(!actions.contains(&Action::Begin.to_string()));
            assert_eq!(actions.last(), Some(&Action::Finish.to_string()));
        }

        // What is left over from the last deployment is done along with what
        // comes from a change.
        let mut state = up_to_date(&install);
        state.files[0] = file("old", 0o755);
        state.unfinished = true;
        let steps = decide(&install, &state);

        assert_eq!(
            report(&steps),
            "\
uploading 1 file
stopping track: binary changed
installing /usr/local/bin/track: changed
running systemd-sysusers /etc/sysusers.d/track.conf: didn't finish last time
reloading systemd: didn't finish last time
running post_install: sudo -n systemd-sysusers
running post_install: track --db ~/track.db install
enabling track
restarting track: binary changed
checking that track is active: active
running post_start: echo started
cleaning up the uploaded files
changed 1 of 3 files, track restarted
"
        );
        assert_eq!(
            steps.compared().unwrap(),
            "1 of 3 files to install, didn't finish last time"
        );
    }

    #[test]
    fn finishes_the_last_deployment_without_starting_anything() {
        let (opts, config) = (Common::default(), configured());

        // Without a unit only the commands are left.
        let install = Install {
            unit: None,
            ..track(&opts, &config)
        };
        let steps = decide(
            &install,
            &State {
                unfinished: true,
                ..up_to_date(&install)
            },
        );
        assert_eq!(
            commands(&steps),
            [
                "sudo -n systemd-sysusers",
                "track --db ~/track.db install",
                "echo started",
            ]
        );
        assert_eq!(steps.summary, "finished what was left, 1 file unchanged");

        // A service with a socket is restarted, since it might be running the
        // old version.
        let install = Install {
            socket: Some("track.socket"),
            ..track(&opts, &config)
        };
        let steps = decide(
            &install,
            &State {
                unfinished: true,
                ..up_to_date(&install)
            },
        );
        assert!(commands(&steps).contains(&"sudo -n systemctl restart track"));
    }

    /// What `--no-restart` skips isn't left for the next deployment to do, and
    /// what an earlier one left is neither done nor forgotten.
    #[test]
    fn no_restart_leaves_the_marker_alone() {
        let opts = Common {
            no_restart: true,
            ..Common::default()
        };
        let config = configured();
        let install = track(&opts, &config);

        for unfinished in [false, true] {
            for state in [State::nothing(&install), up_to_date(&install)] {
                let steps = decide(
                    &install,
                    &State {
                        unfinished,
                        ..state
                    },
                );
                assert!(!steps.steps.iter().any(is_marker));
                assert_eq!(steps.unfinished, unfinished);
            }
        }

        let steps = decide(
            &install,
            &State {
                unfinished: true,
                ..up_to_date(&install)
            },
        );
        assert_eq!(commands(&steps), ["sudo -n systemctl enable track"]);
        assert_eq!(
            steps.summary,
            "up to date, 2 files unchanged, track not restarted (--no-restart)"
        );
    }

    fn hints(steps: &Steps) -> Vec<(String, Option<&str>)> {
        steps
            .steps
            .iter()
            .map(|step| (step.action.to_string(), step.hint.as_deref()))
            .collect()
    }

    #[track_caller]
    fn assert_hints(steps: &Steps, expected: &[(&str, Option<&str>)]) {
        let actual = hints(steps);
        let actual = actual
            .iter()
            .map(|(action, hint)| (action.as_str(), *hint))
            .collect::<Vec<_>>();
        assert_eq!(actual, expected);
    }

    /// Once every file is in place, the next deployment only does the rest
    /// since the marker is there.
    #[test]
    fn hints_with_a_marker() {
        let (opts, config) = (Common::default(), configured());
        let users = [String::from("track")];
        let sysusers = SysusersInstall {
            dir: "/etc/sysusers.d",
            file_name: "track.conf",
            users: &users,
        };

        let install = track(&opts, &config);
        let hint = Some(
            "the next `kick deploy` reloads systemd, runs post_install, restarts track and runs post_start, even if no file has changed",
        );
        let stopped = Some(
            "track is stopped; the next `kick deploy` reloads systemd, runs post_install, restarts track and runs post_start, even if no file has changed",
        );

        assert_hints(
            &first(&install),
            &[
                ("uploading 2 files", None),
                ("leaving a marker until everything is done", None),
                ("stopping track", None),
                ("installing /usr/local/bin/track", stopped),
                ("installing /etc/systemd/system/track.service", stopped),
                ("reloading systemd", stopped),
                ("running post_install", stopped),
                ("running post_install", stopped),
                ("enabling track", stopped),
                ("restarting track", stopped),
                ("checking that track is active", hint),
                ("running post_start", hint),
                ("removing the marker", hint),
                ("cleaning up the uploaded files", None),
            ],
        );

        // Failing again leaves the marker where it is.
        let steps = decide(
            &install,
            &State {
                unfinished: true,
                ..up_to_date(&install)
            },
        );
        assert!(hints(&steps).iter().all(|(_, h)| *h == hint));

        let of = |install: &Install<'_>| {
            let steps = first(install);
            let step = steps.steps.iter().rfind(|step| step.hint.is_some());
            step.unwrap().hint.clone().unwrap()
        };

        let none = Deploy::default();

        assert_eq!(
            of(&Install {
                command: "install",
                sysusers: Some(sysusers),
                ..track(&opts, &none)
            }),
            "the next `kick install` runs systemd-sysusers, reloads systemd and restarts track, even if no file has changed"
        );
        assert_eq!(
            of(&Install {
                unit: None,
                ..track(&opts, &config)
            }),
            "the next `kick deploy` runs post_install and runs post_start, even if no file has changed"
        );
    }

    /// Whether each step says that something is down, if it fails and if the
    /// connection is lost.
    fn down(steps: &Steps) -> Vec<(String, Option<&str>, Option<&str>)> {
        fn down(hint: &Option<String>) -> Option<&str> {
            let (down, rest) = hint.as_deref()?.split_once("; ")?;
            assert!(rest.starts_with("the next `kick deploy` "), "{rest}");
            Some(down)
        }

        steps
            .steps
            .iter()
            .map(|step| (step.action.to_string(), down(&step.hint), down(&step.lost)))
            .collect()
    }

    #[track_caller]
    fn assert_down(steps: &Steps, expected: &[(&str, Option<&str>, Option<&str>)]) {
        let actual = down(steps);
        let actual = actual
            .iter()
            .map(|(action, failed, lost)| (action.as_str(), *failed, *lost))
            .collect::<Vec<_>>();
        assert_eq!(actual, expected);
    }

    /// A failure tells that the service is down from when it is stopped until it
    /// has been started again.
    #[test]
    fn hints_tell_that_the_service_is_stopped() {
        let (opts, config) = (Common::default(), Deploy::default());
        let install = track(&opts, &config);

        let is = Some("track is stopped");
        let might = Some("track might be stopped");

        assert_down(
            &first(&install),
            &[
                ("uploading 2 files", None, None),
                ("leaving a marker until everything is done", None, might),
                ("stopping track", None, might),
                ("installing /usr/local/bin/track", is, might),
                ("installing /etc/systemd/system/track.service", is, might),
                ("reloading systemd", is, might),
                ("enabling track", is, might),
                ("restarting track", is, might),
                ("checking that track is active", None, None),
                ("removing the marker", None, None),
                ("cleaning up the uploaded files", None, None),
            ],
        );

        // Only the unit changed, so the service keeps running.
        let mut state = up_to_date(&install);
        state.files[1] = file("old", 0o644);
        let steps = decide(&install, &state);
        assert!(actions(&steps).contains(&String::from("restarting track")));
        assert!(
            down(&steps)
                .iter()
                .all(|(_, f, l)| (f, l) == (&None, &None))
        );

        // The service is left alone.
        let opts = Common {
            no_restart: true,
            ..Common::default()
        };
        let steps = first(&track(&opts, &config));
        assert!(
            down(&steps)
                .iter()
                .all(|(_, f, l)| (f, l) == (&None, &None))
        );
    }

    /// The socket is stopped along with the service, and is back once it has
    /// been enabled.
    #[test]
    fn hints_tell_that_the_socket_is_stopped() {
        let (opts, config) = (Common::default(), Deploy::default());
        let install = Install {
            socket: Some("track.socket"),
            ..track(&opts, &config)
        };

        let mut state = up_to_date(&install);
        state.files[2] = file("old", 0o644);

        let are = Some("track and track.socket are stopped");
        let might = Some("track and track.socket might be stopped");

        assert_down(
            &decide(&install, &state),
            &[
                ("uploading 1 file", None, None),
                ("leaving a marker until everything is done", None, might),
                ("stopping track", None, might),
                ("installing /etc/systemd/system/track.socket", are, might),
                ("reloading systemd", are, might),
                ("enabling track.socket", are, might),
                (
                    "restarting track",
                    Some("track is stopped"),
                    Some("track might be stopped"),
                ),
                ("checking that track is active", None, None),
                ("removing the marker", None, None),
                ("cleaning up the uploaded files", None, None),
            ],
        );

        // A binary is replaced while the socket keeps listening.
        let mut state = up_to_date(&install);
        state.files[0] = file("old", 0o755);
        let steps = decide(&install, &state);
        assert!(
            down(&steps)
                .iter()
                .all(|(_, f, l)| (f, l) == (&None, &None))
        );
    }

    /// Without a marker, the next deployment has nothing which tells it to do
    /// the rest.
    #[test]
    fn hints_without_a_marker() {
        let opts = Common {
            no_restart: true,
            ..Common::default()
        };
        let config = Deploy {
            systemd: Some(Systemd {
                enable: Some(false),
                ..Systemd::default()
            }),
            ..configured()
        };
        let users = [String::from("track")];

        let install = Install {
            command: "install",
            sysusers: Some(SysusersInstall {
                dir: "/etc/sysusers.d",
                file_name: "track.conf",
                users: &users,
            }),
            ..track(&opts, &config)
        };

        let last = |state: State| {
            let steps = decide(&install, &state);
            hints(&steps)
                .into_iter()
                .filter_map(|(action, hint)| Some((action, hint?.to_owned())))
                .collect::<Vec<_>>()
        };

        let hint = |what: &str| {
            format!(
                "the files are already installed, so the next `kick install` won't {what}, but `kick install --force --no-restart` does"
            )
        };

        let sysusers = String::from("running systemd-sysusers /etc/sysusers.d/track.conf");
        let reload = String::from("reloading systemd");

        assert_eq!(
            last(State {
                users: vec![true],
                ..State::nothing(&install)
            }),
            [
                (
                    sysusers.clone(),
                    hint("run systemd-sysusers or reload systemd")
                ),
                (reload.clone(), hint("reload systemd")),
            ]
        );

        // The user is still missing, so it is created by the next one.
        assert_eq!(
            last(State::nothing(&install)),
            [
                (sysusers.clone(), hint("reload systemd")),
                (reload.clone(), hint("reload systemd")),
            ]
        );

        // An earlier deployment left the marker, which this one leaves alone.
        let resumes = String::from(
            "the next `kick install` runs systemd-sysusers, reloads systemd, runs post_install, restarts track and runs post_start, even if no file has changed",
        );
        assert_eq!(
            last(State {
                unfinished: true,
                ..State::nothing(&install)
            }),
            [(sysusers, resumes.clone()), (reload, resumes)]
        );

        // With nothing to compare, the commands always run.
        let (opts, config) = (Common::default(), configured());
        let steps = first(&Install {
            unit: None,
            binaries: &[],
            ..track(&opts, &config)
        });
        assert!(steps.steps.iter().all(|step| step.hint.is_none()));
    }

    /// A deployment of nothing but the given `post_install` commands.
    fn only_commands(lines: &[&str]) -> Steps {
        let opts = Common::default();
        let config = Deploy {
            post_install: lines.iter().map(|line| command(line, false)).collect(),
            ..Deploy::default()
        };

        first(&Install {
            unit: None,
            binaries: &[],
            ..track(&opts, &config)
        })
    }

    /// The exit code of a configured line is checked before the line is
    /// reported as done.
    #[test]
    fn script_checks_configured_commands() {
        let steps = only_commands(&["tool migrate && systemctl reload nginx", "echo done"]);
        let script = steps.script(&Marker::new(1)).unwrap();
        let (_, commands) = script.split_once("exec 2>&1\n").unwrap();

        assert_eq!(
            commands,
            r#"kick_event 'start 0 0'
tool migrate && systemctl reload nginx
kick_code=$?
[ "$kick_code" -eq 0 ] || exit "$kick_code"
kick_event 'end 0 0 0'
kick_event 'start 1 0'
echo done
kick_code=$?
[ "$kick_code" -eq 0 ] || exit "$kick_code"
kick_event 'end 1 0 0'
"#
        );
    }

    /// The shell only goes on to the next command if the whole line succeeded,
    /// and still stops in the middle of a line where `set -e` does.
    #[cfg(unix)]
    #[test]
    fn shell_stops_at_a_failing_line() {
        let cases = [
            ("true && true", 0),
            ("false || true", 0),
            ("false && true; true", 0),
            ("# nothing", 0),
            ("false", 1),
            ("false && true", 1),
            ("(exit 3) && true", 3),
            ("false; true", 1),
        ];

        for (line, code) in cases {
            let script = only_commands(&[line, "echo next"])
                .script(&Marker::new(1))
                .unwrap();

            let output = std::process::Command::new("sh")
                .args(["-c", &script])
                .output()
                .unwrap();

            let stdout = String::from_utf8(output.stdout).unwrap();

            assert_eq!(output.status.code(), Some(code), "{line}: {stdout}");
            assert_eq!(
                stdout.contains(" end 0 0 0\n"),
                code == 0,
                "{line}: {stdout}"
            );
            assert_eq!(stdout.contains("next\n"), code == 0, "{line}: {stdout}");
            assert!(
                stdout.ends_with(&format!(" exit {code}\n")),
                "{line}: {stdout}"
            );
        }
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
            binaries: &[],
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
