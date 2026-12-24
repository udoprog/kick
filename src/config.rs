#![cfg_attr(not(test), deny(clippy::disallowed_methods, clippy::disallowed_types))]

use core::cell::{Cell, RefCell};
use core::mem;
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, btree_map};
use std::fmt;
use std::hash::Hash;
use std::io::{self, BufRead, BufReader, Write};
use std::iter;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::str::{self, FromStr};

use crate::error::{Context, Error, Message, Result};
use musli::{Decode, Encode};
use relative_path::{RelativePath, RelativePathBuf};
use terrarium::Filesystem;
use url::Url;

use crate::KICK_TOML;
use crate::ctxt::Paths;
use crate::glob::Glob;
use crate::global::{self, Global};
use crate::interpolate;
use crate::keys::Keys;
use crate::lints::LintScope;
use crate::manifest::{self, Detected, ManifestVersion, Syntax, Table, Value};
use crate::model::{Repo, RepoParams, RepoRef, RepoSource};
use crate::overlay::Overlay;
use crate::packaging::Mode;
use crate::process;
use crate::repo_sets::{self, RUST_GROUP};
use crate::shell::Shell;
use crate::systemd;
use crate::templates::{Condition, Template, Templating};
use crate::tilde::Tilde;
use crate::version_groups::VersionGroup;
use crate::workspace::CARGO_TOML;
use crate::worktree;

/// Default job name.
const DEFAULT_CI_NAME: &str = "CI";
/// Default weekly name.
const DEFAULT_WEEKLY_NAME: &str = "Weekly";
/// Default license to use in configuration.
const DEFAULT_LICENSE: &str = "MIT/Apache-2.0";

struct ErrorMarker;

/// Set up variable defaults.
pub(crate) fn defaults() -> Table {
    let mut defaults = Table::new();
    defaults.insert(
        String::from("ci_name"),
        Value::String(String::from(DEFAULT_CI_NAME)),
    );
    defaults.insert(
        String::from("weekly_name"),
        Value::String(String::from(DEFAULT_WEEKLY_NAME)),
    );
    defaults
}

#[derive(Clone, Encode, Decode)]
pub(crate) struct Replaced {
    path: PathBuf,
    content: Vec<u8>,
    replacement: Box<str>,
    ranges: Vec<Range<usize>>,
}

impl Replaced {
    /// Get the path to replace.
    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    /// Get replacement string.
    pub(crate) fn replacement(&self) -> &str {
        &self.replacement
    }

    fn write_ranges<O>(&self, mut out: O) -> io::Result<()>
    where
        O: Write,
    {
        let outside = || io::Error::other("what is replaced is outside of the file");
        let mut last = 0;

        for range in &self.ranges {
            let before = self.content.get(last..range.start).ok_or_else(outside)?;
            out.write_all(before)?;
            out.write_all(self.replacement.as_bytes())?;
            last = range.end;
        }

        out.write_all(self.content.get(last..).ok_or_else(outside)?)?;
        Ok(())
    }

    /// The content with every replacement performed.
    pub(crate) fn to_bytes(&self) -> io::Result<Vec<u8>> {
        let mut out = Vec::with_capacity(self.content.len());
        self.write_ranges(&mut out)?;
        Ok(out)
    }
}

#[derive(Default, Debug, Clone)]
pub(crate) struct Upgrade {
    /// Packages to exclude during an upgrade.
    pub(crate) exclude: BTreeSet<String>,
}

impl Upgrade {
    fn merge_with(&mut self, other: Self) {
        self.exclude.extend(other.exclude);
    }
}

#[derive(Default, Debug, Clone)]
pub(crate) struct RpmPackage {
    /// Requirements to add to an rpm package.
    pub(crate) requires: Vec<RpmRequire>,
}

#[derive(Default, Debug, Clone)]
pub(crate) struct DebPackage {
    /// Dependencies to add to a debian package.
    pub(crate) depends: Vec<DebDependency>,
}

#[derive(Default, Debug, Clone)]
pub(crate) struct Binaries {
    /// Whether to automatically include binaries.
    pub(crate) enabled: Option<bool>,
    /// Excluded binaries.
    pub(crate) exclude: BTreeSet<String>,
}

impl Binaries {
    fn merge_with(&mut self, other: Self) {
        self.enabled = other.enabled.or(self.enabled);
        self.exclude.extend(other.exclude);
    }
}

#[derive(Default, Debug, Clone)]
pub(crate) struct Package {
    /// Automatically include binaries.
    pub(crate) binaries: Binaries,
    /// Packages to include in an rpm package.
    pub(crate) files: Vec<PackageFile>,
    /// Options specific to rpm packages.
    pub(crate) rpm: RpmPackage,
    /// Options specific to deb packages.
    pub(crate) deb: DebPackage,
}

impl Package {
    fn merge_with(&mut self, other: Self) {
        self.binaries.merge_with(other.binaries);
        self.files.extend(other.files);
        self.rpm.requires.extend(other.rpm.requires);
        self.deb.depends.extend(other.deb.depends);
    }
}

/// The command line of a configured command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CommandLine {
    /// A command line as written, which is split on whitespace when it is run
    /// by `kick` itself and handed to the shell as it is when it is part of an
    /// install script.
    Line(String),
    /// A list of arguments, the first of which is the program. This is how an
    /// argument which contains whitespace is specified.
    Args(Vec<String>),
}

/// A configured command.
///
/// In configuration this is either a string, a list of arguments, or a table
/// of the form `{ command = <string or list>, sudo = <bool> }`. The same forms
/// are accepted everywhere a command is, but where a command runs decides how
/// a string is interpreted:
///
/// * Commands run by `kick` itself, like `pre_build`, are not run through a
///   shell, so a string is split on whitespace.
/// * Commands which are part of the script which installs the project, like
///   `post_install`, are command lines for the shell running that script.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ConfigCommand {
    /// The command line.
    pub(crate) line: CommandLine,
    /// Whether the command is run under the sudo prefix of the install script.
    pub(crate) sudo: bool,
}

impl ConfigCommand {
    /// Construct a command from a command line.
    ///
    /// Returns `None` if the string is empty or only contains whitespace.
    pub(crate) fn split(command: &str) -> Option<Self> {
        if command.trim().is_empty() {
            return None;
        }

        Some(Self {
            line: CommandLine::Line(command.to_owned()),
            sudo: false,
        })
    }

    /// The program and its arguments, as `kick` runs the command itself.
    pub(crate) fn argv(&self) -> Vec<&str> {
        match &self.line {
            CommandLine::Line(line) => line.split_whitespace().collect(),
            CommandLine::Args(args) => args.iter().map(String::as_str).collect(),
        }
    }

    /// Build a process command which runs this command in the given directory.
    pub(crate) fn to_command(&self, dir: &Path) -> process::Command {
        let argv = self.argv();
        let (program, args) = argv.split_first().map_or(("", &[][..]), |(p, a)| (*p, a));
        let mut command = process::Command::new(program);
        command.args(args.iter().copied());
        command.current_dir(dir);
        command
    }

    /// The command as a line for the given shell.
    ///
    /// A line is used as it is, while a list of arguments is escaped.
    pub(crate) fn to_shell(&self, shell: Shell) -> String {
        match &self.line {
            CommandLine::Line(line) => line.clone(),
            CommandLine::Args(args) => args
                .iter()
                .map(|arg| shell.escape(arg).into_owned())
                .collect::<Vec<_>>()
                .join(" "),
        }
    }
}

/// How the project is built, which is shared by `kick install` and `kick
/// deploy`.
#[derive(Default, Debug, Clone)]
pub(crate) struct Build {
    /// The name of the binary which is built and installed.
    pub(crate) binary: Option<String>,
    /// The cargo package which is built, passed as `--package`.
    pub(crate) package: Option<String>,
    /// The cargo profile the binary is built with.
    pub(crate) profile: Option<String>,
    /// Features to enable in the generated build command.
    pub(crate) features: Vec<String>,
    /// Commands which are run before the project is built.
    pub(crate) pre_build: Vec<ConfigCommand>,
    /// The web frontend built with trug, which is built after `pre_build`.
    pub(crate) trug: Option<Trug>,
    /// Commands which replace the build command which would otherwise be
    /// generated.
    pub(crate) commands: Vec<ConfigCommand>,
}

impl Build {
    pub(crate) fn merge_with(&mut self, mut other: Self) {
        self.binary = other.binary.or(self.binary.take());
        self.package = other.package.or(self.package.take());
        self.profile = other.profile.or(self.profile.take());
        self.features.append(&mut other.features);
        self.pre_build.append(&mut other.pre_build);

        match (&mut self.trug, other.trug) {
            (Some(trug), Some(other)) => trug.merge_with(other),
            (trug @ None, other) => *trug = other,
            _ => {}
        }

        self.commands.append(&mut other.commands);
    }
}

/// A web frontend built with trug before the project.
#[derive(Default, Debug, Clone, PartialEq, Eq)]
pub(crate) struct Trug {
    /// Whether the frontend is built at all, which is how `trug = false` is
    /// represented. Defaults to `true` once the option is present.
    pub(crate) enabled: Option<bool>,
    /// The `Trug.toml` to build with, relative to the root of the repo.
    pub(crate) config: Option<RelativePathBuf>,
    /// Whether to make a release build. Defaults to `true` unless the cargo
    /// profile is `dev`.
    pub(crate) release: Option<bool>,
}

impl Trug {
    fn merge_with(&mut self, other: Self) {
        self.enabled = other.enabled.or(self.enabled);
        self.config = other.config.or(self.config.take());
        self.release = other.release.or(self.release);
    }
}

/// An extra file to install as part of a deployment.
#[derive(Debug, Clone)]
pub(crate) struct DeployFile {
    /// The local source of the file, this can be a wildcard.
    pub(crate) source: RelativePathBuf,
    /// The remote destination of the file. If this ends with a `/` the file
    /// name of the source is appended to it.
    pub(crate) dest: String,
    /// The mode the file is installed with.
    pub(crate) mode: Option<Mode>,
}

/// How a deployment reaches the machine it is installed on.
#[derive(Default, Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DeployKind {
    /// Upload and install over `ssh`, the default.
    #[default]
    Ssh,
    /// Install on the machine `kick` is running on through the local shell.
    Local,
}

impl fmt::Display for DeployKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DeployKind::Ssh => f.write_str("ssh"),
            DeployKind::Local => f.write_str("local"),
        }
    }
}

impl FromStr for DeployKind {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "ssh" => Ok(DeployKind::Ssh),
            "local" => Ok(DeployKind::Local),
            other => Err(Message::UnsupportedDeployKind {
                kind: other.to_owned(),
            }
            .into()),
        }
    }
}

/// Which systemd instance a unit is installed into.
#[derive(Default, Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SystemdScope {
    /// The system instance, managed with `systemctl`.
    #[default]
    System,
    /// The user instance of the user being deployed as, managed with
    /// `systemctl --user`.
    User,
}

impl SystemdScope {
    /// The name of the scope as used in configuration.
    pub(crate) fn as_str(&self) -> &'static str {
        match self {
            SystemdScope::System => "system",
            SystemdScope::User => "user",
        }
    }
}

impl fmt::Display for SystemdScope {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for SystemdScope {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "system" => Ok(SystemdScope::System),
            "user" => Ok(SystemdScope::User),
            other => Err(Message::UnsupportedSystemdScope {
                scope: other.to_owned(),
            }
            .into()),
        }
    }
}

/// Options which used to be part of the `[install]` and `[deploy]` sections,
/// and where they are configured now.
const MOVED_TARGET_KEYS: &[(&str, &str)] = &[
    ("binary", "`binary` in the `[build]` section"),
    ("profile", "`profile` in the `[build]` section"),
    ("pre_build", "`pre_build` in the `[build]` section"),
    ("build_features", "`features` in the `[build]` section"),
    ("pre_start", "`post_install`"),
];

/// Which section a target is configured in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Section {
    /// The `[install]` section, which installs on the machine `kick` runs on.
    Install,
    /// The `[deploy]` section.
    Deploy,
}

impl Section {
    /// The name of the section, as used in configuration.
    pub(crate) fn as_str(&self) -> &'static str {
        match self {
            Section::Install => "install",
            Section::Deploy => "deploy",
        }
    }
}

/// Where and how a built project is installed, which is what the `[install]`
/// and `[deploy]` sections both configure.
///
/// The `[install]` section takes everything except for the options which only
/// make sense over ssh, and `commands` is only available there.
#[derive(Default, Debug, Clone)]
pub(crate) struct Deploy {
    /// How the deployment reaches the machine being deployed to.
    pub(crate) kind: Option<DeployKind>,
    /// The profile deployed when none is selected with `--to`.
    pub(crate) default_profile: Option<String>,
    /// Named profiles, each of which is layered over the rest of this section.
    pub(crate) profiles: BTreeMap<String, Deploy>,
    /// The hosts to deploy to, such as `example.com`.
    pub(crate) host: Vec<String>,
    /// The user to log into the hosts as.
    pub(crate) user: Option<String>,
    /// The port to connect to.
    pub(crate) port: Option<u16>,
    /// The identity file to authenticate with.
    pub(crate) identity_file: Option<String>,
    /// Extra options passed to `ssh` through `-o`.
    pub(crate) options: Vec<String>,
    /// Whether privileged commands should be prefixed with `sudo`.
    pub(crate) sudo: Option<bool>,
    /// The directory binaries are installed into.
    pub(crate) bin_dir: Option<String>,
    /// The directory systemd units are installed into.
    pub(crate) unit_dir: Option<String>,
    /// The remote directory files are uploaded to before being installed.
    pub(crate) staging_dir: Option<String>,
    /// How the project is built, layered over the `[build]` section.
    pub(crate) build: Build,
    /// Commands which replace building and installing the binary, only
    /// available in the `[install]` section.
    pub(crate) commands: Vec<ConfigCommand>,
    /// Extra files to install.
    pub(crate) files: Vec<DeployFile>,
    /// Commands which are run on the target after everything has been
    /// installed and before the service is started.
    pub(crate) post_install: Vec<ConfigCommand>,
    /// Commands which are run on the target after the service has been
    /// started.
    pub(crate) post_start: Vec<ConfigCommand>,
    /// The systemd unit to install.
    pub(crate) systemd: Option<Systemd>,
}

impl Deploy {
    /// The deployment described by the named profile, which is the profile
    /// layered over the settings it shares with every other profile.
    ///
    /// Returns `None` if there is no such profile.
    pub(crate) fn with_profile(&self, name: &str) -> Option<Deploy> {
        let profile = self.profiles.get(name)?;

        let mut deploy = Deploy {
            default_profile: None,
            profiles: BTreeMap::new(),
            ..self.clone()
        };

        deploy.merge_with(profile.clone());
        Some(deploy)
    }

    fn merge_with(&mut self, mut other: Self) {
        self.kind = other.kind.or(self.kind.take());
        self.default_profile = other.default_profile.or(self.default_profile.take());

        for (name, profile) in other.profiles {
            match self.profiles.entry(name) {
                btree_map::Entry::Vacant(e) => {
                    e.insert(profile);
                }
                btree_map::Entry::Occupied(e) => {
                    e.into_mut().merge_with(profile);
                }
            }
        }

        // NB: Hosts replace rather than extend, since a more specific layer
        // which names its own hosts is redirecting the deployment rather than
        // adding to it.
        if !other.host.is_empty() {
            self.host = other.host;
        }

        self.user = other.user.or(self.user.take());
        self.port = other.port.or(self.port.take());
        self.identity_file = other.identity_file.or(self.identity_file.take());
        self.options.append(&mut other.options);
        self.sudo = other.sudo.or(self.sudo.take());
        self.bin_dir = other.bin_dir.or(self.bin_dir.take());
        self.unit_dir = other.unit_dir.or(self.unit_dir.take());
        self.staging_dir = other.staging_dir.or(self.staging_dir.take());
        self.build.merge_with(other.build);
        self.commands.append(&mut other.commands);
        self.files.append(&mut other.files);
        self.post_install.append(&mut other.post_install);
        self.post_start.append(&mut other.post_start);

        match (&mut self.systemd, other.systemd) {
            (Some(systemd), Some(other)) => systemd.merge_with(other),
            (systemd @ None, other) => *systemd = other,
            _ => {}
        }
    }
}

/// A unit template read from a file, which is resolved relative to the
/// directory of the `Kick.toml` which configured it.
#[derive(Debug, Clone)]
pub(crate) struct UnitTemplate {
    /// The path the template was read from.
    pub(crate) path: PathBuf,
    /// The source of the template.
    pub(crate) source: Box<str>,
}

/// The systemd unit associated with a deployment.
#[derive(Debug, Clone)]
pub(crate) struct Systemd {
    /// Whether a unit should be installed at all, which is how `systemd =
    /// false` is represented. Defaults to `true`.
    pub(crate) enabled: Option<bool>,
    /// The template which is rendered into the unit being installed, or
    /// `None` for the built-in template.
    pub(crate) template: Option<UnitTemplate>,
    /// The name of the unit, defaults to the name of the binary.
    pub(crate) name: Option<String>,
    /// Whether the unit should be enabled so that it starts on boot.
    pub(crate) enable: Option<bool>,
    /// Which systemd instance the unit is installed into.
    pub(crate) scope: Option<SystemdScope>,
    /// The socket unit which activates the service, if any.
    pub(crate) socket: Option<SystemdSocket>,
    /// The sysusers.d file which creates the user the service runs as, if
    /// any.
    pub(crate) sysusers: Option<Sysusers>,
    /// Directives written verbatim into the `[Unit]`, `[Service]` and
    /// `[Install]` sections of the unit.
    pub(crate) directives: systemd::Directives,
    /// The variables the unit template is rendered with.
    ///
    /// These are every key in the section which isn't one of the options
    /// above, which scopes them to the unit rather than putting them in the
    /// global `[variables]` section where nothing else has any use for them.
    pub(crate) variables: Table,
}

impl Default for Systemd {
    #[inline]
    fn default() -> Self {
        Self {
            enabled: None,
            template: None,
            name: None,
            enable: None,
            scope: None,
            socket: None,
            sysusers: None,
            directives: systemd::Directives::default(),
            variables: Table::new(),
        }
    }
}

impl Systemd {
    fn merge_with(&mut self, mut other: Self) {
        // NB: Only what the more specific layer actually said overrides what
        // came before it, since a section which just sets a variable has no
        // opinion on which template is being rendered or whether a unit is
        // being installed at all.
        self.enabled = other.enabled.or(self.enabled.take());
        self.template = other.template.take().or(self.template.take());
        self.name = other.name.or(self.name.take());
        self.enable = other.enable.or(self.enable.take());
        self.scope = other.scope.or(self.scope.take());

        match (&mut self.socket, other.socket) {
            (Some(socket), Some(other)) => socket.merge_with(other),
            (socket @ None, other) => *socket = other,
            _ => {}
        }

        match (&mut self.sysusers, other.sysusers) {
            (Some(sysusers), Some(other)) => sysusers.merge_with(other),
            (sysusers @ None, other) => *sysusers = other,
            _ => {}
        }

        self.directives.merge_with(other.directives);
        self.variables.merge_with(other.variables);
    }
}

/// A sysusers.d file read from the project, which is installed as it is.
#[derive(Debug, Clone)]
pub(crate) struct SysusersFile {
    /// The path the file was read from.
    pub(crate) path: PathBuf,
    /// The contents of the file.
    pub(crate) contents: Box<str>,
}

/// The sysusers.d file which creates the user and group a system service runs
/// as.
#[derive(Default, Debug, Clone)]
pub(crate) struct Sysusers {
    /// Whether the file is installed at all, which is how `sysusers = false`
    /// is represented. Defaults to `true` once the option is present.
    pub(crate) enabled: Option<bool>,
    /// The project's own file, installed instead of a generated one.
    pub(crate) file: Option<SysusersFile>,
    /// The name of the file without its `.conf` suffix, defaults to the name
    /// of the unit.
    pub(crate) name: Option<String>,
    /// The home directory of the generated user.
    pub(crate) home: Option<String>,
    /// Users added to the group of the generated user.
    pub(crate) members: Vec<String>,
    /// The directory the file is installed into.
    pub(crate) dir: Option<String>,
}

impl Sysusers {
    fn merge_with(&mut self, mut other: Self) {
        self.enabled = other.enabled.or(self.enabled.take());
        self.file = other.file.take().or(self.file.take());
        self.name = other.name.or(self.name.take());
        self.home = other.home.or(self.home.take());
        self.members.append(&mut other.members);
        self.dir = other.dir.or(self.dir.take());
    }
}

/// The socket unit which activates the service of a deployment.
#[derive(Default, Debug, Clone)]
pub(crate) struct SystemdSocket {
    /// Whether a socket unit should be installed at all, which is how `socket
    /// = false` is represented. Defaults to `true` once the section is present.
    pub(crate) enabled: Option<bool>,
    /// The template which is rendered into the socket unit, or `None` for the
    /// built-in template.
    pub(crate) template: Option<UnitTemplate>,
    /// The name of the socket unit, defaults to the name of the service.
    pub(crate) name: Option<String>,
    /// Directives written verbatim into the `[Unit]`, `[Socket]` and
    /// `[Install]` sections of the socket unit.
    pub(crate) directives: systemd::Directives,
    /// The variables the socket template is rendered with.
    pub(crate) variables: Table,
}

impl SystemdSocket {
    fn merge_with(&mut self, mut other: Self) {
        self.enabled = other.enabled.or(self.enabled.take());
        self.template = other.template.take().or(self.template.take());
        self.name = other.name.or(self.name.take());
        self.directives.merge_with(other.directives);
        self.variables.merge_with(other.variables);
    }
}

#[derive(Default, Debug, Clone)]
pub(crate) struct DenyAction {
    /// The name of a denied action.
    pub(crate) name: String,
    /// The reason an action is denied.
    pub(crate) reason: Option<String>,
}

#[derive(Default, Debug, Clone)]
pub(crate) struct LatestAction {
    /// The name of an action.
    pub(crate) name: String,
    /// The latest version available of the given action.
    pub(crate) version: String,
    /// The configuration file which declared it.
    pub(crate) source: PathBuf,
}

#[derive(Default, Debug, Clone)]
pub(crate) struct Actions {
    /// Packages to include in an rpm package.
    pub(crate) deny: Vec<DenyAction>,
    /// Latest versions of available actions.
    pub(crate) latest: Vec<LatestAction>,
}

impl Actions {
    fn merge_with(&mut self, other: Self) {
        self.deny.extend(other.deny);
        self.latest.extend(other.latest);
    }
}

#[derive(Default, Debug, Clone)]
pub(crate) struct PackageFile {
    /// The source of an rpm file.
    pub(crate) source: RelativePathBuf,
    /// Destination of the file, which is a directory if it ends with a `/`.
    pub(crate) dest: RelativePathBuf,
    /// The mode of a file.
    pub(crate) mode: Option<Mode>,
}

#[derive(Clone, Debug, Copy)]
pub(crate) enum VersionConstraint {
    /// Greater than.
    Gt,
    /// Greater than or equal to.
    Ge,
    /// Less than.
    Lt,
    /// Less than or equal to.
    Le,
    /// Equal to.
    Eq,
}

#[derive(Default, Debug, Clone)]
pub(crate) enum VersionRequirement {
    #[default]
    Any,
    Constraint(VersionConstraint, String),
}

impl FromStr for VersionRequirement {
    type Err = Error;

    #[inline]
    fn from_str(string: &str) -> Result<Self, Self::Err> {
        if string == "*" {
            return Ok(VersionRequirement::Any);
        }

        let Some((op, version)) = string.split_once(' ') else {
            return Err(Message::IllegalVersionSpec {
                spec: string.to_owned(),
            }
            .into());
        };

        let op = match op {
            "<" => VersionConstraint::Lt,
            "<=" => VersionConstraint::Le,
            "=" => VersionConstraint::Eq,
            ">=" => VersionConstraint::Ge,
            ">" => VersionConstraint::Gt,
            version => {
                return Err(Message::IllegalVersionConstraint {
                    constraint: version.to_owned(),
                }
                .into());
            }
        };

        if version.is_empty() {
            return Err(Message::EmptyVersionSpec {
                spec: string.to_owned(),
            }
            .into());
        }

        if let Some(c) = version
            .chars()
            .find(|&c| c.is_whitespace() || matches!(c, ',' | '|' | '(' | ')'))
        {
            return Err(Message::IllegalVersionChar {
                ch: c,
                version: version.to_owned(),
            }
            .into());
        }

        Ok(VersionRequirement::Constraint(op, version.to_owned()))
    }
}

#[derive(Default, Debug, Clone)]
pub(crate) struct RpmRequire {
    /// The package being required.
    pub(crate) package: String,
    /// The version being required.
    pub(crate) version: VersionRequirement,
}

#[derive(Default, Debug, Clone)]
pub(crate) struct DebDependency {
    /// The package being required.
    pub(crate) package: String,
    /// The version being required.
    pub(crate) version: VersionRequirement,
}

#[derive(Debug, Clone)]
pub(crate) struct Replacement {
    /// Replacements to perform in a given package.
    pub(crate) package_name: Option<String>,
    /// Replacement path.
    pub(crate) paths: Vec<RelativePathBuf>,
    /// A regular expression pattern to replace.
    pub(crate) pattern: regex::bytes::Regex,
}

impl Replacement {
    /// Find replacements in the given root path, replacing only captures of
    /// `group` which are exactly `from`.
    ///
    /// Each file with replacements is passed to `stage` before the next one is
    /// read, so that a file which is matched more than once is read with the
    /// earlier replacements in it.
    pub(crate) fn replace_in(
        &self,
        overlay: &Overlay,
        root: &Path,
        group: &str,
        from: &str,
        replacement: &str,
        mut stage: impl FnMut(Replaced) -> Result<()>,
    ) -> Result<()> {
        for path in &self.paths {
            let glob = Glob::new(root, path)?;

            for path in glob.matcher() {
                let path = path.with_context(|| Message::ListingDir(root.to_owned()))?;
                let output_path = path.to_path(root);

                let content = match overlay.read(&output_path) {
                    Ok(Some(content)) => content,
                    Ok(None) => {
                        tracing::warn!("{}: failed to read", output_path.tilde());
                        continue;
                    }
                    Err(e) => {
                        return Err(e).with_context(|| Message::RelativePath(path.to_string()));
                    }
                };

                let mut ranges = Vec::new();

                for cap in self.pattern.captures_iter(&content) {
                    if let Some(m) = cap.name(group)
                        && m.as_bytes() == from.as_bytes()
                        && !is_replaced(&content, m.start(), from, replacement)
                        && !is_inside_number(&content, m.range())
                    {
                        ranges.push(m.range());
                    }
                }

                if !ranges.is_empty() {
                    stage(Replaced {
                        path: output_path,
                        content,
                        replacement: replacement.into(),
                        ranges,
                    })?;
                }
            }
        }

        Ok(())
    }
}

/// Test if `content` already has the replacement at `start`, like `0.1.0-rc.1`
/// where a pattern without prereleases captures the `0.1.0` being replaced.
///
/// This is only possible if the replacement starts with `from`. Otherwise
/// `1.0.0-rc.1` would be taken as already replaced with `1.0.0`.
fn is_replaced(content: &[u8], start: usize, from: &str, replacement: &str) -> bool {
    replacement.starts_with(from)
        && content
            .get(start..)
            .is_some_and(|rest| rest.starts_with(replacement.as_bytes()))
}

/// Test if `range` is part of a longer dotted number, like `0.0.0` is in
/// `0.0.0.0:3004`.
fn is_inside_number(content: &[u8], range: Range<usize>) -> bool {
    let before = content.get(..range.start).and_then(|before| before.last());
    let mut after = content.get(range.end..).unwrap_or_default().iter();

    matches!(before, Some(b) if b.is_ascii_digit() || *b == b'.')
        || match after.next() {
            Some(b) if b.is_ascii_digit() => true,
            Some(b'.') => after.next().is_some_and(u8::is_ascii_digit),
            _ => false,
        }
}

/// Which operating system we are on.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) enum Os {
    Windows,
    Linux,
    Mac,
    Other(String),
}

impl Os {
    /// Get the shell for the given operating system.
    pub(crate) fn shell(&self) -> Shell {
        match self {
            Os::Windows => Shell::Powershell,
            _ => Shell::Bash,
        }
    }

    /// Get the corresponding tree value.
    pub(crate) fn as_tree_value(&self) -> &str {
        match self {
            Self::Windows => "Windows",
            Self::Linux => "Linux",
            Self::Mac => "macOS",
            Self::Other(other) => other,
        }
    }
}

impl fmt::Display for Os {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Os::Windows => write!(f, "Windows"),
            Os::Linux => write!(f, "Linux"),
            Os::Mac => write!(f, "Mac"),
            Os::Other(other) => other.fmt(f),
        }
    }
}

/// Which distribution we are on.
#[derive(Default, Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) enum Distribution {
    #[default]
    Other,
    Ubuntu,
    Debian,
    Fedora,
}

impl Distribution {
    /// Get the distribution from a string.
    pub(crate) fn from_string_ignore_case(string: impl AsRef<str>) -> Self {
        let string = string.as_ref();

        if string.eq_ignore_ascii_case("ubuntu") {
            return Distribution::Ubuntu;
        }

        if string.eq_ignore_ascii_case("debian") {
            return Distribution::Debian;
        }

        if string.eq_ignore_ascii_case("fedora") {
            return Distribution::Fedora;
        }

        Distribution::Other
    }

    /// Get the linux distribution we are currently on.
    pub(crate) fn linux_distribution(fs: &Filesystem) -> Option<Self> {
        let Ok(f) = fs.open("/etc/os-release") else {
            tracing::trace!("No such file: /etc/os-release");
            return None;
        };

        let mut f = BufReader::new(f);
        let mut line = String::new();

        loop {
            line.clear();

            if f.read_line(&mut line).ok()? == 0 {
                break;
            }

            let Some((key, value)) = line.trim().split_once('=') else {
                continue;
            };

            if key.trim().eq_ignore_ascii_case("id") {
                return Some(Distribution::from_string_ignore_case(value.trim()));
            }
        }

        None
    }
}

impl fmt::Display for Distribution {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Distribution::Other => write!(f, "Other"),
            Distribution::Ubuntu => write!(f, "Ubuntu"),
            Distribution::Debian => write!(f, "Debian"),
            Distribution::Fedora => write!(f, "Fedora"),
        }
    }
}

#[derive(Default, Debug, Clone)]
pub(crate) struct RepoConfig {
    /// Sources for this repo.
    pub(crate) sources: BTreeSet<RepoSource>,
    /// Override crate to use.
    pub(crate) name: Option<String>,
    /// The name used to select the repo with `-n`/`--repo-name`, overriding
    /// `name` for that purpose only.
    pub(crate) alias: Option<String>,
    /// URLs to use.
    pub(crate) urls: BTreeSet<Url>,
    /// Supported operating system.
    pub(crate) os: BTreeSet<Os>,
    /// Groups the repo is part of, used as `@<group>` in set expressions.
    pub(crate) groups: BTreeSet<String>,
    /// Whether the repo is added to groups automatically.
    pub(crate) auto_groups: Option<bool>,
    /// Name of the repo branch.
    pub(crate) branch: Option<String>,
    /// Filesystem workflows that have been found.
    pub(crate) filesystem_workflows: HashSet<String>,
    /// Workflows to incorporate.
    pub(crate) workflows: HashMap<String, PartialWorkflowConfig>,
    /// License of the project.
    pub(crate) license: Option<String>,
    /// Authors of the project.
    pub(crate) authors: Vec<String>,
    /// Documentation link of the project.
    pub(crate) documentation: Option<Template>,
    /// Custom lib template.
    pub(crate) lib: Option<Template>,
    /// Custom readme template.
    pub(crate) readme: Option<Template>,
    /// Wordmark shown above the badges of the primary crate.
    pub(crate) wordmark: Option<ConfigWordmark>,
    /// Custom badges for a specific project.
    pub(crate) badges: Vec<ConfigBadge>,
    /// Path to Cargo.toml to build.
    pub(crate) cargo_toml: Option<RelativePathBuf>,
    /// Disabled modules.
    pub(crate) disabled: BTreeSet<String>,
    /// Selection of kick check lints (`+id` / `-id`).
    pub(crate) lints: IdSet,
    /// Per-lint configuration variables (`[lint.<id>]`).
    pub(crate) lint: BTreeMap<String, Table>,
    /// Badges used in both the lib file and readmes, applied before
    /// `lib_badges` and `readme_badges`.
    pub(crate) select_badges: IdSet,
    /// Badges used in lib file.
    pub(crate) lib_badges: IdSet,
    /// Badges used in readmes.
    pub(crate) readme_badges: IdSet,
    /// Variables that can be used verbatim in templates.
    pub(crate) variables: Table,
    /// Files to look for in replacements.
    pub(crate) version: Vec<Replacement>,
    /// Groups of crates which share a version.
    pub(crate) version_group: Vec<VersionGroup>,
    /// Upgrade configuration.
    pub(crate) upgrade: Upgrade,
    /// RPM configuration.
    pub(crate) package: Package,
    /// Actions configuration.
    pub(crate) actions: Actions,
    /// How the project is built.
    pub(crate) build: Build,
    /// Deployment configuration.
    pub(crate) deploy: Deploy,
    /// Install configuration.
    pub(crate) install: Deploy,
    /// Settings for single crates, by the name of the crate.
    pub(crate) crates: BTreeMap<String, CrateConfig>,
    /// The settings as written, without `[repo."<path>"]` sections.
    pub(crate) table: Table,
}

impl RepoConfig {
    /// Merge this config with another.
    pub(crate) fn merge_with(&mut self, mut other: Self) {
        self.name = other.name.or(self.name.take());
        self.alias = other.alias.or(self.alias.take());
        self.os.extend(other.os);
        self.groups.extend(other.groups);
        self.auto_groups = other.auto_groups.or(self.auto_groups);
        self.branch = other.branch.or(self.branch.take());

        for id in other.filesystem_workflows {
            self.filesystem_workflows.insert(id);
        }

        for (id, workflow) in other.workflows {
            self.workflows.entry(id).or_default().merge_with(workflow);
        }

        self.license = other.license.or(self.license.take());
        self.authors.append(&mut other.authors);
        self.documentation = other.documentation.or(self.documentation.take());
        self.lib = other.lib.or(self.lib.take());
        self.readme = other.readme.or(self.readme.take());
        self.wordmark = other.wordmark.or(self.wordmark.take());
        self.badges.append(&mut other.badges);
        self.cargo_toml = other.cargo_toml.or(self.cargo_toml.take());
        self.disabled.extend(other.disabled);
        self.lints.merge_with(other.lints);

        for (id, vars) in other.lint {
            self.lint.entry(id).or_default().merge_with(vars);
        }
        // NB: A later layer's `badges` overrides what earlier layers said
        // about the same badge in `lib_badges` and `readme_badges`, just as it
        // would if the layers were resolved one after another.
        for id in other.select_badges.ids() {
            self.lib_badges.remove(id);
            self.readme_badges.remove(id);
        }

        self.select_badges.merge_with(other.select_badges);
        self.lib_badges.merge_with(other.lib_badges);
        self.readme_badges.merge_with(other.readme_badges);
        self.version.extend(other.version);
        self.version_group.extend(other.version_group);
        self.upgrade.merge_with(other.upgrade);
        self.package.merge_with(other.package);
        self.actions.merge_with(other.actions);
        self.build.merge_with(other.build);
        self.deploy.merge_with(other.deploy);
        self.install.merge_with(other.install);

        for (name, config) in other.crates {
            self.crates.entry(name).or_default().merge_with(config);
        }

        self.variables.merge_with(other.variables);
        self.table.merge_with(other.table);
    }

    /// Test if this repo wants the specified lib badge.
    pub(crate) fn wants_lib_badge(&self, b: &ConfigBadge, enabled: bool) -> bool {
        let Some(id) = &b.id else {
            return enabled;
        };

        let enabled = self.select_badges.is_enabled(id, enabled);
        self.lib_badges.is_enabled(id, enabled)
    }

    /// Test if this repo wants the specified readme badge.
    pub(crate) fn wants_readme_badge(&self, b: &ConfigBadge, enabled: bool) -> bool {
        let Some(id) = &b.id else {
            return enabled;
        };

        let enabled = self.select_badges.is_enabled(id, enabled);
        self.readme_badges.is_enabled(id, enabled)
    }
}

/// The settings of a `[crate.<name>]` table.
#[derive(Default, Debug, Clone)]
pub(crate) struct CrateConfig {
    /// Whether the crate is named by configuration of its own project, rather
    /// than only by global settings which apply to any number of projects.
    pub(crate) expected: bool,
    /// The settings, of which only those allowed by [`CrateKey::of`] are set.
    pub(crate) config: RepoConfig,
}

impl CrateConfig {
    fn merge_with(&mut self, other: Self) {
        self.expected |= other.expected;
        self.config.merge_with(other.config);
    }
}

/// Where a key of the top level can be used in a `[crate.<name>]` table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CrateKey {
    /// It can be set for a crate.
    Allowed,
    /// It only makes sense for a whole repo.
    RepoOnly,
}

impl CrateKey {
    /// Classify a key, which is `None` if there is no such key at all.
    fn of(key: &str) -> Option<Self> {
        match key {
            "license" | "authors" | "documentation" | "lib" | "readme" | "wordmark" | "badge"
            | "badges" | "lib_badges" | "readme_badges" | "variables" | "disabled" | "lints"
            | "lint" | "version" => Some(Self::Allowed),
            "name" | "alias" | "url" | "os" | "groups" | "auto_groups" | "branch" | "workflows"
            | "cargo_toml" | "version_group" | "upgrade" | "package" | "actions" | "build"
            | "deploy" | "install" | "crate" | "repo" => Some(Self::RepoOnly),
            _ => None,
        }
    }
}

/// A workflow configuration.
#[derive(Default, Debug, Clone)]
pub(crate) struct PartialWorkflowConfig {
    /// Workflow template.
    pub(crate) template: Option<Template>,
    /// The expected name of the workflow.
    pub(crate) name: Option<String>,
    /// Eanbled workflow features.
    pub(crate) features: HashSet<WorkflowFeature>,
    /// Branch that the workflow should trigger on.
    pub(crate) branch: Option<String>,
    /// If the workflow config is disabled.
    pub(crate) disable: Option<bool>,
}

impl PartialWorkflowConfig {
    fn merge_with(&mut self, other: Self) {
        self.template = other.template.or(self.template.take());
        self.name = other.name.or(self.name.take());
        self.features.extend(other.features);
        self.branch = other.branch.or(self.branch.take());
        self.disable = other.disable.or(self.disable.take());
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum WorkflowFeature {
    ScheduleRandomWeekly,
}

impl FromStr for WorkflowFeature {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "schedule-random-weekly" => Ok(WorkflowFeature::ScheduleRandomWeekly),
            other => Err(Message::UnknownWorkflowFeature {
                feature: other.to_owned(),
            }
            .into()),
        }
    }
}

/// A workflow configuration.
#[derive(Default, Debug, Clone)]
pub(crate) struct WorkflowConfig {
    /// The expected name of the workflow.
    pub(crate) name: Option<String>,
    /// Features enabled in workflow configuration.
    pub(crate) features: HashSet<WorkflowFeature>,
    /// Branch that the workflow should trigger on.
    pub(crate) branch: Option<String>,
    /// If the workflow configuration is disabled.
    pub(crate) disable: bool,
}

/// A badge configuration.
pub(crate) enum Id {
    /// An enabled badge.
    Enabled(String),
    /// A disabled badge.
    Disabled(String),
}

impl FromStr for Id {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let mut chars = s.chars();

        match (chars.next(), chars.as_str()) {
            (Some('-'), rest) if !rest.is_empty() => Ok(Id::Disabled(rest.to_owned())),
            (Some('+'), rest) if !rest.is_empty() => Ok(Id::Enabled(rest.to_owned())),
            (Some('-' | '+'), "") => Err(Message::MissingIdAfterSign.into()),
            _ => Err(Message::MissingIdSign { id: s.to_owned() }.into()),
        }
    }
}

/// The value of the `badges` key.
enum Badges {
    /// Badge definitions, the older spelling of `[[badge]]`.
    Definitions(Vec<ConfigBadge>),
    /// A selection of badges, applied before `lib_badges` and `readme_badges`.
    Selection(IdSet),
}

/// Set of identifers.
#[derive(Debug, Default, Clone)]
pub(crate) struct IdSet {
    /// Explicit allowlist for badges to enabled which are already disabled.
    enabled: HashSet<String>,
    /// Explicit blocklist for badges to enabled.
    disabled: HashSet<String>,
}

impl IdSet {
    /// Merge with another set, where the other set takes priority for any id
    /// it mentions.
    pub(crate) fn merge_with(&mut self, other: Self) {
        for id in other.enabled {
            self.disabled.remove(&id);
            self.enabled.insert(id);
        }

        for id in other.disabled {
            self.enabled.remove(&id);
            self.disabled.insert(id);
        }
    }

    /// Forget anything said about the given id.
    pub(crate) fn remove(&mut self, id: &str) {
        self.enabled.remove(id);
        self.disabled.remove(id);
    }

    /// Iterate over every id mentioned in the set.
    pub(crate) fn ids(&self) -> impl Iterator<Item = &str> {
        self.enabled
            .iter()
            .chain(&self.disabled)
            .map(String::as_str)
    }

    /// Test if an id is enabled.
    pub(crate) fn is_enabled(&self, id: &str, enabled: bool) -> bool {
        if enabled {
            !self.disabled.contains(id)
        } else {
            self.enabled.contains(id)
        }
    }
}

impl FromIterator<Id> for IdSet {
    #[inline]
    fn from_iter<T: IntoIterator<Item = Id>>(iter: T) -> Self {
        let mut enabled = HashSet::new();
        let mut disabled = HashSet::new();

        for badge in iter {
            match badge {
                Id::Enabled(badge) => {
                    disabled.remove(&badge);
                    enabled.insert(badge);
                }
                Id::Disabled(badge) => {
                    enabled.remove(&badge);
                    disabled.insert(badge);
                }
            }
        }

        Self { enabled, disabled }
    }
}

pub(crate) struct Config<'a> {
    pub(crate) base: RepoConfig,
    pub(crate) repos: BTreeMap<RelativePathBuf, RepoConfig>,
    pub(crate) defaults: &'a Table,
    pub(crate) lint_overrides: IdSet,
    /// The outdated configuration files of the project, which does not include
    /// the global configuration.
    pub(crate) outdated: Vec<RelativePathBuf>,
}

impl Config<'_> {
    /// Get the branch for the given repo.
    pub(crate) fn branch(&self, repo: &Repo) -> Option<&str> {
        let branch = self.get_all(repo, |c| c.branch.as_ref()).last()?;
        Some(branch)
    }

    /// A workflow configuration.
    pub(crate) fn workflows(&self, repo: &RepoRef) -> Result<BTreeMap<String, WorkflowConfig>> {
        let ids = self.get_all(repo, |c| {
            c.filesystem_workflows.iter().chain(c.workflows.keys())
        });

        let mut out = BTreeMap::new();

        for id in ids {
            if out.contains_key(id) {
                continue;
            }

            let mut config = PartialWorkflowConfig::default();

            for repo in self.repos(repo) {
                if let Some(branch) = &repo.branch {
                    config.branch = Some(branch.clone());
                }

                if let Some(c) = repo.workflows.get(id) {
                    config.merge_with(c.clone());
                }
            }

            out.insert(
                id.to_owned(),
                WorkflowConfig {
                    name: config.name,
                    features: config.features,
                    branch: config.branch,
                    disable: config.disable.unwrap_or_default(),
                },
            );
        }

        Ok(out)
    }

    /// Generate a default workflow.
    pub(crate) fn workflow(
        &self,
        repo: &RepoRef,
        id: &str,
        params: RepoParams<'_>,
    ) -> Result<Option<String>> {
        for repo in self.repos(repo).rev() {
            if let Some(template) = repo.workflows.get(id).and_then(|r| r.template.as_ref()) {
                return Ok(Some(template.render(&params)?));
            }
        }

        Ok(None)
    }

    /// Get the documentation template of the given repo.
    pub(crate) fn documentation(&self, repo: &Repo) -> Option<&Template> {
        self.repos(repo)
            .rev()
            .flat_map(|r| r.documentation.as_ref())
            .next()
    }

    /// Get the documentation template which is set for the crate itself.
    pub(crate) fn crate_documentation(&self, repo: &RepoRef, krate: &str) -> Option<&Template> {
        self.crate_tables(repo, krate)
            .rev()
            .find_map(|r| r.documentation.as_ref())
    }

    /// Get the license of the given crate.
    pub(crate) fn license(&self, repo: &RepoRef, krate: &str) -> &str {
        self.crate_layers(repo, krate)
            .rev()
            .flat_map(|r| r.license.as_deref())
            .next()
            .unwrap_or(DEFAULT_LICENSE)
    }

    /// Get supported operating systems.
    pub(crate) fn os(&self, repo: &Repo) -> BTreeSet<&Os> {
        self.repos(repo).flat_map(|r| &r.os).collect()
    }

    /// Get the authors of the given crate.
    pub(crate) fn authors(&self, repo: &RepoRef, krate: &str) -> Vec<String> {
        self.crate_layers(repo, krate)
            .flat_map(|r| &r.authors)
            .cloned()
            .collect()
    }

    /// Get the variables of the given repo, without those of single crates.
    pub(crate) fn variables(&self, repo: &RepoRef) -> Table {
        self.merge_variables(self.repos(repo))
    }

    /// Get the variables of the given crate.
    pub(crate) fn crate_variables(&self, repo: &RepoRef, krate: &str) -> Table {
        self.merge_variables(self.crate_layers(repo, krate))
    }

    fn merge_variables<'a>(&self, layers: impl Iterator<Item = &'a RepoConfig>) -> Table {
        let mut variables = self.defaults.clone();

        for layer in layers {
            let mut current = layer.variables.clone();

            if let Some(branch) = &layer.branch {
                current.insert(String::from("branch"), Value::String(branch.to_owned()));
            }

            variables.merge_with(current);
        }

        variables
    }

    /// The settings which apply to the given repo, with every layer of
    /// configuration merged as written.
    pub(crate) fn effective(&self, repo: &RepoRef) -> Table {
        let mut table = Table::new();

        for repo in self.repos(repo) {
            table.merge_with(repo.table.clone());
        }

        table
    }

    /// Check if we should automatically include binaries.
    pub(crate) fn package_binaries(&self, repo: &RepoRef) -> Binaries {
        let mut binaries = Binaries::default();

        for repo in self.repos(repo) {
            binaries.merge_with(repo.package.binaries.clone());
        }

        binaries
    }

    /// Get all rpm files.
    pub(crate) fn package_files(&self, repo: &RepoRef) -> Vec<&PackageFile> {
        self.repos(repo).flat_map(|r| &r.package.files).collect()
    }

    /// Get the deployment configuration for the given repo.
    pub(crate) fn deploy(&self, repo: &RepoRef) -> Deploy {
        let mut deploy = Deploy::default();

        for repo in self.repos(repo) {
            deploy.merge_with(repo.deploy.clone());
        }

        deploy
    }

    /// Get the install configuration for the given repo.
    pub(crate) fn install(&self, repo: &RepoRef) -> Deploy {
        let mut install = Deploy::default();

        for repo in self.repos(repo) {
            install.merge_with(repo.install.clone());
        }

        install
    }

    /// Get the build configuration for the given repo, which is shared by
    /// installs and deployments.
    pub(crate) fn build(&self, repo: &RepoRef) -> Build {
        let mut build = Build::default();

        for repo in self.repos(repo) {
            build.merge_with(repo.build.clone());
        }

        build
    }

    /// Get all denied actions.
    pub(crate) fn action_deny(&self, repo: &RepoRef) -> Vec<&DenyAction> {
        self.repos(repo).flat_map(|r| &r.actions.deny).collect()
    }

    /// Get all latest actions.
    pub(crate) fn action_latest(&self, repo: &RepoRef) -> Vec<&LatestAction> {
        self.repos(repo).flat_map(|r| &r.actions.latest).collect()
    }

    /// Get all elements corresponding to the given field.
    pub(crate) fn get_all<'a, O: 'a, I>(
        &'a self,
        repo: &RepoRef,
        mut get: impl FnMut(&'a RepoConfig) -> I,
    ) -> impl Iterator<Item = &'a O>
    where
        I: IntoIterator<Item = &'a O>,
    {
        let a = get(&self.base).into_iter();
        a.chain(self.repos.get(repo.path()).into_iter().flat_map(get))
    }

    fn badges<'a>(
        &'a self,
        repo: &RepoRef,
        krate: &str,
        filter: impl Fn(&RepoConfig, &ConfigBadge, bool) -> bool,
    ) -> impl Iterator<Item = &'a ConfigBadge> {
        let layers = self.crate_layers(repo, krate).collect::<Vec<_>>();

        self.crate_layers(repo, krate)
            .flat_map(|layer| &layer.badges)
            .filter(move |b| {
                layers
                    .iter()
                    .fold(b.enabled, |enabled, layer| filter(layer, b, enabled))
            })
    }

    /// Iterator over lib badges for the given crate.
    pub(crate) fn lib_badges<'a>(
        &'a self,
        repo: &RepoRef,
        krate: &str,
    ) -> impl Iterator<Item = &'a ConfigBadge> {
        self.badges(repo, krate, RepoConfig::wants_lib_badge)
    }

    /// Iterator over readme badges for the given crate.
    pub(crate) fn readme_badges<'a>(
        &'a self,
        repo: &RepoRef,
        krate: &str,
    ) -> impl Iterator<Item = &'a ConfigBadge> {
        self.badges(repo, krate, RepoConfig::wants_readme_badge)
    }

    /// Get the header for the given crate.
    pub(crate) fn lib(&self, repo: &RepoRef, krate: &str) -> Option<&Template> {
        self.crate_layers(repo, krate)
            .rev()
            .find_map(|r| r.lib.as_ref())
    }

    /// Get readme template for the given crate.
    pub(crate) fn readme(&self, repo: &RepoRef, krate: &str) -> Option<&Template> {
        self.crate_layers(repo, krate)
            .rev()
            .find_map(|r| r.readme.as_ref())
    }

    /// Get the wordmark for the given repo.
    pub(crate) fn wordmark(&self, repo: &RepoRef) -> Option<&ConfigWordmark> {
        self.repos(repo)
            .rev()
            .flat_map(|r| r.wordmark.as_ref())
            .next()
    }

    /// Get the wordmark which is set for the crate itself.
    pub(crate) fn crate_wordmark(&self, repo: &RepoRef, krate: &str) -> Option<&ConfigWordmark> {
        self.crate_tables(repo, krate)
            .rev()
            .find_map(|r| r.wordmark.as_ref())
    }

    /// Get crate for the given repo.
    pub(crate) fn name<'a>(&'a self, repo: &RepoRef) -> Option<&'a str> {
        self.repos(repo)
            .rev()
            .flat_map(|r| r.name.as_deref())
            .next()
    }

    /// Get the name used to select the given repo with `-n`/`--repo-name`.
    ///
    /// This is the `alias` key if set, else the `name` key, else the last
    /// component of the repo's directory, which is the last component of
    /// `root` for the repo at the root itself.
    pub(crate) fn selection_name<'a>(
        &'a self,
        fs: &Filesystem,
        root: &Path,
        path: &RelativePath,
    ) -> Option<Cow<'a, str>> {
        let layers = self.repos_at(path).rev();

        if let Some(alias) = layers.clone().flat_map(|r| r.alias.as_deref()).next() {
            return Some(Cow::Borrowed(alias));
        }

        if let Some(name) = layers.flat_map(|r| r.name.as_deref()).next() {
            return Some(Cow::Borrowed(name));
        }

        let path = path.normalize();

        if let Some(name) = path.file_name() {
            return Some(Cow::Owned(name.to_owned()));
        }

        let root = fs.canonicalize(root).ok()?;
        Some(Cow::Owned(root.file_name()?.to_str()?.to_owned()))
    }

    /// Get Cargo.toml path for the given repo.
    pub(crate) fn cargo_toml<'a>(&'a self, repo: &RepoRef) -> Option<&'a RelativePath> {
        self.repos(repo)
            .rev()
            .flat_map(|r| r.cargo_toml.as_deref())
            .next()
    }

    /// Get the path of the primary `Cargo.toml` of the given repo, relative to
    /// the root.
    pub(crate) fn manifest_path(&self, repo: &RepoRef) -> RelativePathBuf {
        let cargo_toml = self.cargo_toml(repo);
        repo.path()
            .join(cargo_toml.unwrap_or(RelativePath::new(CARGO_TOML)))
    }

    /// Test if the given repo is in a group, either through `groups` or
    /// automatically.
    pub(crate) fn in_group(
        &self,
        fs: &Filesystem,
        paths: Paths<'_>,
        repo: &RepoRef,
        group: &str,
    ) -> bool {
        if self.repos(repo).any(|r| r.groups.contains(group)) {
            return true;
        }

        let auto_groups = self.repos(repo).rev().find_map(|r| r.auto_groups);

        group == RUST_GROUP
            && auto_groups.unwrap_or(true)
            && fs.is_file(paths.to_path(self.manifest_path(repo)))
    }

    /// Get the names of all groups, including automatic ones.
    pub(crate) fn groups(&self) -> BTreeSet<&str> {
        [&self.base]
            .into_iter()
            .chain(self.repos.values())
            .flat_map(|r| r.groups.iter().map(String::as_str))
            .chain([RUST_GROUP])
            .collect()
    }

    /// Test if a named lint is enabled for the given repo.
    pub(crate) fn is_enabled(&self, repo: &RepoRef, lint: &str) -> bool {
        self.is_enabled_in(self.repos(repo), lint)
    }

    /// Test if a named lint is enabled for the given crate.
    pub(crate) fn is_crate_enabled(&self, repo: &RepoRef, krate: &str, lint: &str) -> bool {
        self.is_enabled_in(self.crate_layers(repo, krate), lint)
    }

    fn is_enabled_in<'a>(&self, layers: impl Iterator<Item = &'a RepoConfig>, lint: &str) -> bool {
        let mut enabled = crate::lints::get(lint).is_none_or(|l| l.default_enabled);

        for layer in layers {
            if layer.disabled.contains(lint) {
                enabled = false;
            }

            enabled = layer.lints.is_enabled(lint, enabled);
        }

        self.lint_overrides.is_enabled(lint, enabled)
    }

    /// Test if a named lint is enabled for what is not part of any repo.
    pub(crate) fn is_base_enabled(&self, lint: &str) -> bool {
        let enabled = crate::lints::get(lint).is_none_or(|l| l.default_enabled)
            && !self.base.disabled.contains(lint);

        let enabled = self.base.lints.is_enabled(lint, enabled);
        self.lint_overrides.is_enabled(lint, enabled)
    }

    /// Apply ad-hoc lint overrides (`id`, `+id`, or `-id`) from CLI flags.
    pub(crate) fn apply_lint_overrides(&mut self, overrides: &[String]) -> Result<()> {
        let mut parsed = Vec::with_capacity(overrides.len());

        for raw in overrides {
            let (enabled, name) = if let Some(name) = raw.strip_prefix('+') {
                (true, name)
            } else if let Some(name) = raw.strip_prefix('-') {
                (false, name)
            } else {
                (true, raw.as_str())
            };

            if crate::lints::get(name).is_none() {
                return Err(Message::UnknownLint {
                    name: name.to_owned(),
                }
                .into());
            }

            parsed.push(if enabled {
                Id::Enabled(name.to_owned())
            } else {
                Id::Disabled(name.to_owned())
            });
        }

        self.lint_overrides.merge_with(parsed.into_iter().collect());
        Ok(())
    }

    /// Get a variable configured under `[lint.<id>]` for the given repo.
    pub(crate) fn lint_var(&self, repo: &RepoRef, id: &str, key: &str) -> Option<&Value> {
        self.repos(repo)
            .rev()
            .find_map(|r| r.lint.get(id)?.get(key))
    }

    /// Get a string variable configured under `[lint.<id>]` for the given repo.
    pub(crate) fn lint_str(&self, repo: &RepoRef, id: &str, key: &str) -> Option<&str> {
        self.lint_var(repo, id, key)?.as_str()
    }

    /// Get a string variable configured under `[lint.<id>]` for the given crate.
    pub(crate) fn crate_lint_str(
        &self,
        repo: &RepoRef,
        krate: &str,
        id: &str,
        key: &str,
    ) -> Option<&str> {
        self.crate_layers(repo, krate)
            .rev()
            .find_map(|r| r.lint.get(id)?.get(key))?
            .as_str()
    }

    /// Get a string list variable configured under `[lint.<id>]` for the given repo.
    pub(crate) fn lint_string_list(&self, repo: &RepoRef, id: &str, key: &str) -> Vec<String> {
        self.lint_var(repo, id, key)
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Get the version replacements of the given crate.
    pub(crate) fn version<'a>(&'a self, repo: &RepoRef, krate: &str) -> Vec<&'a Replacement> {
        self.crate_layers(repo, krate)
            .flat_map(|r| &r.version)
            .collect()
    }

    /// Get groups of crates which should be versioned together.
    pub(crate) fn version_groups<'a>(&'a self, repo: &RepoRef) -> Vec<&'a VersionGroup> {
        self.repos(repo).flat_map(|r| &r.version_group).collect()
    }

    /// Get crate for the given repo.
    pub(crate) fn upgrade(&self, repo: &RepoRef) -> Upgrade {
        let mut upgrade = Upgrade::default();

        for u in self.repos(repo).rev().map(|r| &r.upgrade) {
            upgrade.merge_with(u.clone());
        }

        upgrade
    }

    fn repos<'a>(&'a self, repo: &RepoRef) -> impl DoubleEndedIterator<Item = &'a RepoConfig> {
        self.repos_at(repo.path())
    }

    /// The layers which apply to a crate: those of its repo, followed by the
    /// settings for the crate itself in the same order.
    fn crate_layers<'a>(
        &'a self,
        repo: &RepoRef,
        krate: &str,
    ) -> impl DoubleEndedIterator<Item = &'a RepoConfig> {
        self.repos(repo).chain(self.crate_tables(repo, krate))
    }

    /// The settings for the crate itself, without those of its repo.
    fn crate_tables<'a>(
        &'a self,
        repo: &RepoRef,
        krate: &str,
    ) -> impl DoubleEndedIterator<Item = &'a RepoConfig> {
        self.repos(repo)
            .filter_map(move |r| Some(&r.crates.get(krate)?.config))
    }

    /// Get the crates which the configuration of the given repo has settings
    /// for, but which are not among its `known` crates.
    ///
    /// Settings which apply to several repos are left out, since a crate they
    /// name can be in any one of them.
    pub(crate) fn unknown_crates(&self, repo: &RepoRef, known: &BTreeSet<&str>) -> BTreeSet<&str> {
        let is_root = |path: &RelativePath| path.normalize().as_str().is_empty();

        let base = (is_root(repo.path()) && self.repos.keys().all(|path| is_root(path)))
            .then_some(&self.base);

        base.into_iter()
            .chain(self.repos.get(repo.path()))
            .flat_map(|r| &r.crates)
            .filter(|(name, krate)| krate.expected && !known.contains(name.as_str()))
            .map(|(name, _)| name.as_str())
            .collect()
    }

    fn repos_at<'a>(
        &'a self,
        path: &RelativePath,
    ) -> impl DoubleEndedIterator<Item = &'a RepoConfig> + Clone {
        [&self.base].into_iter().chain(self.repos.get(path))
    }
}

/// A wordmark configuration, rendered above the badges.
#[derive(Debug, Clone)]
pub(crate) struct ConfigWordmark {
    markdown: Template,
    html: Template,
}

impl ConfigWordmark {
    pub(crate) fn markdown(&self, params: &RepoParams<'_>) -> Result<String> {
        self.markdown.render(params)
    }

    pub(crate) fn html(&self, params: &RepoParams<'_>) -> Result<String> {
        self.html.render(params)
    }
}

#[derive(Debug, Clone)]
pub(crate) struct ConfigBadge {
    pub(crate) id: Option<String>,
    enabled: bool,
    /// Condition under which the badge is included.
    condition: Option<Condition>,
    markdown: Option<Template>,
    html: Option<Template>,
}

impl ConfigBadge {
    /// Test if the condition of the badge holds, if it has one.
    pub(crate) fn applies(&self, params: &RepoParams<'_>) -> Result<bool> {
        match &self.condition {
            Some(condition) => condition.test(params),
            None => Ok(true),
        }
    }

    pub(crate) fn markdown(&self, params: &RepoParams<'_>) -> Result<Option<String>> {
        let Some(template) = self.markdown.as_ref() else {
            return Ok(None);
        };

        Ok(Some(template.render(params)?))
    }

    pub(crate) fn html(&self, params: &RepoParams<'_>) -> Result<Option<String>> {
        let Some(template) = self.html.as_ref() else {
            return Ok(None);
        };

        Ok(Some(template.render(params)?))
    }
}

/// The state of a configuration file which was looked for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SourceState {
    /// The file was read and parsed.
    Loaded,
    /// The file does not exist.
    Missing,
    /// The file could not be read or is not valid TOML.
    Invalid,
}

/// A configuration file which was looked for while loading configuration, in
/// the order they were looked for.
#[derive(Debug, Clone)]
pub(crate) struct ConfigSource {
    /// The directory, relative to the root, which the file configures. This is
    /// empty for the root `Kick.toml` and the repo path for a repo's own.
    pub(crate) dir: RelativePathBuf,
    /// The path of the file, relative to the root.
    pub(crate) config_path: RelativePathBuf,
    /// The path the file was read from, which accounts for worktree redirects.
    pub(crate) path: PathBuf,
    /// The state of the file.
    pub(crate) state: SourceState,
    /// The version of the file, if it could be loaded.
    pub(crate) version: ManifestVersion,
    /// The top-level keys the file sets, except for `repo`. Those of a
    /// `[crate.<name>]` table are listed as `crate.<name>.<key>`.
    pub(crate) keys: Vec<String>,
    /// The `[repo."<path>"]` sections the file declares.
    pub(crate) repos: Vec<SourceRepo>,
    /// The projects which the `discover` entries of the file find. Inside of a
    /// project, only the ones which are repos of it.
    pub(crate) discovered: Vec<SourceDiscovered>,
    /// Errors raised while loading the file, which is the case when it cannot
    /// be read or is not valid TOML. These fail commands.
    pub(crate) errors: Vec<String>,
    /// Problems with the settings of the file, which are ignored.
    pub(crate) warnings: Vec<String>,
    /// Whether this is the user-global configuration, which is the least
    /// specific layer even though it is loaded last.
    pub(crate) global: bool,
    /// The configuration repo under `repos.d/` the file belongs to, if it is a
    /// global configuration file of one.
    pub(crate) config_repo: Option<global::ConfigRepo>,
}

impl ConfigSource {
    /// Test if there is a later version the file can be updated to.
    pub(crate) fn is_outdated(&self) -> bool {
        // NB: Without any settings there is nothing to interpret differently.
        self.state == SourceState::Loaded
            && self.version.is_outdated()
            && !(self.keys.is_empty() && self.repos.is_empty())
    }
}

/// A `[repo."<path>"]` section of a configuration file.
#[derive(Debug, Clone)]
pub(crate) struct SourceRepo {
    /// The key of the section as written.
    pub(crate) key: String,
    /// The key of the section, or the path relative to the root it resolves
    /// to for a section of the global configuration which is used.
    pub(crate) path: RelativePathBuf,
    /// The keys the section sets.
    pub(crate) keys: Vec<String>,
    /// Whether the section is ignored, which is the case for a section of the
    /// global configuration inside of a project which matches none of its
    /// repos.
    pub(crate) ignored: bool,
}

/// A project found by a global configuration file through `discover`.
#[derive(Debug, Clone)]
pub(crate) struct SourceDiscovered {
    /// The entry which found the project, as written.
    pub(crate) entry: String,
    /// The directory of the project.
    pub(crate) dir: PathBuf,
    /// The path of the project relative to the root, or the key of the project
    /// repo it is.
    pub(crate) path: RelativePathBuf,
    /// Whether a `[repo."<key>"]` section names the project, which then decides
    /// which configuration applies to it.
    pub(crate) has_section: bool,
}

/// Describe the configuration files which were looked for, in load order, one
/// per line, followed by the `[repo."<path>"]` sections each declares and the
/// projects it discovers.
pub(crate) fn describe_sources(sources: &[ConfigSource]) -> String {
    use std::fmt::Write;

    let mut out = String::new();

    for source in sources {
        let state = match source.state {
            SourceState::Loaded => "loaded",
            SourceState::Missing => "missing",
            SourceState::Invalid => "invalid",
        };

        let layer = if source.global { "global " } else { "" };

        let repo = match &source.config_repo {
            Some(repo) => format!(", {repo}"),
            None => String::new(),
        };

        _ = writeln!(
            out,
            "config: {layer}{} ({state}{repo})",
            source.path.tilde()
        );

        for repo in &source.repos {
            let applied = if repo.ignored { "ignored" } else { "applied" };
            _ = writeln!(out, "config:   [repo.\"{}\"] {applied}", repo.key);
        }

        for discovered in &source.discovered {
            let section = if discovered.has_section {
                " (has a [repo] section)"
            } else {
                ""
            };

            _ = writeln!(
                out,
                "config:   discover = [\"{}\"] found {}{section}",
                discovered.entry,
                discovered.dir.tilde()
            );
        }
    }

    out
}

/// Configuration loaded with [`load_all`], which keeps going past errors.
pub(crate) struct Loaded<'a> {
    /// The configuration which was loaded. Files which failed to load and
    /// settings with problems are left out of it.
    pub(crate) config: Config<'a>,
    /// Every configuration file which was looked for, in load order.
    pub(crate) sources: Vec<ConfigSource>,
    /// Configuration files which could not be read or are not valid TOML,
    /// which fail commands since what they configure would be missing.
    pub(crate) errors: Vec<Error>,
    /// Problems with individual settings, such as unsupported keys or values
    /// of the wrong type. The settings are ignored and the rest of the
    /// configuration is loaded.
    pub(crate) warnings: Vec<Error>,
    /// What to warn about besides that, where nothing is ignored.
    pub(crate) notices: Vec<Error>,
}

/// Context used when parsing configuration.
struct Cx<'a> {
    fs: &'a Filesystem,
    paths: Paths<'a>,
    current: RelativePathBuf,
    config_path: RelativePathBuf,
    keys: Keys,
    templating: &'a Templating,
    /// The version of the configuration file being loaded.
    version: Cell<ManifestVersion>,
    /// Whether a `[crate.<name>]` table is being loaded.
    in_crate: Cell<bool>,
    /// Configuration files which could not be loaded.
    errors: RefCell<Vec<Error>>,
    /// Problems with settings, which are skipped.
    warnings: RefCell<Vec<Error>>,
    /// Warnings about settings which are not skipped.
    notices: RefCell<Vec<Error>>,
    sources: RefCell<Vec<ConfigSource>>,
    /// The layer of the global configuration being loaded, if any.
    global: Option<Global>,
    /// The home directory, which a leading `~` in path-valued settings
    /// expands to.
    home: Option<PathBuf>,
}

impl<'a> Cx<'a> {
    fn new(
        fs: &'a Filesystem,
        paths: Paths<'a>,
        current: &RelativePath,
        templating: &'a Templating,
    ) -> Self {
        Self {
            fs,
            paths,
            current: current.to_owned(),
            config_path: current.join_normalized(KICK_TOML),
            keys: Keys::default(),
            templating,
            version: Cell::new(ManifestVersion::default()),
            in_crate: Cell::new(false),
            errors: RefCell::new(Vec::new()),
            warnings: RefCell::new(Vec::new()),
            notices: RefCell::new(Vec::new()),
            sources: RefCell::new(Vec::new()),
            global: None,
            home: None,
        }
    }

    /// Interpolate `~` and environment variables in a path-valued setting.
    fn interpolate_path(&self, value: &str) -> Result<PathBuf, ErrorMarker> {
        let home = match &self.global {
            Some(global) => Some(global.home.as_path()),
            None => self.home.as_deref(),
        };

        interpolate::path(value, home, interpolate::env)
            .map_err(|error| self.capture(format_args!("in `{value}`: {error}")))
    }

    /// The directory of the configuration file being loaded, which relative
    /// paths in it are resolved against.
    fn base_dir(&self) -> PathBuf {
        match &self.global {
            Some(global) => global.dir().to_owned(),
            None => self.current.to_path(self.paths.root),
        }
    }

    /// Resolve the key of a `[repo."<key>"]` section, interpolating `~` and
    /// environment variables in it.
    ///
    /// The returned path is relative to the directory of the configuration
    /// file, or to the root for the global configuration. A key which
    /// resolves to an absolute path is made relative to it.
    fn repo_key(&self, key: &str) -> Result<RelativePathBuf, ErrorMarker> {
        if let Some(global) = &self.global {
            // NB: Inside of a project the keys of the global configuration
            // are matched against its repos once they are loaded.
            if !global.provides_repos {
                return Ok(RelativePathBuf::from(key));
            }

            return global
                .repo_path(self.paths.root, key)
                .map_err(|error| self.capture(format_args!("in `{key}`: {error}")));
        }

        let base = self.base_dir();
        let path = self.interpolate_path(key)?;

        let path = if path.is_absolute() {
            let path = global::normalize(&self.base_dir().join(path));
            global::relative_to(self.fs, &base, &path)
        } else {
            RelativePathBuf::from_path(&path).map_err(|error| {
                self.capture(format_args!("in `{key}`: {}: {error}", path.tilde()))
            })?
        };

        // A project's own configuration would otherwise be read again as the
        // configuration of the repo, which fails confusingly.
        if self.current.join(&path).normalize().as_str().is_empty() {
            return Err(self.capture(format_args!(
                "[repo.\"{key}\"] resolves to the project root, which cannot be declared as one of its own repos (remove the key)"
            )));
        }

        Ok(path)
    }

    /// The path of the configuration file being loaded.
    fn config_file(&self) -> PathBuf {
        match &self.global {
            Some(global) => global.path.clone(),
            None => self.paths.to_path(&self.config_path),
        }
    }

    /// Load the settings in the root of the kick config, recording it as a
    /// source.
    fn config(&self) -> Result<Option<Table>, ErrorMarker> {
        self.sources.borrow_mut().push(ConfigSource {
            dir: self.current.clone(),
            config_path: self.config_path.clone(),
            path: self.config_file(),
            state: SourceState::Invalid,
            version: ManifestVersion::default(),
            keys: Vec::new(),
            repos: Vec::new(),
            discovered: Vec::new(),
            errors: Vec::new(),
            warnings: Vec::new(),
            global: self.global.is_some(),
            config_repo: self.global.as_ref().and_then(|g| g.repo.clone()),
        });

        self.version.set(ManifestVersion::default());
        let value = self.read_config();

        if let Some(source) = self.sources.borrow_mut().last_mut() {
            match &value {
                Ok(Some(value)) => {
                    source.state = SourceState::Loaded;
                    source.version = self.version.get();
                    (source.keys, source.repos) = top_level_keys(value);

                    // The priority of a configuration repo orders it, it
                    // configures nothing.
                    if self.global.as_ref().is_some_and(|g| g.repo_root()) {
                        source.keys.retain(|k| k != global::PRIORITY);
                    }

                    // Repos declared in the global configuration are shown
                    // by the path they resolve to.
                    if let Some(global) = &self.global {
                        for repo in &mut source.repos {
                            repo.ignored = !global.provides_repos;

                            if !global.provides_repos {
                                continue;
                            }

                            // NB: Errors are reported when the repo is loaded.
                            if let Ok(resolved) =
                                global.repo_path(self.paths.root, repo.path.as_str())
                            {
                                repo.path = resolved;
                            }
                        }
                    }
                }
                Ok(None) => {
                    source.state = SourceState::Missing;
                }
                Err(..) => {}
            }
        }

        value
    }

    /// Read the configuration file being loaded, and set the version to the
    /// one it has.
    fn read_config(&self) -> Result<Option<Table>, ErrorMarker> {
        let string = match &self.global {
            Some(global) => match self.fs.read_to_string(&global.path) {
                Ok(string) => Some(string),
                Err(e) if e.kind() == io::ErrorKind::NotFound => None,
                Err(e) => {
                    return Err(self.fatal(format_args!("reading {}: {e}", global.path.tilde())));
                }
            },
            None => self
                .paths
                .read_to_string(self.fs, &self.config_path)
                .map_err(|error| self.fatal(error))?,
        };

        let Some(string) = string else {
            return Ok(None);
        };

        let doc = manifest::parse(&string).map_err(|error| self.fatal(error))?;

        match ManifestVersion::of(&doc) {
            Ok(version) => self.version.set(version),
            Err(error) => {
                self.keys.field(manifest::VERSION_KEY);
                let marker = self.fatal(error);
                self.keys.pop();
                return Err(marker);
            }
        }

        let root = manifest::root(&doc).map_err(|error| self.fatal(error))?;
        Ok(Some(root))
    }

    fn map<E>(&self) -> impl FnOnce(E) -> ErrorMarker
    where
        E: fmt::Display,
    {
        move |error| self.capture(error)
    }

    /// Record a problem with the setting being loaded, which is skipped.
    fn capture(&self, error: impl fmt::Display) -> ErrorMarker {
        self.record(error, false)
    }

    /// Record that the configuration file being loaded could not be read or
    /// parsed, which fails commands.
    fn fatal(&self, error: impl fmt::Display) -> ErrorMarker {
        self.record(error, true)
    }

    fn record(&self, error: impl fmt::Display, fatal: bool) -> ErrorMarker {
        if let Some(source) = self
            .sources
            .borrow_mut()
            .iter_mut()
            .rev()
            .find(|s| s.config_path == self.config_path)
        {
            let message = format!("{}: {error}", self.keys);

            if fatal {
                source.errors.push(message);
            } else {
                source.warnings.push(message);
            }
        }

        let error = Error::from(Message::ConfigKeyError {
            path: self.config_file(),
            keys: self.keys.to_string(),
            detail: error.to_string(),
        });

        if fatal {
            self.errors.borrow_mut().push(error);
        } else {
            self.warnings.borrow_mut().push(error);
        }

        ErrorMarker
    }

    /// Visit the given key, extracting it from the specified table.
    fn require_in_key<O>(
        &self,
        table: &mut Table,
        key: &str,
        f: impl FnOnce(&Self, Value) -> Result<O, ErrorMarker>,
    ) -> Result<O, ErrorMarker> {
        let Some(value) = table.remove(key) else {
            return Err(self.capture(format_args!("missing required key `{key}`")));
        };

        self.keys.field(key);
        let out = f(self, value);
        self.keys.pop();
        out
    }

    /// Visit the given key, extracting it from the specified table.
    ///
    /// A key whose value has problems is skipped, as if it was not set, after
    /// the problems are recorded as warnings.
    fn in_key<O>(
        &self,
        table: &mut Table,
        key: &str,
        f: impl FnOnce(&Self, Value) -> Result<O, ErrorMarker>,
    ) -> Result<Option<O>, ErrorMarker> {
        let Some(value) = table.remove(key) else {
            return Ok(None);
        };

        self.keys.field(key);
        let out = f(self, value);
        self.keys.pop();
        Ok(out.ok())
    }

    fn parse<O>(&self, value: Value) -> Result<O, ErrorMarker>
    where
        O: FromStr<Err: fmt::Display>,
    {
        let value = self.string(value)?;
        O::from_str(value.as_str()).map_err(self.map())
    }

    /// Read a template, returning the path it was read from with it.
    fn read_template_at(&self, value: Value) -> Result<(PathBuf, String), ErrorMarker> {
        // NB: Template paths may be absolute, start with `~/`, or be relative
        // to the directory of the configuration file (the directory holding
        // the global `Kick.toml` for the global configuration).
        let path = self.interpolate_path(&self.string(value)?)?;

        let path = if path.is_absolute() {
            path
        } else if self.global.is_some() {
            global::normalize(&self.base_dir().join(path))
        } else {
            match RelativePathBuf::from_path(&path) {
                Ok(path) => self.paths.to_path(self.current.join(path)),
                Err(error) => {
                    return Err(self.capture(format_args!("{}: {error}", path.tilde())));
                }
            }
        };

        match self.fs.read_to_string(&path) {
            Ok(template) => Ok((path, template)),
            Err(err) => Err(self.capture(format_args!("reading {}: {}", path.tilde(), err))),
        }
    }

    /// Compile a template from a path.
    fn compile_path(&self, value: Value) -> Result<Template, ErrorMarker> {
        let (path, template) = self.read_template_at(value)?;
        let version = self.template_version(&path, &template, Syntax::Text);

        self.templating
            .compile(version, &template)
            .map_err(|error| self.capture(error.display_chain()))
    }

    /// The version to read a template file as.
    ///
    /// This is the version of the configuration file, unless the template is
    /// shared and has been converted along with another one.
    fn template_version(&self, path: &Path, template: &str, syntax: Syntax) -> ManifestVersion {
        let version = self.version.get();

        if version >= ManifestVersion::MINIJINJA
            || manifest::detect(self.templating, template, syntax) != Detected::Minijinja
        {
            return version;
        }

        let notice = Error::from(Message::TemplateNewerThanConfig {
            template: global::normalize(path),
            config: self.config_file(),
            version: ManifestVersion::MINIJINJA,
        });

        let mut notices = self.notices.borrow_mut();
        let text = notice.to_string();

        if !notices.iter().any(|n| n.to_string() == text) {
            notices.push(notice);
        }

        ManifestVersion::MINIJINJA
    }

    /// Compile the template of a workflow from a path.
    fn compile_workflow(&self, value: Value) -> Result<Template, ErrorMarker> {
        let (path, template) = self.read_template_at(value)?;
        let version = self.template_version(&path, &template, Syntax::Workflow);

        self.templating
            .compile_workflow(version, &template)
            .map_err(|error| self.capture(error.display_chain()))
    }

    /// Compile a template.
    fn compile(&self, value: Value) -> Result<Template, ErrorMarker> {
        let source = self.string(value)?;
        self.compile_str(source)
    }

    /// Compile a template from a string.
    fn compile_str(&self, source: impl AsRef<str>) -> Result<Template, ErrorMarker> {
        self.templating
            .compile(self.version.get(), source.as_ref())
            .map_err(|error| self.capture(error.display_chain()))
    }

    /// Compile a condition.
    fn condition(&self, value: Value) -> Result<Condition, ErrorMarker> {
        let source = self.string(value)?;

        if self.version.get() < ManifestVersion::MINIJINJA {
            return Err(self.capture(format_args!(
                "conditions need `{} = \"{}\"` in the root of the file",
                manifest::VERSION_KEY,
                ManifestVersion::MINIJINJA
            )));
        }

        self.templating
            .condition(&source)
            .map_err(|error| self.capture(error.display_chain()))
    }

    fn string(&self, value: Value) -> Result<String, ErrorMarker> {
        match value {
            Value::String(string) => Ok(string.to_owned()),
            other => Err(self.capture(format_args!("expected string, got {}", other.type_str()))),
        }
    }

    /// A path-valued setting which must be relative, after `~` and
    /// environment variables are interpolated in it.
    fn relative_path(&self, value: Value) -> Result<RelativePathBuf, ErrorMarker> {
        let value = self.string(value)?;
        let path = self.interpolate_path(&value)?;
        self.to_relative(&path)
    }

    /// A relative path which keeps a trailing `/`, since that makes it a
    /// directory.
    fn relative_dest(&self, value: Value) -> Result<RelativePathBuf, ErrorMarker> {
        let value = self.string(value)?;
        let path = self.interpolate_path(&value)?;
        let mut dest = self.to_relative(&path)?;

        if path.to_string_lossy().ends_with(std::path::is_separator) {
            dest.push("");
        }

        Ok(dest)
    }

    fn to_relative(&self, path: &Path) -> Result<RelativePathBuf, ErrorMarker> {
        if path.has_root() || path.is_absolute() {
            return Err(self.capture(format_args!(
                "path must be relative, but got {}",
                path.tilde()
            )));
        }

        RelativePathBuf::from_path(path)
            .map_err(|error| self.capture(format_args!("{}: {error}", path.tilde())))
    }

    fn boolean(&self, value: Value) -> Result<bool, ErrorMarker> {
        match value {
            Value::Boolean(value) => Ok(value),
            other => Err(self.capture(format_args!("expected boolean, got {}", other.type_str()))),
        }
    }

    fn port(&self, value: Value) -> Result<u16, ErrorMarker> {
        match value {
            Value::Integer(value) => match u16::try_from(value) {
                Ok(value) => Ok(value),
                Err(..) => {
                    Err(self.capture(format_args!("expected port between 0-65535, got {value}")))
                }
            },
            other => Err(self.capture(format_args!("expected integer, got {}", other.type_str()))),
        }
    }

    /// Process the elements of a standalone array.
    fn array<O>(
        &self,
        value: Value,
        mut f: impl FnMut(&Self, Value) -> Result<O, ErrorMarker>,
    ) -> Result<Vec<O>, ErrorMarker> {
        let Value::Array(array) = value else {
            return Err(self.capture(format_args!("expected array, got {}", value.type_str())));
        };

        let mut out = Vec::with_capacity(array.len());
        let mut error = false;

        for (index, item) in array.into_iter().enumerate() {
            self.keys.index(index);

            match f(self, item) {
                Ok(item) => out.push(item),
                Err(ErrorMarker) => error = true,
            }

            self.keys.pop();
        }

        if error {
            return Err(ErrorMarker);
        }

        Ok(out)
    }

    fn table(&self, value: Value) -> Result<Table, ErrorMarker> {
        match value {
            Value::Table(table) => Ok(table),
            other => Err(self.capture(format_args!("expected table, got {}", other.type_str()))),
        }
    }

    /// Visit an array under the given key.
    ///
    /// Each element is a setting of its own: an element with problems is
    /// skipped, after they are recorded as warnings, and the rest are kept.
    fn in_array<O, B>(
        &self,
        table: &mut Table,
        key: &str,
        map: Option<(&str, &str)>,
        mut f: impl FnMut(&Self, Value) -> Result<O, ErrorMarker>,
    ) -> Result<B, ErrorMarker>
    where
        B: FromIterator<O>,
    {
        let result = self.in_key(table, key, move |cx, value| match (value, map) {
            (Value::Array(array), _) => {
                let it = array.into_iter().enumerate().flat_map(|(index, item)| {
                    cx.keys.index(index);
                    let out = f(cx, item).ok();
                    cx.keys.pop();
                    out
                });

                Ok(B::from_iter(it))
            }
            (Value::Table(table), Some((key, value))) => {
                let it = table.into_iter().enumerate().flat_map(|(index, (k, v))| {
                    let table = Table::from([(key, Value::String(k)), (value, v)]);

                    cx.keys.index(index);
                    let out = f(cx, Value::Table(table)).ok();
                    cx.keys.pop();
                    out
                });

                Ok(B::from_iter(it))
            }
            (other, Some((key, value))) => Err(self.capture(format_args!(
                "expected array or map {{{key} => {value}}}, got {}",
                other.type_str()
            ))),
            (other, None) => {
                Err(self.capture(format_args!("expected array, got {}", other.type_str())))
            }
        })?;

        match result {
            Some(result) => Ok(result),
            None => Ok(B::from_iter(iter::empty())),
        }
    }

    /// Visit a table under the given key.
    ///
    /// Each entry is a setting of its own: an entry with problems is skipped,
    /// after they are recorded as warnings, and the rest are kept.
    fn in_table<K, V, O>(
        &self,
        table: &mut Table,
        key: &str,
        mut f: impl FnMut(&Self, String, Value) -> Result<(K, V), ErrorMarker>,
    ) -> Result<O, ErrorMarker>
    where
        K: Eq + Hash,
        O: FromIterator<(K, V)>,
    {
        let out = self.in_key(table, key, move |cx, value| {
            let table = cx.table(value)?;

            Ok(O::from_iter(table.into_iter().flat_map(|(key, item)| {
                cx.keys.field(&key);
                let out = f(cx, key, item).ok();
                cx.keys.pop();
                out
            })))
        })?;

        match out {
            Some(out) => Ok(out),
            _ => Ok(O::from_iter(iter::empty())),
        }
    }

    fn as_table<F, O>(&self, table: &mut Table, key: &str, f: F) -> Result<Option<O>, ErrorMarker>
    where
        F: FnOnce(&Self, Table) -> Result<O, ErrorMarker>,
    {
        self.in_key(table, key, move |cx, value| {
            let table = cx.table(value)?;
            f(cx, table)
        })
    }

    fn require_key<O>(
        &self,
        table: &mut Table,
        key: &str,
        f: impl FnOnce(&Self, Value) -> Result<O, ErrorMarker>,
    ) -> Result<O, ErrorMarker> {
        let Some(value) = table.remove(key) else {
            return Err(self.capture(format_args!("missing required key `{key}`")));
        };

        self.keys.field(key);
        let out = f(self, value);
        self.keys.pop();
        out
    }

    fn workflow_table(&self, table: &mut Table) -> Result<PartialWorkflowConfig, ErrorMarker> {
        let name = self.in_key(table, "name", Self::string);
        let template = self.in_key(table, "template", Self::compile_workflow);
        let features = self.in_array(table, "features", None, Self::parse);
        let branch = self.in_key(table, "branch", Self::string);
        let disable = self.in_key(table, "disable", Self::boolean);

        Ok(PartialWorkflowConfig {
            name: name?,
            template: template?,
            features: features?,
            branch: branch?,
            disable: disable?,
        })
    }

    fn repo_table(&self, table: &mut Table) -> Result<RepoConfig, ErrorMarker> {
        let mut raw = table.clone();
        raw.remove("repo");

        let name = self.in_key(table, "name", Self::string);
        let alias = self.in_key(table, "alias", Self::string);
        let url = self.in_key(table, "url", Self::parse);

        let os: std::result::Result<_, ErrorMarker> =
            self.in_array(table, "os", None, |cx, item| {
                match cx.string(item)?.as_str() {
                    "windows" => Ok(Os::Windows),
                    "linux" => Ok(Os::Linux),
                    "macos" => Ok(Os::Mac),
                    other => Err(cx.capture(format_args!("unknown os: {other}"))),
                }
            });

        let groups = self.in_array(table, "groups", None, |cx, item| {
            let name = cx.string(item)?;
            repo_sets::validate_group_name(&name).map_err(cx.map())?;
            Ok(name)
        });
        let auto_groups = self.in_key(table, "auto_groups", Self::boolean);

        let branch = self.in_key(table, "branch", Self::string);
        let workflows = self.in_table(table, "workflows", |cx, id, value| {
            Ok((id, cx.workflow(value)?))
        });
        let license = self.in_key(table, "license", Self::string);
        let authors = self.in_array(table, "authors", None, Self::string);
        let documentation = self.in_key(table, "documentation", Self::compile);
        let lib = self.in_key(table, "lib", Self::compile_path);
        let readme = self.in_key(table, "readme", Self::compile_path);

        let wordmark = self.in_key(table, "wordmark", |cx, value| {
            cx.with_table(value, |cx, table| {
                let alt = cx.in_key(table, "alt", Self::string);
                let src = cx.require_in_key(table, "src", Self::string);
                let href = cx.in_key(table, "href", Self::string);
                let height = cx.in_key(table, "height", Self::string);

                let (alt, src, href, height) = (alt?, src?, href?, height?);

                let alt = FormatOptional(alt.as_ref(), |f, alt| write!(f, " alt=\"{alt}\""));
                let height = FormatOptional(height.as_ref(), |f, h| write!(f, " height=\"{h}\""));
                let img = format!("<img{alt} src=\"{src}\"{height}>");

                let (markdown, html) = match &href {
                    Some(href) => (
                        format!("[{img}]({href})"),
                        format!("<a href=\"{href}\">{img}</a>"),
                    ),
                    None => (img.clone(), img),
                };

                Ok(ConfigWordmark {
                    markdown: cx.compile_str(markdown)?,
                    html: cx.compile_str(html)?,
                })
            })
        });

        // NB: `[[badges]]` tables are the older spelling of `[[badge]]`, so
        // `badges` is either badge definitions or a selection of badges.
        let has_badge = table.contains_key("badge");
        let badge: Result<Vec<_>, _> = self.in_array(table, "badge", None, Self::badge);
        let badges = self.in_key(table, "badges", |cx, value| cx.badges(value, has_badge));

        let (badges, select_badges) = match (badge, badges) {
            (Ok(mut badge), Ok(Some(Badges::Definitions(mut badges)))) => {
                badge.append(&mut badges);
                (Ok(badge), Ok(IdSet::default()))
            }
            (badge, Ok(Some(Badges::Selection(select)))) => (badge, Ok(select)),
            (badge, Ok(None)) => (badge, Ok(IdSet::default())),
            (badge, Err(error)) => (badge, Err(error)),
            (Err(error), _) => (Err(error), Ok(IdSet::default())),
        };

        let lib_badges = self.in_array(table, "lib_badges", None, Self::parse);
        let readme_badges = self.in_array(table, "readme_badges", None, Self::parse);

        let variables = self.as_table(table, "variables", |_, table| Ok(table));

        let version = self.in_array(table, "version", None, |cx, value| {
            cx.with_table(value, |cx, table| {
                // NB: In a `[crate.<name>]` table the replacement is for that
                // crate. It is kept without the key, since naming another one
                // would disable it.
                let package_name = if cx.in_crate.get() {
                    if table.remove("crate").is_some() {
                        cx.keys.field("crate");
                        cx.capture("the crate is already named by the `[crate.<name>]` table");
                        cx.keys.pop();
                    }

                    Ok(None)
                } else {
                    cx.in_key(table, "crate", Self::string)
                };

                let paths = cx.in_array(table, "paths", None, Self::relative_path);
                let pattern = cx.require_in_key(table, "pattern", Self::parse);

                Ok(Replacement {
                    package_name: package_name?,
                    paths: paths?,
                    pattern: pattern?,
                })
            })
        });

        let version_group = self.in_array(table, "version_group", None, |cx, value| {
            cx.with_table(value, |cx, table| {
                let name = cx.in_key(table, "name", Self::string);
                let crates =
                    cx.require_in_key(table, "crates", |cx, value| cx.array(value, Self::string));

                Ok(VersionGroup {
                    name: name?,
                    crates: crates?,
                })
            })
        });

        let cargo_toml = self.in_key(table, "cargo_toml", Self::relative_path);

        let upgrade = self.in_key(table, "upgrade", Self::upgrade);

        let disabled = self.in_array(table, "disabled", None, |cx, value| {
            let id = cx.string(value)?;
            cx.check_lint_scope(&id)?;
            Ok(id)
        });
        let lints = self.in_array(table, "lints", None, Self::lint_id);
        let lint = self.in_key(table, "lint", Self::lint_tables);

        let package = self.in_key(table, "package", Self::package);

        let actions = self.in_key(table, "actions", Self::actions);

        let build = self.in_key(table, "build", Self::build);

        let deploy = self.in_key(table, "deploy", |cx, value| {
            cx.target(value, Section::Deploy)
        });

        let install = self.in_key(table, "install", |cx, value| {
            cx.target(value, Section::Install)
        });

        let crates = self.in_table(table, "crate", |cx, name, value| {
            Ok((name, cx.crate_table(value)?))
        });

        Ok(RepoConfig {
            sources: BTreeSet::from_iter([RepoSource::Config(self.current.to_owned())]),
            name: name?,
            alias: alias?,
            urls: BTreeSet::from_iter(url?),
            os: os?,
            groups: groups?,
            auto_groups: auto_groups?,
            branch: branch?,
            filesystem_workflows: HashSet::new(),
            workflows: workflows?,
            license: license?,
            authors: authors?,
            documentation: documentation?,
            lib: lib?,
            readme: readme?,
            wordmark: wordmark?,
            badges: badges?,
            cargo_toml: cargo_toml?,
            disabled: disabled?,
            lints: lints?,
            lint: lint?.unwrap_or_default(),
            select_badges: select_badges?,
            lib_badges: lib_badges?,
            readme_badges: readme_badges?,
            variables: variables?.unwrap_or_default(),
            version: version?,
            version_group: version_group?,
            upgrade: upgrade?.unwrap_or_default(),
            package: package?.unwrap_or_default(),
            actions: actions?.unwrap_or_default(),
            build: build?.unwrap_or_default(),
            deploy: deploy?.unwrap_or_default(),
            install: install?.unwrap_or_default(),
            crates: crates?,
            table: raw,
        })
    }

    /// Parse a `[crate.<name>]` table, skipping the keys which can't be set
    /// for a single crate after recording them as warnings.
    fn crate_table(&self, value: Value) -> Result<CrateConfig, ErrorMarker> {
        self.with_table(value, |cx, table| {
            let keys = table.keys().map(str::to_owned).collect::<Vec<_>>();

            for key in keys {
                if CrateKey::of(&key) != Some(CrateKey::RepoOnly) {
                    continue;
                }

                cx.keys.field(&key);
                cx.capture("can only be set for the repo, not for a single crate");
                cx.keys.pop();
                table.remove(&key);
            }

            cx.in_crate.set(true);
            let config = cx.repo_table(table);
            cx.in_crate.set(false);

            Ok(CrateConfig {
                expected: true,
                config: config?,
            })
        })
    }

    /// Refuse a lint which checks the repo as a whole in a `[crate.<name>]`
    /// table.
    fn check_lint_scope(&self, id: &str) -> Result<(), ErrorMarker> {
        let is_repo = crate::lints::get(id).is_some_and(|lint| lint.scope == LintScope::Repo);

        if self.in_crate.get() && is_repo {
            return Err(self.capture(format_args!(
                "lint `{id}` checks the repo as a whole, so it can't be set for a single crate"
            )));
        }

        Ok(())
    }

    /// Parse a single `+id` / `-id` entry in `lints = [...]`.
    fn lint_id(&self, value: Value) -> Result<Id, ErrorMarker> {
        let id: Id = self.parse(value)?;
        let name = match &id {
            Id::Enabled(name) | Id::Disabled(name) => name.as_str(),
        };

        if crate::lints::get(name).is_none() {
            return Err(self.capture(format_args!(
                "unknown lint `{name}`, run `kick lint ls` to list available lints"
            )));
        }

        self.check_lint_scope(name)?;
        Ok(id)
    }

    /// Parse `[lint.<id>]` variable tables.
    fn lint_tables(&self, value: Value) -> Result<BTreeMap<String, Table>, ErrorMarker> {
        let mut out = BTreeMap::new();

        self.with_table(value, |cx, table| {
            // NB: A lint or variable with problems is skipped, after the
            // problems are recorded as warnings.
            for (id, value) in mem::take(table) {
                let Some(lint) = crate::lints::get(&id) else {
                    tracing::warn!(
                        "{}: unknown lint `{id}`, run `kick lint ls` to list available lints",
                        cx.config_file().tilde(),
                    );
                    continue;
                };

                if cx.check_lint_scope(&id).is_err() {
                    continue;
                }

                let Value::Table(vars) = value else {
                    cx.capture(format_args!(
                        "expected table for `lint.{id}`, got {}",
                        value.type_str()
                    ));
                    continue;
                };

                let mut vars = vars;
                let mut invalid = Vec::new();

                for (key, val) in vars.iter() {
                    let Some(var) = lint.var(key) else {
                        tracing::warn!(
                            "{}: unknown variable `{key}` for lint `{id}`, run `kick lint show {id}`",
                            cx.config_file().tilde(),
                        );
                        continue;
                    };

                    match var.kind {
                        crate::lints::LintVarKind::String => match val.as_str() {
                            Some(s) if var.values.is_empty() || var.values.contains(&s) => {}
                            Some(s) => {
                                let allowed = var
                                    .values
                                    .iter()
                                    .map(|v| format!("`{v}`"))
                                    .collect::<Vec<_>>()
                                    .join(", ");
                                cx.capture(format_args!(
                                    "invalid value `{s}` for `lint.{id}.{key}`, expected one of: {allowed}"
                                ));
                                invalid.push(key.to_owned());
                            }
                            None => {
                                cx.capture(format_args!(
                                    "expected string for `lint.{id}.{key}`, got {}",
                                    val.type_str()
                                ));
                                invalid.push(key.to_owned());
                            }
                        },
                        crate::lints::LintVarKind::StringList => match val.as_array() {
                            Some(arr) => {
                                for item in arr {
                                    if item.as_str().is_none() {
                                        cx.capture(format_args!(
                                            "expected array of strings for `lint.{id}.{key}`, got element of type {}",
                                            item.type_str()
                                        ));
                                        invalid.push(key.to_owned());
                                    }
                                }
                            }
                            None => {
                                cx.capture(format_args!(
                                    "expected array of strings for `lint.{id}.{key}`, got {}",
                                    val.type_str()
                                ));
                                invalid.push(key.to_owned());
                            }
                        },
                    }
                }

                for key in invalid {
                    vars.remove(&key);
                }

                out.insert(id.to_owned(), vars);
            }

            Ok(out)
        })
    }

    /// Parse the `badges` key, which is either an array of badge definitions
    /// (the older spelling of `[[badge]]`) or a selection of `+id` / `-id`
    /// strings.
    fn badges(&self, value: Value, has_badge: bool) -> Result<Badges, ErrorMarker> {
        let Value::Array(array) = &value else {
            return Err(self.capture(format_args!("expected array, got {}", value.type_str())));
        };

        let tables = array.iter().filter(|v| v.is_table()).count();

        if tables == 0 {
            return Ok(Badges::Selection(
                self.array(value, Self::parse)?.into_iter().collect(),
            ));
        }

        if tables != array.len() {
            return Err(self.capture(
                "expected either an array of badge tables or of `+id` / `-id` strings, but got a mix of both",
            ));
        }

        if has_badge {
            return Err(self.capture(
                "badges are defined in both `[[badge]]` and `[[badges]]`, define them all in `[[badge]]`",
            ));
        }

        Ok(Badges::Definitions(self.array(value, Self::badge)?))
    }

    /// Parse a single badge definition.
    fn badge(&self, value: Value) -> Result<ConfigBadge, ErrorMarker> {
        self.with_table(value, |cx, table| {
            let id = cx.in_key(table, "id", Self::string);
            let alt = cx.in_key(table, "alt", Self::string);
            let src = cx.in_key(table, "src", Self::string);
            let href = cx.in_key(table, "href", Self::string);
            let height = cx.in_key(table, "height", Self::string);
            let enabled = cx.in_key(table, "enabled", Self::boolean);

            // NB: A badge with a bad condition is skipped, rather than included
            // unconditionally.
            let condition = match table.contains_key("if") {
                true => cx.require_in_key(table, "if", Self::condition).map(Some),
                false => Ok(None),
            };

            let (markdown, html) =
                if let (Ok(alt), Ok(Some(src)), Ok(Some(href)), Ok(Some(height))) =
                    (alt, src, href, height)
                {
                    let alt = FormatOptional(alt.as_ref(), |f, alt| write!(f, " alt=\"{alt}\""));

                    let markdown = cx.compile_str(format!(
                        "[<img{alt} src=\"{src}\" height=\"{height}\">]({href})"
                    ));

                    let html = cx.compile_str(format!(
                        "<a href=\"{href}\"><img{alt} src=\"{src}\" height=\"{height}\"></a>"
                    ));

                    (Some(markdown), Some(html))
                } else {
                    (None, None)
                };

            Ok(ConfigBadge {
                id: id?,
                enabled: enabled?.unwrap_or(true),
                condition: condition?,
                markdown: markdown.transpose()?,
                html: html.transpose()?,
            })
        })
    }

    /// Visit a table, warning about the keys which are left in it once `f`
    /// has extracted the ones it supports. Those keys are ignored.
    fn with_table<F, O>(&self, value: Value, f: F) -> Result<O, ErrorMarker>
    where
        F: FnOnce(&Self, &mut Table) -> Result<O, ErrorMarker>,
    {
        let mut config = self.table(value)?;
        let out = f(self, &mut config);

        if !config.is_empty() {
            let keys = config.into_iter().map(|(key, _)| key).collect::<Vec<_>>();

            let what = match &keys[..] {
                [_] => "key",
                _ => "keys",
            };

            let keys = keys.join(", ");
            self.capture(format_args!("got unsupported {what}: {keys}"));
        }

        out
    }

    fn repo(&self, value: Value) -> Result<RepoConfig, ErrorMarker> {
        self.with_table(value, Self::repo_table)
    }

    fn workflow(&self, value: Value) -> Result<PartialWorkflowConfig, ErrorMarker> {
        self.with_table(value, Self::workflow_table)
    }

    fn upgrade(&self, value: Value) -> Result<Upgrade, ErrorMarker> {
        self.with_table(value, |cx, table| {
            let exclude = cx.in_array(table, "exclude", None, Self::string);
            Ok(Upgrade { exclude: exclude? })
        })
    }

    fn binaries(&self, value: Value) -> Result<Binaries, ErrorMarker> {
        match value {
            Value::Boolean(enabled) => Ok(Binaries {
                enabled: Some(enabled),
                exclude: BTreeSet::new(),
            }),
            value => self.with_table(value, |cx, table| {
                let enabled = cx.in_key(table, "enabled", Self::boolean);
                let exclude = cx.in_array(table, "exclude", None, Self::string);

                let binaries = Binaries {
                    enabled: Some(enabled?.unwrap_or(true)),
                    exclude: exclude?,
                };

                Ok(binaries)
            }),
        }
    }

    fn package_file(&self, value: Value) -> Result<PackageFile, ErrorMarker> {
        self.with_table(value, |cx, table| {
            let source = cx.require_key(table, "source", Self::relative_path);
            let dest = cx.require_key(table, "dest", Self::relative_dest);
            let mode = cx.in_key(table, "mode", Self::parse);

            Ok(PackageFile {
                source: source?,
                dest: dest?,
                mode: mode?,
            })
        })
    }

    fn rpm_require(&self, value: Value) -> Result<RpmRequire, ErrorMarker> {
        self.with_table(value, |cx, table| {
            let package = cx.require_key(table, "package", Self::string);
            let version = cx.in_key(table, "version", Self::parse);

            Ok(RpmRequire {
                package: package?,
                version: version?.unwrap_or_default(),
            })
        })
    }

    fn deb_dependency(&self, value: Value) -> Result<DebDependency, ErrorMarker> {
        self.with_table(value, |cx, table| {
            let package = cx.require_key(table, "package", Self::string);
            let version = cx.in_key(table, "version", Self::parse);

            Ok(DebDependency {
                package: package?,
                version: version?.unwrap_or_default(),
            })
        })
    }

    fn rpm(&self, value: Value) -> Result<RpmPackage, ErrorMarker> {
        self.with_table(value, |cx, table| {
            let requires = cx.in_array(
                table,
                "requires",
                Some(("package", "version")),
                Self::rpm_require,
            );

            Ok(RpmPackage {
                requires: requires?,
            })
        })
    }

    fn deb(&self, value: Value) -> Result<DebPackage, ErrorMarker> {
        self.with_table(value, |cx, table| {
            let depends = cx.in_array(
                table,
                "depends",
                Some(("package", "version")),
                Self::deb_dependency,
            );

            Ok(DebPackage { depends: depends? })
        })
    }

    fn package(&self, value: Value) -> Result<Package, ErrorMarker> {
        self.with_table(value, |cx, table| {
            let binaries = cx.in_key(table, "binaries", Self::binaries);
            let files = cx.in_array(table, "files", None, Self::package_file);
            let rpm = cx.in_key(table, "rpm", Self::rpm);
            let deb = cx.in_key(table, "deb", Self::deb);

            let package = Package {
                binaries: binaries?.unwrap_or_default(),
                files: files?,
                rpm: rpm?.unwrap_or_default(),
                deb: deb?.unwrap_or_default(),
            };

            Ok(package)
        })
    }

    /// The hosts being deployed to, which is either a single host or a list of
    /// them.
    fn deploy_hosts(&self, value: Value) -> Result<Vec<String>, ErrorMarker> {
        match value {
            Value::Array(..) => self.array(value, Self::string),
            value => Ok(vec![self.string(value)?]),
        }
    }

    /// A command which `kick` runs itself, which cannot use sudo.
    fn local_command(&self, value: Value) -> Result<ConfigCommand, ErrorMarker> {
        let command = self.config_command(value)?;

        if command.sudo {
            return Err(self.capture(
                "`sudo` is only supported for commands which are part of the install script",
            ));
        }

        Ok(command)
    }

    /// A command, either a command line, a list of arguments, or a table of
    /// either one and whether it is run under sudo.
    fn config_command(&self, value: Value) -> Result<ConfigCommand, ErrorMarker> {
        let (line, sudo) = match value {
            value @ Value::Table(..) => self.with_table(value, |cx, table| {
                let line = cx.require_key(table, "command", Self::command_line);
                let sudo = cx.in_key(table, "sudo", Self::boolean);
                Ok((line?, sudo?.unwrap_or_default()))
            })?,
            value => (self.command_line(value)?, false),
        };

        Ok(ConfigCommand { line, sudo })
    }

    fn command_line(&self, value: Value) -> Result<CommandLine, ErrorMarker> {
        let line = match value {
            value @ Value::String(..) => CommandLine::Line(self.string(value)?),
            value => CommandLine::Args(self.array(value, Self::string)?),
        };

        let empty = match &line {
            CommandLine::Line(line) => line.trim().is_empty(),
            CommandLine::Args(args) => args.is_empty(),
        };

        if empty {
            return Err(self.capture("expected a non-empty command"));
        }

        Ok(line)
    }

    fn build(&self, value: Value) -> Result<Build, ErrorMarker> {
        self.with_table(value, |cx, table| {
            let binary = cx.in_key(table, "binary", Self::string);
            let package = cx.in_key(table, "package", Self::string);
            let profile = cx.in_key(table, "profile", Self::string);
            let features = cx.in_array(table, "features", None, Self::string);
            let pre_build = cx.in_array(table, "pre_build", None, Self::local_command);
            let trug = cx.in_key(table, "trug", Self::trug);
            let commands = cx.in_array(table, "commands", None, Self::local_command);

            Ok(Build {
                binary: binary?,
                package: package?,
                profile: profile?,
                features: features?,
                pre_build: pre_build?,
                trug: trug?,
                commands: commands?,
            })
        })
    }

    /// Whether to build with trug, either as a boolean or a table of options
    /// which turns it on.
    fn trug(&self, value: Value) -> Result<Trug, ErrorMarker> {
        if let Value::Boolean(enabled) = value {
            return Ok(Trug {
                enabled: Some(enabled),
                ..Trug::default()
            });
        }

        self.with_table(value, |cx, table| {
            let config = cx.in_key(table, "config", Self::relative_path);
            let release = cx.in_key(table, "release", Self::boolean);

            Ok(Trug {
                enabled: Some(true),
                config: config?,
                release: release?,
            })
        })
    }

    fn deploy_file(&self, value: Value) -> Result<DeployFile, ErrorMarker> {
        self.with_table(value, |cx, table| {
            let source = cx.require_key(table, "source", Self::relative_path);
            let dest = cx.require_key(table, "dest", Self::string);
            let mode = cx.in_key(table, "mode", Self::parse);

            Ok(DeployFile {
                source: source?,
                dest: dest?,
                mode: mode?,
            })
        })
    }

    /// Read and validate a unit template stored at the given path.
    fn unit_template(&self, value: Value) -> Result<UnitTemplate, ErrorMarker> {
        let (path, source) = self.read_template_at(value)?;

        if let Err(error) = systemd::validate(&source) {
            return Err(self.capture(error));
        }

        Ok(UnitTemplate {
            path,
            source: source.into(),
        })
    }

    fn systemd(&self, value: Value) -> Result<Systemd, ErrorMarker> {
        match value {
            // NB: The boolean form asks for the built-in unit template.
            Value::Boolean(enabled) => Ok(Systemd {
                enabled: Some(enabled),
                ..Systemd::default()
            }),
            // NB: The bare string form is the path to a unit template.
            value @ Value::String(..) => Ok(Systemd {
                template: Some(self.unit_template(value)?),
                ..Systemd::default()
            }),
            value => {
                let mut table = self.table(value)?;

                let template = self.in_key(&mut table, "template", Self::unit_template);
                let name = self.in_key(&mut table, "name", Self::string);
                let enable = self.in_key(&mut table, "enable", Self::boolean);
                let scope = self.in_key(&mut table, "scope", Self::parse);
                let socket = self.in_key(&mut table, "socket", Self::systemd_socket);
                let sysusers = self.in_key(&mut table, "sysusers", Self::sysusers);
                let directives = self.directives(&mut table, systemd::UnitKind::Service);
                self.reserved_variables(&mut table, systemd::UnitKind::Service);

                // NB: Everything which is left over is a variable the unit
                // template is rendered with. This is why the section cannot
                // reject keys it doesn't know about the way the others do, so
                // a misspelled option becomes a variable instead, which the
                // deployment warns about if the template doesn't use it.
                Ok(Systemd {
                    template: template?,
                    name: name?,
                    enable: enable?,
                    scope: scope?,
                    socket: socket?,
                    sysusers: sysusers?,
                    directives: directives?,
                    variables: table,
                    ..Systemd::default()
                })
            }
        }
    }

    fn systemd_socket(&self, value: Value) -> Result<SystemdSocket, ErrorMarker> {
        match value {
            // NB: The boolean form asks for the built-in socket template.
            Value::Boolean(enabled) => Ok(SystemdSocket {
                enabled: Some(enabled),
                ..SystemdSocket::default()
            }),
            // NB: The bare string form is the path to a socket template.
            value @ Value::String(..) => Ok(SystemdSocket {
                template: Some(self.unit_template(value)?),
                ..SystemdSocket::default()
            }),
            value => {
                let mut table = self.table(value)?;

                let template = self.in_key(&mut table, "template", Self::unit_template);
                let name = self.in_key(&mut table, "name", Self::string);
                let directives = self.directives(&mut table, systemd::UnitKind::Socket);
                self.reserved_variables(&mut table, systemd::UnitKind::Socket);

                // NB: As with the service, everything else is a variable.
                Ok(SystemdSocket {
                    template: template?,
                    name: name?,
                    directives: directives?,
                    variables: table,
                    ..SystemdSocket::default()
                })
            }
        }
    }

    /// Read a sysusers.d file which is installed as it is.
    fn sysusers_file(&self, value: Value) -> Result<SysusersFile, ErrorMarker> {
        let (path, contents) = self.read_template_at(value)?;

        Ok(SysusersFile {
            path,
            contents: contents.into(),
        })
    }

    fn sysusers(&self, value: Value) -> Result<Sysusers, ErrorMarker> {
        match value {
            Value::Boolean(enabled) => Ok(Sysusers {
                enabled: Some(enabled),
                ..Sysusers::default()
            }),
            // NB: The bare string form is the path to the project's own file.
            value @ Value::String(..) => Ok(Sysusers {
                file: Some(self.sysusers_file(value)?),
                ..Sysusers::default()
            }),
            value => self.with_table(value, |cx, table| {
                let file = cx.in_key(table, "file", Self::sysusers_file);
                let name = cx.in_key(table, "name", Self::string);
                let home = cx.in_key(table, "home", Self::string);
                let members = cx.in_array(table, "members", None, Self::string);
                let dir = cx.in_key(table, "dir", Self::string);

                Ok(Sysusers {
                    enabled: None,
                    file: file?,
                    name: name?,
                    home: home?,
                    members: members?,
                    dir: dir?,
                })
            }),
        }
    }

    /// Extract the pass-through directive tables of a unit, such as
    /// `[deploy.systemd.service]`, from its section.
    fn directives(
        &self,
        table: &mut Table,
        kind: systemd::UnitKind,
    ) -> Result<systemd::Directives, ErrorMarker> {
        let mut directives = systemd::Directives::default();

        for section in kind.sections() {
            let parsed = self.in_key(table, section, |cx, value| {
                let table = cx.table(value)?;
                let mut out = Table::new();

                // NB: A directive with problems is skipped, after they are
                // recorded as warnings.
                for (key, value) in table {
                    cx.keys.field(&key);

                    match systemd::directive(&key, value) {
                        Ok(values) => {
                            out.insert(key, values);
                        }
                        Err(e) => {
                            cx.capture(e);
                        }
                    }

                    cx.keys.pop();
                }

                Ok(out)
            });

            if let Ok(Some(parsed)) = parsed {
                directives.insert(section, parsed);
            }
        }

        Ok(directives)
    }

    /// Report and remove variables which would clash with one kick provides
    /// to the template of the given kind of unit.
    fn reserved_variables(&self, table: &mut Table, kind: systemd::UnitKind) {
        let reserved = table
            .keys()
            .filter_map(|key| Some((key.to_owned(), systemd::reserved(kind, key)?)))
            .collect::<Vec<_>>();

        for (key, reason) in reserved {
            self.keys.field(&key);
            self.capture(reason);
            self.keys.pop();
            table.remove(&key);
        }
    }

    /// The `[install]` or `[deploy]` section.
    fn target(&self, value: Value, section: Section) -> Result<Deploy, ErrorMarker> {
        self.with_table(value, |cx, table| {
            let default_profile = cx.in_key(table, "default_profile", Self::string);
            let profiles = cx.in_table(table, "profiles", |cx, name, value| {
                let profile = cx.with_table(value, |cx, table| cx.target_table(table, section))?;
                Ok((name, profile))
            });

            let mut deploy = cx.target_table(table, section)?;
            deploy.default_profile = default_profile?;
            deploy.profiles = profiles?;
            Ok(deploy)
        })
    }

    /// The options shared by a target section and its profiles.
    ///
    /// The options which only apply over ssh are only read for `[deploy]`, so
    /// that they are reported as unsupported in `[install]`.
    fn target_table(&self, table: &mut Table, section: Section) -> Result<Deploy, ErrorMarker> {
        let cx = self;

        // NB: Options which have moved are reported with where they went,
        // since a configuration written for an older kick is the most likely
        // source of them. They are ignored.
        for (old, new) in MOVED_TARGET_KEYS {
            _ = cx.in_key(table, old, |cx, _| {
                Err::<(), _>(cx.capture(format_args!("`{old}` has moved, use {new} instead")))
            });
        }

        let remote = section == Section::Deploy;

        let kind = remote.then(|| cx.in_key(table, "kind", Self::parse));
        let host = remote.then(|| cx.in_key(table, "host", Self::deploy_hosts));
        let user = remote.then(|| cx.in_key(table, "user", Self::string));
        let port = remote.then(|| cx.in_key(table, "port", Self::port));
        let identity_file = remote.then(|| cx.in_key(table, "identity_file", Self::string));
        let options = remote.then(|| cx.in_array(table, "options", None, Self::string));
        let staging_dir = remote.then(|| cx.in_key(table, "staging_dir", Self::string));
        let commands = (section == Section::Install)
            .then(|| cx.in_array(table, "commands", None, Self::local_command));

        let sudo = cx.in_key(table, "sudo", Self::boolean);
        let bin_dir = cx.in_key(table, "bin_dir", Self::string);
        let unit_dir = cx.in_key(table, "unit_dir", Self::string);
        let build = cx.in_key(table, "build", |cx, value| match value {
            Value::Array(..) => Err(cx.capture(
                "`build` as a list of commands has moved, use `commands` in the `[build]` section instead",
            )),
            value => cx.build(value),
        });
        let files = cx.in_array(table, "files", None, Self::deploy_file);
        let post_install = cx.in_array(table, "post_install", None, Self::config_command);
        let post_start = cx.in_array(table, "post_start", None, Self::config_command);
        let systemd = cx.in_key(table, "systemd", Self::systemd);

        Ok(Deploy {
            kind: kind.transpose()?.flatten(),
            default_profile: None,
            profiles: BTreeMap::new(),
            host: host.transpose()?.flatten().unwrap_or_default(),
            user: user.transpose()?.flatten(),
            port: port.transpose()?.flatten(),
            identity_file: identity_file.transpose()?.flatten(),
            options: options.transpose()?.unwrap_or_default(),
            sudo: sudo?,
            bin_dir: bin_dir?,
            unit_dir: unit_dir?,
            staging_dir: staging_dir.transpose()?.flatten(),
            build: build?.unwrap_or_default(),
            commands: commands.transpose()?.unwrap_or_default(),
            files: files?,
            post_install: post_install?,
            post_start: post_start?,
            systemd: systemd?,
        })
    }

    fn deny_action(&self, value: Value) -> Result<DenyAction, ErrorMarker> {
        self.with_table(value, |cx, table| {
            let name = cx.require_in_key(table, "name", Self::string);
            let reason = cx.in_key(table, "reason", Self::string);

            Ok(DenyAction {
                name: name?,
                reason: reason?,
            })
        })
    }

    fn latest_action(&self, value: Value) -> Result<LatestAction, ErrorMarker> {
        self.with_table(value, |cx, table| {
            let name = cx.require_in_key(table, "name", Self::string);
            let version = cx.require_in_key(table, "version", Self::string);

            Ok(LatestAction {
                name: name?,
                version: version?,
                source: cx.config_file(),
            })
        })
    }

    fn actions(&self, value: Value) -> Result<Actions, ErrorMarker> {
        self.with_table(value, |cx, table| {
            let deny = cx.in_array(table, "deny", Some(("name", "reason")), Self::deny_action);

            let latest = cx.in_array(
                table,
                "latest",
                Some(("name", "version")),
                Self::latest_action,
            );

            Ok(Actions {
                deny: deny?,
                latest: latest?,
            })
        })
    }
}

/// Load a configuration from the given path.
///
/// This fails if any configuration file could not be loaded, after logging
/// every error. Use [`load_all`] to inspect partially loaded configuration.
#[cfg(test)]
pub(crate) fn load<'a>(
    fs: &Filesystem,
    paths: Paths<'a>,
    templating: &Templating,
    defaults: &'a Table,
) -> Result<Config<'a>> {
    load_with(fs, paths, templating, defaults, None)
}

/// Load configuration like [`load`], also loading the user-global
/// configuration as described in [`load_all_with`].
#[cfg(test)]
pub(crate) fn load_with<'a>(
    fs: &Filesystem,
    paths: Paths<'a>,
    templating: &Templating,
    defaults: &'a Table,
    global: Option<&'a Global>,
) -> Result<Config<'a>> {
    finish_load(load_all_with(fs, paths, templating, defaults, global))
}

/// Turn the result of [`load_all_with`] into a configuration.
///
/// Problems with settings are logged as warnings, and the configuration
/// without those settings is used. This fails, after logging every error, if a
/// configuration file could not be read or is not valid TOML.
pub(crate) fn finish_load(loaded: Loaded<'_>) -> Result<Config<'_>> {
    for warning in &loaded.warnings {
        tracing::warn!("{warning} (ignored)");
    }

    if let Some(warning) = outdated_warning(&loaded.sources) {
        tracing::warn!("{warning}");
    }

    if !loaded.errors.is_empty() {
        let count = loaded.errors.len();

        for error in loaded.errors {
            tracing::error!("Error: {error}");

            for e in error.chain().skip(1) {
                tracing::error!("  Caused by: {e}");
            }
        }

        let what = match count {
            1 => "error",
            _ => "errors",
        };

        return Err(Message::ConfigLoadFailed {
            file: KICK_TOML,
            count,
            what,
        }
        .into());
    }

    Ok(loaded.config)
}

/// Warn about the configuration files which are outdated.
fn outdated_warning(sources: &[ConfigSource]) -> Option<String> {
    let mut outdated = sources.iter().filter(|source| source.is_outdated());
    let first = outdated.next()?.path.tilde().to_string();

    let what = match outdated.count() {
        0 => format!("{first} uses"),
        1 => format!("{first} and 1 other file use"),
        n => format!("{first} and {n} other files use"),
    };

    Some(format!(
        "{what} an outdated configuration format, run `kick config fix` to update to version {}",
        ManifestVersion::LATEST
    ))
}

/// Validate the settings of a `[repo."<key>"]` section of the global
/// configuration, which are given as the body of the table, returning the
/// errors found in them.
///
/// Paths in the settings, such as templates, are resolved as they would be in
/// the global configuration file at `global.path`, which has the given
/// `version`.
pub(crate) fn validate_global_repo(
    fs: &Filesystem,
    global: &Global,
    version: ManifestVersion,
    table: Table,
) -> Result<Vec<String>> {
    let templating = Templating::new()?;

    let root = global.dir();

    let paths = Paths {
        root,
        current: None,
        config: None,
        cache: None,
        redirect: None,
        home: None,
    };

    let mut cx = Cx::new(fs, paths, RelativePath::new(""), &templating);
    cx.global = Some(global.clone());
    cx.version.set(version);
    let _ = cx.repo(Value::Table(table));

    let prefix = format!("{}: ", global.path.tilde());

    // NB: The settings are validated before they are saved, so problems which
    // would only be warned about when loading are reported as errors here.
    let errors = cx
        .warnings
        .into_inner()
        .into_iter()
        .map(|error| {
            let error = error.to_string();
            let error = error.strip_prefix(&prefix).unwrap_or(&error);
            let error = error.strip_prefix(".: ").unwrap_or(error);
            error.to_owned()
        })
        .collect();

    Ok(errors)
}

/// Load configuration from the given path, keeping going past errors and
/// recording every configuration file which was looked for.
#[cfg(test)]
pub(crate) fn load_all<'a>(
    fs: &Filesystem,
    paths: Paths<'a>,
    templating: &Templating,
    defaults: &'a Table,
) -> Loaded<'a> {
    load_all_with(fs, paths, templating, defaults, None)
}

/// Load configuration like [`load_all`], also loading the user-global
/// configuration if `global` is specified.
///
/// The global configuration is the least specific layer: project
/// configuration takes precedence over it. Each of its files is loaded in
/// turn, with later files merged over earlier ones. If it provides the repos
/// (outside of a project) the repos declared in it are used and no project
/// configuration is loaded at the root. Otherwise a `[repo]` section in it
/// whose key resolves to the root or a repo of the project applies to that
/// repo, over the global base configuration and under the project's own, and
/// the remaining sections are ignored.
pub(crate) fn load_all_with<'a>(
    fs: &Filesystem,
    paths: Paths<'a>,
    templating: &Templating,
    defaults: &'a Table,
    global: Option<&'a Global>,
) -> Loaded<'a> {
    let mut cx = Cx::new(fs, paths, RelativePath::new(""), templating);
    cx.home = match global {
        Some(global) => Some(global.home.clone()),
        None => directories::BaseDirs::new().map(|d| d.home_dir().to_owned()),
    };

    let provides_repos = global.filter(|g| g.provides_repos);

    let (mut base, mut repos) = 'out: {
        if let Some(global) = provides_repos {
            let (base, repos) = load_global(&mut cx, global, None);
            break 'out (base.unwrap_or_default(), repos);
        }

        let Ok(Some(config)) = cx.config() else {
            break 'out (RepoConfig::default(), BTreeMap::new());
        };

        let Ok((base, repos)) = load_base(&mut cx, config) else {
            break 'out (RepoConfig::default(), BTreeMap::new());
        };

        let repos = repos
            .into_iter()
            .map(|(path, (_, config))| (path, config))
            .collect();

        (base, repos)
    };

    // Repos are only ever declared in configuration, so every repo here comes
    // from a `[repo."<path>"]` section. Layer each repo's own configuration on
    // top of what declared it.
    let declared = repos
        .iter()
        .map(|(path, config)| (path.to_owned(), config.sources.clone(), config.urls.clone()))
        .collect::<Vec<_>>();

    for (path, sources, urls) in declared {
        let path = cx.current.join(&path);
        let updates = load_repo(&mut cx, path.clone());
        let config = repos.entry(path).or_default();

        if let Ok(updates) = updates {
            config.merge_with(updates);
        }

        config.sources.extend(sources);
        config.urls.extend(urls);
    }

    // The global configuration is loaded last, but is merged in as the least
    // specific layer.
    if let Some(global) = global.filter(|g| !g.provides_repos) {
        let loaded = iter::once(RelativePathBuf::new())
            .chain(repos.keys().cloned())
            .map(|path| (path.normalize(), path))
            .collect::<BTreeMap<_, _>>();

        let (global, mut matched) = load_global(&mut cx, global, Some(&loaded));

        let root = matched.remove(RelativePath::new(""));

        let under = match (global, root) {
            (Some(global), Some(root)) => Some(merge_under(global, root)),
            (global, root) => global.or(root),
        };

        if let Some(under) = under {
            base = merge_under(under, base);
        }

        for (path, config) in matched {
            if let Some(repo) = repos.remove(&path) {
                repos.insert(path, merge_under(config, repo));
            }
        }
    }

    let sources = cx.sources.into_inner();

    let outdated = sources
        .iter()
        .filter(|source| !source.global && source.is_outdated())
        .map(|source| source.config_path.clone())
        .collect();

    Loaded {
        config: Config {
            base,
            repos,
            defaults,
            lint_overrides: IdSet::default(),
            outdated,
        },
        sources,
        errors: cx.errors.into_inner(),
        warnings: cx.warnings.into_inner(),
        notices: cx.notices.into_inner(),
    }
}

/// The top-level keys of a configuration file other than `repo`, and the
/// keys of each `[repo."<path>"]` section in it.
fn top_level_keys(table: &Table) -> (Vec<String>, Vec<SourceRepo>) {
    let mut keys = Vec::new();
    let mut repos = Vec::new();

    for (key, value) in table.iter() {
        if key == "repo"
            && let Some(sections) = value.as_table()
        {
            for (path, section) in sections.iter() {
                let mut section_keys = Vec::new();

                for (key, value) in section.as_table().into_iter().flat_map(Table::iter) {
                    setting_keys(key, value, &mut section_keys);
                }

                repos.push(SourceRepo {
                    key: path.to_owned(),
                    path: RelativePathBuf::from(path),
                    keys: section_keys,
                    ignored: false,
                });
            }

            continue;
        }

        setting_keys(key, value, &mut keys);
    }

    (keys, repos)
}

/// Add the names a top-level setting is reported under, which are separate for
/// each setting of each crate.
fn setting_keys(key: &str, value: &Value, out: &mut Vec<String>) {
    let Some(crates) = value.as_table().filter(|_| key == "crate") else {
        out.push(key.to_owned());
        return;
    };

    for (name, settings) in crates.iter() {
        match settings.as_table() {
            Some(settings) => {
                out.extend(settings.keys().map(|key| format!("crate.{name}.{key}")));
            }
            None => out.push(format!("crate.{name}")),
        }
    }
}

/// Load the base configuration and the repos declared in a configuration
/// file, keyed by their resolved path along with the `[repo."<key>"]` key they
/// were declared under.
#[allow(clippy::type_complexity)]
fn load_base(
    cx: &mut Cx<'_>,
    table: Table,
) -> Result<(RepoConfig, BTreeMap<RelativePathBuf, (String, RepoConfig)>), ErrorMarker> {
    cx.with_table(Value::Table(table), |cx, table| {
        // The priority of a configuration repo under `repos.d/` is read when
        // it is discovered, it is only validated here.
        let priority = if cx.global.as_ref().is_some_and(|g| g.repo_root()) {
            cx.in_key(table, global::PRIORITY, |cx, value| match value {
                Value::Integer(..) => Ok(()),
                other => {
                    Err(cx.capture(format_args!("expected integer, got {}", other.type_str())))
                }
            })
            .map(|_| ())
        } else {
            if let Some(global) = &cx.global
                && table.remove(global::PRIORITY).is_some()
            {
                tracing::warn!(
                    "{}: `{}` is only used in the Kick.toml of a repo under {}/, ignoring it",
                    global.path.tilde(),
                    global::PRIORITY,
                    global::REPOS_D,
                );
            }

            Ok(())
        };

        // The projects are found when the global configuration is discovered,
        // the entries are only validated here.
        let discover = if cx.global.is_some() {
            cx.in_array::<_, Vec<_>>(table, global::DISCOVER, None, |cx, value| {
                let value = cx.string(value)?;
                cx.interpolate_path(&value)
            })
            .map(|_| ())
        } else {
            Ok(())
        };

        let base = cx.repo_table(table).map(|mut base| {
            if cx.global.is_some() {
                for krate in base.crates.values_mut() {
                    krate.expected = false;
                }
            }

            base
        });

        let repos = cx.in_table(table, "repo", |cx, id, value| {
            let path = cx.repo_key(&id);
            let config = cx.repo(value);
            Ok((path?, (id, config?)))
        });

        priority?;
        discover?;
        Ok((base?, repos?))
    })
}

/// Load every file of the global configuration, returning their merged base
/// configuration and the repos declared in them keyed by their path relative
/// to the root.
///
/// Inside of a project, `loaded` maps the normalized paths of its repos to
/// their keys, and only the sections which resolve to one of them are
/// returned, keyed by it. If the project is a linked git worktree which no
/// section names, the sections of its main checkout are used for it.
///
/// A discovered project which no section names is treated as if the file which
/// discovered it had an empty section for it.
///
/// Later files are merged over earlier ones, also for a repo declared in more
/// than one of them.
fn load_global(
    cx: &mut Cx<'_>,
    global: &Global,
    loaded: Option<&BTreeMap<RelativePathBuf, RelativePathBuf>>,
) -> (Option<RepoConfig>, BTreeMap<RelativePathBuf, RepoConfig>) {
    let mut base = None::<RepoConfig>;
    let mut repos = BTreeMap::<RelativePathBuf, RepoConfig>::new();

    // Per-config-repo accumulator: settings from `repos.d/<id>/Kick.toml` and
    // its `user.d/` only apply to repos listed in that configuration repo.
    let mut current_repo: Option<(
        String,
        Option<RepoConfig>,
        BTreeMap<RelativePathBuf, RepoConfig>,
    )> = None;

    let flush_repo = |current: &mut Option<(
        String,
        Option<RepoConfig>,
        BTreeMap<RelativePathBuf, RepoConfig>,
    )>,
                      repos: &mut BTreeMap<RelativePathBuf, RepoConfig>| {
        let Some((_, repo_base, repo_declared)) = current.take() else {
            return;
        };

        for (path, section) in repo_declared {
            let config = match &repo_base {
                Some(repo_base) => merge_under(repo_base.clone(), section),
                None => section,
            };

            let config = match repos.remove(&path) {
                Some(under) => merge_under(under, config),
                None => config,
            };

            repos.insert(path, config);
        }
    };

    let main_checkout = loaded
        .and_then(|_| worktree::main_checkout(cx.fs, cx.paths.root))
        .filter(|_| !global.has_section_for(cx.paths.root));

    let fs = cx.fs;
    let root = cx.paths.root;

    // The key of the project repo which the directory is, if any.
    let project_repo = |dir: &Path| {
        let loaded = loaded?;

        [Some(root), main_checkout.as_deref()]
            .into_iter()
            .flatten()
            .find_map(|root| {
                let path = global::relative_to(fs, root, dir);
                loaded.get(&path.normalize()).cloned()
            })
    };

    for layer in global.layers() {
        let layer_repo_name = layer.repo.as_ref().map(|r| r.name.as_str());

        if current_repo
            .as_ref()
            .is_some_and(|(name, ..)| Some(name.as_str()) != layer_repo_name)
        {
            flush_repo(&mut current_repo, &mut repos);
        }

        let config_path = RelativePathBuf::from(layer.display_path());
        let old_config_path = mem::replace(&mut cx.config_path, config_path);
        let old_keys = mem::take(&mut cx.keys);
        cx.global = Some(layer.clone());

        let index = cx.sources.borrow().len();

        let config = match cx.config() {
            Ok(Some(config)) => load_base(cx, config).ok(),
            _ => None,
        };

        cx.global = None;
        cx.keys = old_keys;
        cx.config_path = old_config_path;

        // The key of the project repo a section resolves to, if any.
        let matches = |key: &str| project_repo(&layer.resolve_repo(key).ok()?);

        if let Some(source) = cx.sources.borrow_mut().get_mut(index)
            && loaded.is_some()
        {
            for repo in &mut source.repos {
                if let Some(path) = matches(&repo.key) {
                    repo.path = path;
                    repo.ignored = false;
                }
            }
        }

        let Some((layer_base, declared)) = config else {
            continue;
        };

        let target_repos = if let Some(repo) = &layer.repo {
            let (_, repo_base, repo_declared) =
                current_repo.get_or_insert_with(|| (repo.name.clone(), None, BTreeMap::new()));

            *repo_base = Some(match repo_base.take() {
                Some(under) => merge_under(under, layer_base),
                None => layer_base,
            });

            repo_declared
        } else {
            base = Some(match base {
                Some(under) => merge_under(under, layer_base),
                None => layer_base,
            });

            &mut repos
        };

        for (path, (key, mut config)) in declared {
            let path = if loaded.is_some() {
                let Some(path) = matches(&key) else {
                    continue;
                };

                // NB: A project repo is identified by the project, so only
                // the settings of the section apply to it.
                config.urls.clear();
                path
            } else {
                config.sources = BTreeSet::from([RepoSource::Global(key)]);
                path
            };

            let config = match target_repos.remove(&path) {
                Some(under) => merge_under(under, config),
                None => config,
            };

            target_repos.insert(path, config);
        }

        for discovered in &global.discovered {
            if discovered.file != layer.path {
                continue;
            }

            let path = if loaded.is_none() {
                global::relative_to(fs, root, &discovered.dir)
            } else if let Some(path) = project_repo(&discovered.dir) {
                path
            } else {
                continue;
            };

            if let Some(source) = cx.sources.borrow_mut().get_mut(index) {
                source.discovered.push(SourceDiscovered {
                    entry: discovered.entry.clone(),
                    dir: discovered.dir.clone(),
                    path: path.clone(),
                    has_section: discovered.has_section,
                });
            }

            if discovered.has_section {
                continue;
            }

            let config = target_repos.entry(path).or_default();

            if loaded.is_none() {
                let source = RepoSource::Discovered(discovered.entry.clone());
                config.sources.insert(source);
            }
        }
    }

    flush_repo(&mut current_repo, &mut repos);

    // A section without a url doesn't make a repo, but being discovered does.
    if loaded.is_none() {
        for discovered in global.discovered.iter().filter(|d| d.has_section) {
            let path = global::relative_to(fs, root, &discovered.dir);
            let source = RepoSource::Discovered(discovered.entry.clone());
            repos.entry(path).or_default().sources.insert(source);
        }
    }

    (base, repos)
}

/// Merge the more specific `config` over the less specific `under`.
fn merge_under(mut under: RepoConfig, mut config: RepoConfig) -> RepoConfig {
    // NB: These are not covered by `merge_with`.
    let readme = config.readme.take();
    let urls = mem::take(&mut config.urls);
    let sources = mem::take(&mut config.sources);

    under.merge_with(config);
    under.readme = readme.or(under.readme.take());

    if !urls.is_empty() {
        under.urls = urls;
    }

    under.sources.extend(sources);
    under
}

fn load_repo(cx: &mut Cx, current: RelativePathBuf) -> Result<RepoConfig, ErrorMarker> {
    let old_config_path = mem::replace(&mut cx.config_path, current.join(KICK_TOML));
    let old_current = mem::replace(&mut cx.current, current);

    let out = match cx.config() {
        Ok(config) => match config {
            Some(config) => cx.repo(Value::Table(config)),
            None => Ok(RepoConfig::default()),
        },
        Err(error) => Err(error),
    };

    cx.config_path = old_config_path;
    cx.current = old_current;
    out
}

struct FormatOptional<T, F>(Option<T>, F)
where
    F: Fn(&mut fmt::Formatter<'_>, &T) -> fmt::Result;

impl<T, F> fmt::Display for FormatOptional<T, F>
where
    T: fmt::Display,
    F: Fn(&mut fmt::Formatter<'_>, &T) -> fmt::Result,
{
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(value) = &self.0 {
            (self.1)(f, value)?;
        }

        Ok(())
    }
}

/// Access `rpm.requies` through [`Config::get_all`].
pub(crate) fn rpm_requires(config: &RepoConfig) -> &[RpmRequire] {
    &config.package.rpm.requires
}

/// Access `deb.depends` through [`Config::get_all`].
pub(crate) fn deb_depends(config: &RepoConfig) -> &[DebDependency] {
    &config.package.deb.depends
}

#[cfg(test)]
mod tests {
    use std::io::ErrorKind;
    use std::path::Path;

    use relative_path::RelativePath;
    use terrarium::{Filesystem, Memory};

    use super::{
        Build, CommandLine, ConfigCommand, Cx, Deploy, DeployKind, Distribution, Replacement,
        Section, SourceState, SystemdScope, Trug, VersionRequirement, load_base,
        validate_global_repo,
    };
    use crate::ctxt::Paths;
    use crate::global::Global;
    use crate::manifest::{self, ManifestVersion, Table, Value};
    use crate::shell::Shell;
    use crate::systemd;
    use crate::templates::Templating;
    use crate::testing::memory;

    #[test]
    fn version_requirement_keeps_the_version_as_written() {
        for version in ["5", "5.0", "5.0.0", "1:2.3-4", "2.0~rc1", "*"] {
            let requirement = format!(">= {version}").parse::<VersionRequirement>();

            assert!(
                matches!(&requirement, Ok(VersionRequirement::Constraint(_, v)) if v == version),
                "{version}: {requirement:?}"
            );
        }

        assert!(matches!("*".parse(), Ok(VersionRequirement::Any)));
    }

    #[test]
    fn version_requirement_rejects_what_cannot_be_a_version() {
        for string in [
            ">= ", ">=  5.0", ">= 5.0 ", ">= 5 0", ">= 5\t0", ">= 5\n0", ">= 5,6", ">= 5|6",
            ">= (5", ">= 5)",
        ] {
            assert!(string.parse::<VersionRequirement>().is_err(), "{string:?}");
        }
    }

    #[test]
    fn outdated_files_are_reported() {
        let (fs, dir) = memory();
        let templating = Templating::new().unwrap();
        let defaults = super::defaults();

        let paths = Paths {
            root: &dir,
            current: None,
            config: None,
            cache: None,
            redirect: None,
            home: None,
        };

        for (source, outdated) in [
            ("", false),
            ("# Nothing.\n", false),
            ("license = \"MIT\"\n", true),
            ("[repo.\"a\"]\nurl = \"https://example.com/a\"\n", true),
            ("kick = \"1.0\"\nlicense = \"MIT\"\n", false),
        ] {
            fs.write(dir.join("Kick.toml"), source).unwrap();
            let loaded = super::load_all(&fs, paths, &templating, &defaults);
            assert!(loaded.errors.is_empty(), "{source}: {:?}", loaded.errors);
            assert!(
                loaded.warnings.is_empty(),
                "{source}: {:?}",
                loaded.warnings
            );
            assert_eq!(!loaded.config.outdated.is_empty(), outdated, "{source}");

            let warning = super::outdated_warning(&loaded.sources);
            assert_eq!(warning.is_some(), outdated, "{source}: {warning:?}");
        }

        fs.write(dir.join("Kick.toml"), "kick = \"2.0\"\n").unwrap();
        let loaded = super::load_all(&fs, paths, &templating, &defaults);
        assert_eq!(loaded.errors.len(), 1, "{:?}", loaded.errors);
    }

    #[test]
    fn describe_sources_marks_state_and_repos() {
        use super::{ConfigSource, SourceDiscovered, SourceRepo, SourceState, describe_sources};

        let source = |state, global, repos| ConfigSource {
            dir: Default::default(),
            config_path: "Kick.toml".into(),
            path: "/x/Kick.toml".into(),
            state,
            keys: Vec::new(),
            repos,
            discovered: Vec::new(),
            errors: Vec::new(),
            warnings: Vec::new(),
            global,
            version: ManifestVersion::LATEST,
            config_repo: None,
        };

        let repo = |key: &str, ignored| SourceRepo {
            key: key.into(),
            path: key.into(),
            keys: Vec::new(),
            ignored,
        };

        let mut in_repo = source(SourceState::Loaded, true, Vec::new());
        in_repo.config_repo = Some(crate::global::ConfigRepo {
            name: "private".into(),
            priority: 10,
            path: "/x/Kick.toml".into(),
            user_d: Vec::new(),
        });

        let discovered = |name: &str, has_section| SourceDiscovered {
            entry: "~/repo".into(),
            dir: format!("/x/repo/{name}").into(),
            path: name.into(),
            has_section,
        };

        in_repo.discovered = vec![discovered("c", false), discovered("d", true)];

        let out = describe_sources(&[
            source(SourceState::Missing, false, Vec::new()),
            source(
                SourceState::Loaded,
                true,
                vec![repo("a", false), repo("b", true)],
            ),
            in_repo,
        ]);

        assert_eq!(
            out,
            "config: /x/Kick.toml (missing)\nconfig: global /x/Kick.toml (loaded)\nconfig:   [repo.\"a\"] applied\nconfig:   [repo.\"b\"] ignored\nconfig: global /x/Kick.toml (loaded, repos.d/private, priority 10)\nconfig:   discover = [\"~/repo\"] found /x/repo/c\nconfig:   discover = [\"~/repo\"] found /x/repo/d (has a [repo] section)\n"
        );
    }

    #[test]
    fn version_replacement_only_replaces_old_version() {
        let dir = tempfile::tempdir().unwrap();
        let docs = concat!(
            "//! kick = \"0.1.0\"\n",
            "//! other = \"4.1.1\"\n",
            "//! version = \">= 0.1.0\"\n",
            "//! args = [\"--bind\", \"10.1.0.1:3004\"]\n",
            "//! args = [\"--bind\", \"10.0.1.0:3004\"]\n",
        );
        std::fs::create_dir(dir.path().join("src")).unwrap();
        std::fs::write(dir.path().join("src/main.rs"), docs).unwrap();

        let replacement = Replacement {
            package_name: None,
            paths: vec!["src/**/*.rs".into()],
            pattern: regex::bytes::Regex::new(
                "//!\\s+[a-z-]+\\s*=\\s*.+(?P<version>[0-9]+\\.[0-9]+\\.[0-9]+).+",
            )
            .unwrap(),
        };

        let overlay = crate::overlay::Overlay::new(&crate::testing::real());
        let mut replaced = Vec::new();

        replacement
            .replace_in(&overlay, dir.path(), "version", "0.1.0", "0.2.0", |r| {
                replaced.push(r);
                Ok(())
            })
            .unwrap();

        let [replaced] = &replaced[..] else {
            panic!("expected one replaced file");
        };

        let mut out = Vec::new();
        replaced.write_ranges(&mut out).unwrap();

        assert_eq!(
            String::from_utf8(out).unwrap(),
            docs.replacen("\"0.1.0\"", "\"0.2.0\"", 1)
                .replacen(">= 0.1.0", ">= 0.2.0", 1)
        );
    }

    fn line(line: &str, sudo: bool) -> ConfigCommand {
        ConfigCommand {
            line: CommandLine::Line(line.to_owned()),
            sudo,
        }
    }

    fn args(args: &[&str]) -> ConfigCommand {
        ConfigCommand {
            line: CommandLine::Args(args.iter().map(|a| (*a).to_owned()).collect()),
            sudo: false,
        }
    }

    fn parse_build(source: &str) -> (Option<Build>, usize) {
        let templating = Templating::new().unwrap();

        let paths = Paths {
            root: Path::new("."),
            current: None,
            config: None,
            cache: None,
            redirect: None,
            home: None,
        };

        let fs = Filesystem::from(Memory::new());
        let cx = Cx::new(&fs, paths, RelativePath::new(""), &templating);
        let doc = manifest::parse(source).unwrap();
        let build = cx.build(Value::Table(manifest::root(&doc).unwrap())).ok();
        let errors = cx.warnings.borrow().len();
        (build, errors)
    }

    fn parse_install(source: &str) -> (Option<Deploy>, usize) {
        parse_target(source, Section::Install)
    }

    fn parse_deploy(source: &str) -> (Option<Deploy>, usize) {
        parse_target(source, Section::Deploy)
    }

    fn parse_target(source: &str, section: Section) -> (Option<Deploy>, usize) {
        parse_target_on(&Memory::new().into(), source, section)
    }

    fn parse_target_on(fs: &Filesystem, source: &str, section: Section) -> (Option<Deploy>, usize) {
        let templating = Templating::new().unwrap();

        let paths = Paths {
            root: Path::new("."),
            current: None,
            config: None,
            cache: None,
            redirect: None,
            home: None,
        };

        let cx = Cx::new(fs, paths, RelativePath::new(""), &templating);
        let doc = manifest::parse(source).unwrap();
        let deploy = cx
            .target(Value::Table(manifest::root(&doc).unwrap()), section)
            .ok();
        let errors = cx.warnings.borrow().len();
        (deploy, errors)
    }

    #[test]
    fn latest_actions_record_their_source() {
        let templating = Templating::new().unwrap();
        let root = Path::new("/project");

        let paths = Paths {
            root,
            current: None,
            config: None,
            cache: None,
            redirect: None,
            home: None,
        };

        let fs = Filesystem::from(Memory::new());
        let mut cx = Cx::new(&fs, paths, RelativePath::new(""), &templating);

        for source in [
            r#"latest = [{ name = "actions/checkout", version = "v4" }]"#,
            r#"latest = { "actions/checkout" = "v4" }"#,
        ] {
            let doc = manifest::parse(source).unwrap();
            let actions = cx
                .actions(Value::Table(manifest::root(&doc).unwrap()))
                .ok()
                .unwrap();
            assert_eq!(actions.latest.len(), 1, "{source}");
            let latest = &actions.latest[0];
            assert_eq!(latest.name, "actions/checkout");
            assert_eq!(latest.version, "v4");
            assert_eq!(latest.source, root.join("Kick.toml"), "{source}");
        }

        // A repo's own configuration.
        cx.config_path = relative_path::RelativePathBuf::from("repos/a/Kick.toml");
        let doc = manifest::parse(r#"latest = { "actions/checkout" = "v4" }"#).unwrap();
        let actions = cx
            .actions(Value::Table(manifest::root(&doc).unwrap()))
            .ok()
            .unwrap();
        assert_eq!(actions.latest[0].source, root.join("repos/a/Kick.toml"));
    }

    #[test]
    fn version_group() {
        let templating = Templating::new().unwrap();

        let paths = Paths {
            root: Path::new("."),
            current: None,
            config: None,
            cache: None,
            redirect: None,
            home: None,
        };

        let fs = Filesystem::from(Memory::new());
        let cx = Cx::new(&fs, paths, RelativePath::new(""), &templating);

        let doc = manifest::parse(
            r#"
            [[version_group]]
            crates = ["foo", "foo-macros"]

            [[version_group]]
            name = "bar-suite"
            crates = ["bar"]
            "#,
        )
        .unwrap();

        let repo = cx
            .repo(Value::Table(manifest::root(&doc).unwrap()))
            .ok()
            .unwrap();
        assert!(cx.warnings.borrow().is_empty());
        assert_eq!(repo.version_group.len(), 2);
        assert_eq!(repo.version_group[0].name, None);
        assert_eq!(repo.version_group[0].crates, ["foo", "foo-macros"]);
        assert_eq!(repo.version_group[1].name.as_deref(), Some("bar-suite"));
        assert_eq!(repo.version_group[1].crates, ["bar"]);

        let doc = manifest::parse(
            r#"
            [[version_group]]
            name = 42
            crates = ["foo"]
            "#,
        )
        .unwrap();

        // The bad name is skipped.
        let repo = cx
            .repo(Value::Table(manifest::root(&doc).unwrap()))
            .ok()
            .unwrap();
        assert_eq!(cx.warnings.borrow().len(), 1);
        assert_eq!(repo.version_group.len(), 1);
        assert_eq!(repo.version_group[0].name, None);
        assert_eq!(repo.version_group[0].crates, ["foo"]);

        let doc = manifest::parse(
            r#"
            [[version_group]]
            members = ["foo"]
            "#,
        )
        .unwrap();

        // A group without `crates` is skipped.
        let repo = cx
            .repo(Value::Table(manifest::root(&doc).unwrap()))
            .ok()
            .unwrap();
        assert_eq!(cx.warnings.borrow().len(), 3);
        assert!(repo.version_group.is_empty());
    }

    #[test]
    fn deploy_profiles() {
        let (deploy, errors) = parse_deploy(
            r#"
default_profile = "local"

[profiles.local]
kind = "local"
bin_dir = "~/.cargo/bin"

[profiles.local.systemd]
scope = "user"
working_directory = "~/repo/kanban"

[profiles.remote]
host = "moore"
"#,
        );

        assert_eq!(errors, 0);

        let deploy = deploy.unwrap();
        assert_eq!(deploy.default_profile.as_deref(), Some("local"));
        assert_eq!(deploy.kind, None);
        assert_eq!(
            deploy
                .profiles
                .keys()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            ["local", "remote"]
        );

        let local = &deploy.profiles["local"];
        assert_eq!(local.kind, Some(DeployKind::Local));

        let systemd = local.systemd.as_ref().unwrap();
        assert_eq!(systemd.scope, Some(SystemdScope::User));
        // NB: `scope` is an option, not a variable.
        assert!(!systemd.variables.contains_key("scope"));
        assert!(systemd.variables.contains_key("working_directory"));

        assert_eq!(deploy.profiles["remote"].host, ["moore"]);
    }

    #[test]
    fn deploy_sysusers() {
        let (fs, dir) = memory();
        let file = dir.join("sysusers.conf");
        fs.write(&file, "u track - \"Track\"\n").unwrap();

        let (deploy, errors) = parse_target_on(
            &fs,
            &format!(
                r#"
[systemd]
user = "track"

[systemd.sysusers]
home = "/srv/track"
members = ["alice"]

[profiles.off.systemd]
sysusers = false

[profiles.own.systemd]
sysusers = {file:?}

[profiles.more.systemd.sysusers]
members = ["bob"]
dir = "/usr/lib/sysusers.d"
"#,
                file = file.display().to_string()
            ),
            Section::Deploy,
        );

        assert_eq!(errors, 0);

        let deploy = deploy.unwrap();
        let systemd = deploy.systemd.as_ref().unwrap();
        // NB: `sysusers` is an option, not a variable.
        assert!(!systemd.variables.contains_key("sysusers"));

        let sysusers = systemd.sysusers.as_ref().unwrap();
        assert_eq!(sysusers.enabled, None);
        assert_eq!(sysusers.home.as_deref(), Some("/srv/track"));
        assert_eq!(sysusers.members, ["alice"]);

        let off = deploy.with_profile("off").unwrap();
        assert_eq!(off.systemd.unwrap().sysusers.unwrap().enabled, Some(false));

        let own = deploy.with_profile("own").unwrap();
        let own = own.systemd.unwrap().sysusers.unwrap();
        assert_eq!(&*own.file.unwrap().contents, "u track - \"Track\"\n");

        let more = deploy.with_profile("more").unwrap();
        let more = more.systemd.unwrap().sysusers.unwrap();
        assert_eq!(more.members, ["alice", "bob"]);
        assert_eq!(more.dir.as_deref(), Some("/usr/lib/sysusers.d"));
        assert_eq!(more.home.as_deref(), Some("/srv/track"));

        let (_, errors) = parse_deploy("[systemd.sysusers]\nshell = \"/bin/sh\"\n");
        assert_eq!(errors, 1);
    }

    #[test]
    fn deploy_directives() {
        let (deploy, errors) = parse_deploy(
            r#"
[systemd]
user = "track"

[systemd.service]
LimitNOFILE = 65536
ExecStartPre = ["a", "b"]
NoNewPrivileges = true

[systemd.install]
Alias = "tracker.service"

[systemd.socket]
listen_stream = "/run/track.sock"

[systemd.socket.socket]
Backlog = 128

[profiles.other.systemd.service]
ExecStartPre = "c"
"#,
        );

        assert_eq!(errors, 0);

        let deploy = deploy.unwrap();
        let systemd = deploy.systemd.as_ref().unwrap();

        // NB: The directive tables are not variables.
        assert!(!systemd.variables.contains_key("service"));
        assert!(!systemd.variables.contains_key("install"));
        assert!(systemd.variables.contains_key("user"));

        let directives = systemd
            .directives
            .iter(systemd::UnitKind::Service)
            .collect::<Vec<_>>();

        assert_eq!(
            directives,
            [
                ("service", "ExecStartPre", vec!["a", "b"]),
                ("service", "LimitNOFILE", vec!["65536"]),
                ("service", "NoNewPrivileges", vec!["yes"]),
                ("install", "Alias", vec!["tracker.service"]),
            ]
        );

        let socket = systemd.socket.as_ref().unwrap();
        assert!(!socket.variables.contains_key("socket"));

        let directives = socket
            .directives
            .iter(systemd::UnitKind::Socket)
            .collect::<Vec<_>>();

        assert_eq!(directives, [("socket", "Backlog", vec!["128"])]);

        // A profile replaces a directive rather than extending it.
        let other = deploy.with_profile("other").unwrap();
        let systemd = other.systemd.unwrap();

        assert_eq!(
            systemd
                .directives
                .iter(systemd::UnitKind::Service)
                .collect::<Vec<_>>(),
            [
                ("service", "ExecStartPre", vec!["c"]),
                ("service", "LimitNOFILE", vec!["65536"]),
                ("service", "NoNewPrivileges", vec!["yes"]),
                ("install", "Alias", vec!["tracker.service"]),
            ]
        );
    }

    /// Variables which kick provides cannot be configured, except for `exec`.
    #[test]
    fn deploy_reserved_variables() {
        for (source, expected) in [
            (
                "[systemd]\nexec = \"/usr/bin/wrapper /usr/local/bin/track\"",
                0,
            ),
            ("[systemd]\nbinary = \"track\"", 1),
            ("[systemd]\nbin_dir = \"/opt\"\nunit_dir = \"/opt\"", 2),
            ("[systemd]\nhost = \"moore\"", 1),
            ("[systemd]\ndirectives = {}", 1),
            ("[systemd.socket]\nservice = \"other.service\"", 1),
            ("[systemd.socket]\nscope = \"user\"", 1),
            ("[systemd.socket]\nexec = \"/usr/bin/wrapper\"", 0),
        ] {
            let (_, errors) = parse_deploy(source);
            assert_eq!(errors, expected, "{source}");
        }
    }

    #[test]
    fn deploy_invalid_directives() {
        for source in [
            "[systemd]\nservice = \"LimitNOFILE=1\"",
            "[systemd.service]\nlimit_nofile = 1",
            "[systemd.service]\nEnvironment = { A = \"1\" }",
            "[systemd.unit]\nAfter = [[\"a\"]]",
            // NB: The socket has no `[Service]` section, so this is the
            // reserved `service` variable.
            "[systemd.socket.service]\nUser = \"x\"",
        ] {
            let (_, errors) = parse_deploy(source);
            assert_eq!(errors, 1, "{source}");
        }
    }

    #[test]
    fn deploy_socket() {
        let (deploy, errors) = parse_deploy(
            r#"
[systemd]
scope = "user"

[systemd.socket]
listen_stream = "%t/kanban/kanban.sock"
socket_mode = "0600"

[profiles.system.systemd.socket]
listen_stream = "/run/kanban/kanban.sock"
socket_group = "kanban"

[profiles.plain.systemd]
socket = false
"#,
        );

        assert_eq!(errors, 0);

        let deploy = deploy.unwrap();

        let systemd = deploy.systemd.as_ref().unwrap();
        // NB: `socket` is an option, not a variable.
        assert!(!systemd.variables.contains_key("socket"));

        let socket = systemd.socket.as_ref().unwrap();
        assert_eq!(socket.enabled, None);
        assert!(socket.template.is_none());
        assert_eq!(
            socket.variables["listen_stream"].as_str(),
            Some("%t/kanban/kanban.sock")
        );

        let system = deploy.with_profile("system").unwrap();
        let socket = system.systemd.unwrap().socket.unwrap();
        assert_eq!(
            socket.variables["listen_stream"].as_str(),
            Some("/run/kanban/kanban.sock")
        );
        assert_eq!(socket.variables["socket_mode"].as_str(), Some("0600"));
        assert_eq!(socket.variables["socket_group"].as_str(), Some("kanban"));

        let plain = deploy.with_profile("plain").unwrap();
        let socket = plain.systemd.unwrap().socket.unwrap();
        assert_eq!(socket.enabled, Some(false));

        let (deploy, errors) = parse_deploy(
            r#"
[systemd]
socket = true
"#,
        );

        assert_eq!(errors, 0);
        let socket = deploy.unwrap().systemd.unwrap().socket.unwrap();
        assert_eq!(socket.enabled, Some(true));

        let (_, errors) = parse_deploy(
            r#"
[systemd]
socket = 42
"#,
        );

        assert_eq!(errors, 1);
    }

    #[test]
    fn deploy_start_commands() {
        let (deploy, errors) = parse_deploy(
            r#"
post_install = ["kanban --db /var/lib/kanban/kanban.db install"]

[profiles.system]
post_install = [{ command = "systemd-sysusers", sudo = true }]
post_start = [{ command = ["echo", "all done"] }]
"#,
        );

        assert_eq!(errors, 0);

        let system = deploy.unwrap().with_profile("system").unwrap();

        assert_eq!(
            system.post_install,
            [
                line("kanban --db /var/lib/kanban/kanban.db install", false),
                line("systemd-sysusers", true),
            ]
        );

        assert_eq!(system.post_start, [args(&["echo", "all done"])]);

        for source in [
            r#"post_install = [""]"#,
            r#"post_install = [42]"#,
            r#"post_install = [[]]"#,
            r#"post_start = [{ sudo = true }]"#,
            r#"post_start = [{ command = "x", user = "root" }]"#,
            // Renamed to `post_install`.
            r#"pre_start = ["x"]"#,
            // Moved into `[build]`.
            r#"pre_build = ["x"]"#,
            r#"binary = "x""#,
            r#"build = ["x"]"#,
            r#"build_features = ["x"]"#,
            // Only available in `[install]`.
            r#"commands = ["x"]"#,
        ] {
            let (_, errors) = parse_deploy(source);
            assert_eq!(errors, 1, "{source}");
        }
    }

    #[test]
    fn deploy_without_profiles() {
        let (deploy, errors) = parse_deploy(r#"host = "moore""#);
        assert_eq!(errors, 0);

        let deploy = deploy.unwrap();
        assert_eq!(deploy.host, ["moore"]);
        assert!(deploy.profiles.is_empty());
        assert!(deploy.default_profile.is_none());
    }

    #[test]
    fn deploy_rejects_bad_profiles() {
        // Profiles do not nest.
        let (_, errors) = parse_deploy(
            r#"
[profiles.a.profiles.b]
host = "moore"
"#,
        );
        assert_eq!(errors, 1);

        let (_, errors) = parse_deploy(
            r#"
[profiles.a]
default_profile = "a"
"#,
        );
        assert_eq!(errors, 1);

        let (_, errors) = parse_deploy(r#"kind = "ftp""#);
        assert_eq!(errors, 1);

        let (_, errors) = parse_deploy(
            r#"
[systemd]
scope = "session"
"#,
        );
        assert_eq!(errors, 1);
    }

    #[test]
    fn deploy_merges_profiles_by_name() {
        let (base, _) = parse_deploy(
            r#"
[profiles.local]
kind = "local"

[profiles.local.systemd]
scope = "user"
"#,
        );

        let (more, _) = parse_deploy(
            r#"
default_profile = "local"

[profiles.local]
bin_dir = "~/bin"

[profiles.remote]
host = "moore"
"#,
        );

        let mut deploy = base.unwrap();
        deploy.merge_with(more.unwrap());

        assert_eq!(deploy.default_profile.as_deref(), Some("local"));

        let local = &deploy.profiles["local"];
        assert_eq!(local.kind, Some(DeployKind::Local));
        assert_eq!(local.bin_dir.as_deref(), Some("~/bin"));
        assert_eq!(
            local.systemd.as_ref().and_then(|s| s.scope),
            Some(SystemdScope::User)
        );
        assert!(deploy.profiles.contains_key("remote"));
    }

    #[test]
    fn build_section() {
        let (build, errors) = parse_build(
            r#"
binary = "kanban"
package = "kanban"
profile = "release-lto"
features = ["bundle"]
pre_build = ["trunk build --release", ["sh", "-c", "echo a b"]]
commands = [{ command = "cargo xtask dist" }]
"#,
        );

        assert_eq!(errors, 0);

        let build = build.unwrap();
        assert_eq!(build.binary.as_deref(), Some("kanban"));
        assert_eq!(build.package.as_deref(), Some("kanban"));
        assert_eq!(build.profile.as_deref(), Some("release-lto"));
        assert_eq!(build.features, ["bundle"]);
        assert_eq!(
            build.pre_build,
            [
                line("trunk build --release", false),
                args(&["sh", "-c", "echo a b"])
            ]
        );
        assert_eq!(build.commands, [line("cargo xtask dist", false)]);

        // NB: Nothing which kick runs itself goes through sudo.
        for source in [
            r#"pre_build = [{ command = "x", sudo = true }]"#,
            r#"build_features = ["x"]"#,
        ] {
            let (_, errors) = parse_build(source);
            assert_eq!(errors, 1, "{source}");
        }
    }

    #[test]
    fn build_trug() {
        let trug = |source: &str| {
            let (build, errors) = parse_build(source);
            assert_eq!(errors, 0, "{source}");
            build.unwrap().trug
        };

        let enabled = |enabled| Trug {
            enabled: Some(enabled),
            ..Trug::default()
        };

        assert_eq!(trug(""), None);
        assert_eq!(trug("trug = true"), Some(enabled(true)));
        assert_eq!(trug("trug = false"), Some(enabled(false)));
        assert_eq!(trug("[trug]"), Some(enabled(true)));
        assert_eq!(
            trug("[trug]\nconfig = \"web/Trug.toml\"\nrelease = false"),
            Some(Trug {
                enabled: Some(true),
                config: Some("web/Trug.toml".into()),
                release: Some(false),
            })
        );

        for source in [
            "trug = \"web/Trug.toml\"",
            "trug = { config = \"/Trug.toml\" }",
            "trug = { release = 1 }",
            "trug = { dist = \"x\" }",
        ] {
            let (_, errors) = parse_build(source);
            assert_eq!(errors, 1, "{source}");
        }
    }

    #[test]
    fn build_trug_layers() {
        let layered = |layers: &[&str]| {
            let mut build = Build::default();

            for source in layers {
                let (layer, errors) = parse_build(source);
                assert_eq!(errors, 0, "{source}");
                build.merge_with(layer.unwrap());
            }

            build.trug.unwrap()
        };

        let base = "trug = { config = \"web/Trug.toml\" }";

        let trug = layered(&[base, "trug = { release = false }"]);
        assert_eq!(trug.config, Some("web/Trug.toml".into()));
        assert_eq!(trug.release, Some(false));

        assert_eq!(layered(&[base, ""]).enabled, Some(true));
        assert_eq!(layered(&[base, "trug = false"]).enabled, Some(false));

        let trug = layered(&[base, "trug = false", "trug = true"]);
        assert_eq!(trug.enabled, Some(true));
        assert_eq!(trug.config, Some("web/Trug.toml".into()));
    }

    #[test]
    fn build_layers_into_targets() {
        let (deploy, errors) = parse_deploy(
            r#"
[build]
features = ["a"]

[profiles.local.build]
profile = "dev"
features = ["b"]
"#,
        );

        assert_eq!(errors, 0);

        let mut build = Build {
            binary: Some(String::from("kanban")),
            ..Build::default()
        };

        build.merge_with(deploy.unwrap().with_profile("local").unwrap().build);
        assert_eq!(build.binary.as_deref(), Some("kanban"));
        assert_eq!(build.profile.as_deref(), Some("dev"));
        assert_eq!(build.features, ["a", "b"]);
    }

    #[test]
    fn install_section() {
        let (install, errors) = parse_install(
            r#"
commands = ["cargo install --path . --locked"]
post_install = ["kanban install"]
bin_dir = "~/bin"

[profiles.service.systemd]
args = ["serve"]
"#,
        );

        assert_eq!(errors, 0);

        let install = install.unwrap();
        assert_eq!(
            install.commands,
            [line("cargo install --path . --locked", false)]
        );
        assert_eq!(install.post_install, [line("kanban install", false)]);
        assert_eq!(install.bin_dir.as_deref(), Some("~/bin"));
        assert!(install.profiles["service"].systemd.is_some());
    }

    #[test]
    fn install_rejects_remote_options() {
        for source in [
            r#"commands = [""]"#,
            r#"commands = [{ command = "x", sudo = true }]"#,
            r#"kind = "local""#,
            r#"host = "moore""#,
            r#"user = "integration""#,
            r#"staging_dir = "x""#,
            r#"unknown = 1"#,
            "[profiles.a]
host = \"moore\"",
        ] {
            let (_, errors) = parse_install(source);
            assert_eq!(errors, 1, "{source}");
        }
    }

    #[test]
    fn command_forms() {
        let command = ConfigCommand::split("  cargo  install --path . ").unwrap();
        assert_eq!(command.argv(), ["cargo", "install", "--path", "."]);
        assert_eq!(command.to_shell(Shell::Bash), "  cargo  install --path . ");
        assert_eq!(ConfigCommand::split("   "), None);

        let command = args(&["echo", "a b", "$HOME"]);
        assert_eq!(command.argv(), ["echo", "a b", "$HOME"]);
        assert_eq!(command.to_shell(Shell::Bash), "echo 'a b' '$HOME'");
    }

    /// Every argument is a single, literal word in the line the deploy script
    /// runs.
    #[test]
    fn command_args_are_escaped() {
        for (argv, expected) in [
            (
                &["sh", "-c", "printf '%s\\0' \"$0\" 'hi'", "it's"][..],
                r#"sh -c 'printf '\''%s\0'\'' "$0" '\''hi'\''' 'it'\''s'"#,
            ),
            (
                &[
                    "printf",
                    "%s\\0",
                    "done!",
                    "$HOME",
                    "a\nb",
                    "tab\there",
                    "back\\slash",
                ],
                "printf '%s\\0' 'done!' '$HOME' 'a\nb' 'tab\there' 'back\\slash'",
            ),
            (
                &["printf", "%s\\0", "", "\"quoted\"", "`echo no`", "åäö ✓"],
                r#"printf '%s\0' '' '"quoted"' '`echo no`' 'åäö ✓'"#,
            ),
        ] {
            assert_eq!(args(argv).to_shell(Shell::Bash), expected);
        }
    }

    /// Load the `[repo]` sections of a project configuration at a temporary
    /// root, which is also the home directory, returning the errors.
    fn load_repo_keys(keys: &[&str]) -> Vec<String> {
        let (fs, dir) = memory();
        let templating = Templating::new().unwrap();

        let paths = Paths {
            root: &dir,
            current: None,
            config: None,
            cache: None,
            redirect: None,
            home: None,
        };

        let mut cx = Cx::new(&fs, paths, RelativePath::new(""), &templating);
        cx.home = Some(dir.clone());

        let mut table = Table::new();

        for key in keys {
            let key = key.replace("{root}", &dir.display().to_string());
            table.insert(key, Value::Table(Table::new()));
        }

        let mut config = Table::new();
        config.insert("repo".to_owned(), Value::Table(table));
        let _ = load_base(&mut cx, config);
        cx.warnings.borrow().iter().map(|e| e.to_string()).collect()
    }

    #[test]
    fn repo_key_resolving_to_root() {
        for key in [".", "./", "sub/..", "~", "~/", "{root}"] {
            let errors = load_repo_keys(&[key]);
            assert_eq!(errors.len(), 1, "{key}: {errors:?}");
            let error = &errors[0];
            assert!(error.contains("Kick.toml"), "{error}");
            assert!(
                error.contains(
                    "resolves to the project root, which cannot be declared as one of its own repos"
                ),
                "{error}"
            );
            assert!(!error.contains("{root}"), "{error}");
            assert!(!error.contains("unsupported key"), "{error}");
        }

        // Keys resolving elsewhere are unaffected.
        assert_eq!(
            load_repo_keys(&["sub", "~/sub", "{root}/sub", "../other"]),
            Vec::<String>::new()
        );
    }

    #[test]
    fn validates_global_repo_settings() {
        let (fs, dir) = memory();

        let global = Global::new(&fs, &dir.join("Kick.toml"), &dir, false);

        let validate = |settings: &str| {
            validate_global_repo(
                &fs,
                &global,
                ManifestVersion::LATEST,
                manifest::settings(&manifest::parse(settings).unwrap()).unwrap(),
            )
            .unwrap()
        };

        assert!(validate("url = \"https://example.com/a\"\nbranch = \"main\"").is_empty());

        let errors = validate("url = \"https://example.com/a\"\nunknown = 1");
        assert_eq!(errors, vec![String::from("got unsupported key: unknown")]);

        let errors = validate("url = 42");
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert!(errors[0].contains("expected string"), "{errors:?}");

        // Templates are resolved against the directory of the configuration.
        let errors = validate("readme = \"missing.md\"");
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert!(errors[0].contains("missing.md"), "{errors:?}");
    }

    /// Load the given configuration as a project's root `Kick.toml`, returning
    /// it as a config along with any errors raised.
    fn load_badges_config(
        config: &str,
        defaults: &Table,
        f: impl FnOnce(&super::Config<'_>),
    ) -> Vec<String> {
        let (fs, dir) = memory();
        let templating = Templating::new().unwrap();

        let paths = Paths {
            root: &dir,
            current: None,
            config: None,
            cache: None,
            redirect: None,
            home: None,
        };

        let mut cx = Cx::new(&fs, paths, RelativePath::new(""), &templating);
        cx.home = Some(dir.clone());

        let doc = manifest::parse(config).unwrap();
        cx.version.set(ManifestVersion::of(&doc).unwrap());

        if let Ok((base, repos)) = load_base(&mut cx, manifest::root(&doc).unwrap()) {
            let config = super::Config {
                base,
                repos: repos.into_iter().map(|(path, (_, c))| (path, c)).collect(),
                defaults,
                lint_overrides: super::IdSet::default(),
                outdated: Vec::new(),
            };

            f(&config);
        }

        cx.warnings.borrow().iter().map(|e| e.to_string()).collect()
    }

    /// The ids of the lib and readme badges for the repo at `path`.
    fn badge_ids(config: &super::Config<'_>, path: &str) -> (Vec<String>, Vec<String>) {
        crate_badge_ids(config, path, "any")
    }

    /// The ids of the lib and readme badges for a crate of the repo at `path`.
    fn crate_badge_ids(
        config: &super::Config<'_>,
        path: &str,
        krate: &str,
    ) -> (Vec<String>, Vec<String>) {
        let repo = crate::model::RepoRef::for_test(path, None);
        let ids = |b: &super::ConfigBadge| b.id.clone().unwrap_or_default();
        let lib = config.lib_badges(&repo, krate).map(ids).collect();
        let readme = config.readme_badges(&repo, krate).map(ids).collect();
        (lib, readme)
    }

    const BADGE_DEFINITIONS: &str = r#"
[[badge]]
id = "a"

[[badge]]
id = "b"

[[badge]]
id = "c"
enabled = false
"#;

    #[test]
    fn badges_selection_applies_before_lib_and_readme_badges() {
        let defaults = Table::new();

        let config = format!(
            "badges = [\"-a\", \"+c\"]\nlib_badges = [\"+a\"]\nreadme_badges = [\"-c\"]\n{BADGE_DEFINITIONS}"
        );

        let mut out = None;
        let errors = load_badges_config(&config, &defaults, |c| out = Some(badge_ids(c, "")));
        assert_eq!(errors, Vec::<String>::new());
        let (lib, readme) = out.unwrap();
        assert_eq!(lib, ["a", "b", "c"]);
        assert_eq!(readme, ["b"]);
    }

    #[test]
    fn badges_selection_layers_with_repo() {
        let defaults = Table::new();

        // The repo's `badges` overrides the base's `lib_badges` and
        // `readme_badges`, and its own `lib_badges` overrides its `badges`.
        let config = format!(
            "lib_badges = [\"-a\"]\nreadme_badges = [\"+c\"]\n{BADGE_DEFINITIONS}\n[repo.\"sub\"]\nbadges = [\"+a\", \"-c\"]\nlib_badges = [\"-b\"]\n"
        );

        let mut out = None;
        let errors = load_badges_config(&config, &defaults, |c| {
            out = Some((badge_ids(c, ""), badge_ids(c, "sub")));
        });
        assert_eq!(errors, Vec::<String>::new());
        let ((lib, readme), (sub_lib, sub_readme)) = out.unwrap();
        assert_eq!(lib, ["b"]);
        assert_eq!(readme, ["a", "b", "c"]);
        assert_eq!(sub_lib, ["a"]);
        assert_eq!(sub_readme, ["a", "b"]);
    }

    #[test]
    fn badges_selection_merges_like_layers() {
        use super::{ConfigBadge, IdSet, RepoConfig};

        let set = |ids: &[&str]| -> IdSet { ids.iter().map(|id| id.parse().unwrap()).collect() };

        let badge = |id: &str, enabled| ConfigBadge {
            id: Some(id.to_owned()),
            enabled,
            condition: None,
            markdown: None,
            html: None,
        };

        let wants = |c: &RepoConfig, id: &str, enabled| {
            let b = badge(id, enabled);
            (
                c.wants_lib_badge(&b, enabled),
                c.wants_readme_badge(&b, enabled),
            )
        };

        // A later layer's `badges` overrides an earlier `lib_badges`.
        let mut under = RepoConfig {
            lib_badges: set(&["-a"]),
            readme_badges: set(&["+c"]),
            ..RepoConfig::default()
        };

        under.merge_with(RepoConfig {
            select_badges: set(&["+a", "-c"]),
            ..RepoConfig::default()
        });

        assert_eq!(wants(&under, "a", true), (true, true));
        assert_eq!(wants(&under, "c", false), (false, false));

        // A later layer's `lib_badges` overrides an earlier `badges`, in
        // both directions, leaving the readme alone.
        let mut under = RepoConfig {
            select_badges: set(&["-a", "+c"]),
            ..RepoConfig::default()
        };

        under.merge_with(RepoConfig {
            lib_badges: set(&["+a", "-c"]),
            ..RepoConfig::default()
        });

        assert_eq!(wants(&under, "a", true), (true, false));
        assert_eq!(wants(&under, "c", false), (false, true));

        // A later layer's `badges` overrides an earlier `badges`.
        let mut under = RepoConfig {
            select_badges: set(&["-a", "+c"]),
            ..RepoConfig::default()
        };

        under.merge_with(RepoConfig {
            select_badges: set(&["+a", "-c"]),
            ..RepoConfig::default()
        });

        assert_eq!(wants(&under, "a", true), (true, true));
        assert_eq!(wants(&under, "a", false), (true, true));
        assert_eq!(wants(&under, "c", true), (false, false));
        assert_eq!(wants(&under, "c", false), (false, false));
    }

    #[test]
    fn id_set_later_entries_win() {
        use super::IdSet;

        let set: IdSet = ["-a", "+a", "+b", "-b"]
            .iter()
            .map(|id| id.parse().unwrap())
            .collect();

        assert!(set.is_enabled("a", false));
        assert!(!set.is_enabled("b", true));

        let mut under: IdSet = ["-a", "+b"].iter().map(|id| id.parse().unwrap()).collect();
        under.merge_with(["+a", "-b"].iter().map(|id| id.parse().unwrap()).collect());

        for enabled in [true, false] {
            assert!(under.is_enabled("a", enabled));
            assert!(!under.is_enabled("b", enabled));
        }
    }

    #[test]
    fn badges_tables_are_still_definitions() {
        let defaults = Table::new();

        let config = "lib_badges = [\"+c\"]\n[[badges]]\nid = \"a\"\n[[badges]]\nid = \"c\"\nenabled = false\n";

        let mut out = None;
        let errors = load_badges_config(config, &defaults, |c| out = Some(badge_ids(c, "")));
        assert_eq!(errors, Vec::<String>::new());
        let (lib, readme) = out.unwrap();
        assert_eq!(lib, ["a", "c"]);
        assert_eq!(readme, ["a"]);
    }

    #[test]
    fn badge_and_badges_tables_together_is_an_error() {
        let defaults = Table::new();

        let config = "[[badge]]\nid = \"a\"\n[[badges]]\nid = \"b\"\n";
        let errors = load_badges_config(config, &defaults, |_| {});
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert!(
            errors[0].contains("badges are defined in both `[[badge]]` and `[[badges]]`"),
            "{errors:?}"
        );
    }

    #[test]
    fn badges_mixing_tables_and_ids_is_an_error() {
        let defaults = Table::new();

        let config = "badges = [\"+a\", { id = \"b\" }]\n";
        let errors = load_badges_config(config, &defaults, |_| {});
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert!(errors[0].contains("got a mix of both"), "{errors:?}");

        let config = "badges = [\"a\"]\n";
        let errors = load_badges_config(config, &defaults, |_| {});
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert!(
            errors[0].contains("expected `+` and `-` in id"),
            "{errors:?}"
        );
    }

    #[test]
    fn groups_layer_with_repo() {
        let defaults = Table::new();

        let errors = load_badges_config(
            r#"
groups = ["web"]
auto_groups = false

[repo."a"]
groups = ["core", "web"]
auto_groups = true

[repo."b"]
"#,
            &defaults,
            |config| {
                let layers = |path: &str| {
                    let layers = config.repos_at(RelativePath::new(path));
                    let mut merged = super::RepoConfig::default();
                    layers.cloned().for_each(|layer| merged.merge_with(layer));
                    (Vec::from_iter(merged.groups), merged.auto_groups)
                };

                let names = |names: &[&str]| Vec::from_iter(names.iter().map(|n| n.to_string()));
                assert_eq!(layers("a"), (names(&["core", "web"]), Some(true)));
                assert_eq!(layers("b"), (names(&["web"]), Some(false)));
                assert_eq!(Vec::from_iter(config.groups()), ["core", "rust", "web"]);
            },
        );

        assert!(errors.is_empty(), "{errors:?}");
    }

    #[test]
    fn groups_validation() {
        let defaults = Table::new();
        let load = |config: &str| load_badges_config(config, &defaults, |_| {});

        assert!(load("groups = [\"rust\", \"A_1\"]").is_empty());

        for (name, expected) in [
            ("", "invalid group name ``"),
            ("my-group", "invalid group name `my-group`"),
            ("@web", "invalid group name `@web`"),
            ("å", "invalid group name `å`"),
            ("all", "reserved for the built-in set `@all`"),
            ("dirty", "reserved for the built-in set `@dirty`"),
            ("outdated", "reserved for the built-in set `@outdated`"),
            ("cached", "reserved for the built-in set `@cached`"),
            ("unreleased", "reserved for the built-in set `@unreleased`"),
        ] {
            for section in ["", "[repo.\"a\"]\n"] {
                let errors = load(&format!("{section}groups = [\"ok\", \"{name}\"]"));
                assert_eq!(errors.len(), 1, "{name}: {errors:?}");
                assert!(errors[0].contains(expected), "{errors:?}");
                assert!(errors[0].contains("groups[1]"), "{errors:?}");
            }
        }

        let errors = load("auto_groups = \"no\"");
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert!(
            errors[0].contains("auto_groups: expected boolean"),
            "{errors:?}"
        );
    }

    #[test]
    fn lints_selection_and_variables_layer_with_repo() {
        let defaults = Table::new();
        let config = "\
lints = [\"-ci-non-lib-all-features\"]

[lint.ci-feature-combos]
level = \"pedantic\"

[repo.\"sub\"]
lints = [\"+ci-non-lib-all-features\", \"-ci-feature-exists\"]

[repo.\"sub\".lint.ci-feature-combos]
level = \"standard\"
";
        let mut root_state = None;
        let mut sub_state = None;

        let errors = load_badges_config(config, &defaults, |c| {
            let root = crate::model::RepoRef::for_test("", None);
            let sub = crate::model::RepoRef::for_test("sub", None);
            root_state = Some((
                c.is_enabled(&root, "ci-non-lib-all-features"),
                c.is_enabled(&root, "ci-feature-exists"),
                c.lint_str(&root, "ci-feature-combos", "level")
                    .map(str::to_owned),
            ));
            sub_state = Some((
                c.is_enabled(&sub, "ci-non-lib-all-features"),
                c.is_enabled(&sub, "ci-feature-exists"),
                c.lint_str(&sub, "ci-feature-combos", "level")
                    .map(str::to_owned),
            ));
        });

        assert!(errors.is_empty(), "{errors:?}");
        assert_eq!(root_state, Some((false, true, Some("pedantic".into()))));
        assert_eq!(sub_state, Some((true, false, Some("standard".into()))));
    }

    /// The settings for a crate win over those of the repo in every layer, and
    /// are merged by the rules of each setting.
    #[test]
    fn crate_settings_layer_over_repo() {
        let defaults = Table::new();
        let config = r#"
license = "base"
authors = ["base"]

[crate.a]
license = "base a"
authors = ["base a"]

[crate.b]
license = "base b"

[repo."sub"]
license = "sub"
authors = ["sub"]

[repo."sub".crate.a]
authors = ["sub a"]

[repo."sub".crate.b]
license = "sub b"
"#;
        let mut found = Vec::new();

        let errors = load_badges_config(config, &defaults, |c| {
            for path in ["", "sub"] {
                let repo = crate::model::RepoRef::for_test(path, None);

                for name in ["a", "b", "c"] {
                    found.push((
                        path,
                        name,
                        c.license(&repo, name).to_owned(),
                        c.authors(&repo, name).join(", "),
                    ));
                }
            }
        });

        assert!(errors.is_empty(), "{errors:?}");

        let expected = [
            ("", "a", "base a", "base, base a"),
            ("", "b", "base b", "base"),
            ("", "c", "base", "base"),
            ("sub", "a", "base a", "base, sub, base a, sub a"),
            ("sub", "b", "sub b", "base, sub"),
            ("sub", "c", "sub", "base, sub"),
        ];

        assert_eq!(
            found,
            expected.map(|(path, name, license, authors)| (
                path,
                name,
                license.to_owned(),
                authors.to_owned()
            ))
        );
    }

    #[test]
    fn crate_without_any_license_uses_the_default() {
        let defaults = Table::new();

        let errors = load_badges_config("[crate.a]\nlicense = \"MIT\"\n", &defaults, |c| {
            let repo = crate::model::RepoRef::for_test("", None);
            assert_eq!(c.license(&repo, "a"), "MIT");
            assert_eq!(c.license(&repo, "b"), super::DEFAULT_LICENSE);
        });

        assert!(errors.is_empty(), "{errors:?}");
    }

    /// Settings which can't be set for a crate are skipped with a warning, and
    /// the rest of the table is kept.
    #[test]
    fn crate_tables_refuse_other_settings() {
        let defaults = Table::new();
        let repo_only = "can only be set for the repo, not for a single crate";

        for (setting, key, expected) in [
            ("branch = \"main\"", ".branch", repo_only),
            ("workflows.ci.disable = true", ".workflows", repo_only),
            ("crate.b.license = \"MIT\"", ".crate", repo_only),
            ("os = [\"linux\"]", ".os", repo_only),
            ("upgrade.exclude = [\"serde\"]", ".upgrade", repo_only),
            ("package.binaries = true", ".package", repo_only),
            ("build.binary = \"app\"", ".build", repo_only),
            ("deploy.user = \"app\"", ".deploy", repo_only),
            ("install.binary = \"app\"", ".install", repo_only),
            ("licence = \"MIT\"", "", "got unsupported key: licence"),
        ] {
            let config = format!("[crate.a]\nlicense = \"MIT\"\n{setting}\n");

            let errors = load_badges_config(&config, &defaults, |c| {
                let repo = crate::model::RepoRef::for_test("", None);
                assert_eq!(c.license(&repo, "a"), "MIT");
                assert_eq!(c.base.crates["a"].config.branch, None);
            });

            assert_eq!(errors.len(), 1, "{setting}: {errors:?}");
            assert!(
                errors[0].contains(&format!("crate.a{key}: {expected}")),
                "{setting}: {errors:?}"
            );
        }
    }

    /// The replacements of a crate are made beside those of its repo. A
    /// `crate` key in its table is refused without losing the replacement.
    #[test]
    fn crate_version_replacements_extend_those_of_repo() {
        let defaults = Table::new();
        let config = r#"
[[version]]
paths = ["repo"]
pattern = "(?P<version>.+)"

[[version]]
crate = "b"
paths = ["named"]
pattern = "(?P<version>.+)"

[[crate.a.version]]
crate = "b"
paths = ["own"]
pattern = "(?P<version>.+)"
"#;

        let errors = load_badges_config(config, &defaults, |c| {
            let repo = crate::model::RepoRef::for_test("", None);

            let replacements = |krate| {
                c.version(&repo, krate)
                    .into_iter()
                    .map(|r| {
                        let paths = r.paths.iter().map(|p| p.as_str()).collect::<String>();
                        (paths, r.package_name.as_deref())
                    })
                    .collect::<Vec<_>>()
            };

            let repo_wide = [("repo".to_owned(), None), ("named".to_owned(), Some("b"))];
            let own = ("own".to_owned(), None);

            assert_eq!(replacements("a"), [&repo_wide[..], &[own]].concat());
            assert_eq!(replacements("b"), repo_wide);
        });

        assert_eq!(errors.len(), 1, "{errors:?}");
        assert!(
            errors[0].contains("crate.a.version[0].crate: the crate is already named"),
            "{errors:?}"
        );
    }

    /// The `badges` of a crate override the `lib_badges` and `readme_badges`
    /// of its repo, and badges can be defined for a single crate.
    #[test]
    fn crate_badges_layer_over_repo() {
        let defaults = Table::new();

        let config = format!(
            "lib_badges = [\"-a\"]\nreadme_badges = [\"+c\"]\n{BADGE_DEFINITIONS}\n\
             [crate.one]\nbadges = [\"+a\", \"-c\"]\nlib_badges = [\"-b\"]\n\
             [[crate.one.badge]]\nid = \"d\"\n\
             [repo.\"sub\".crate.one]\nreadme_badges = [\"-d\"]\n"
        );

        let mut out = Vec::new();

        let errors = load_badges_config(&config, &defaults, |c| {
            for (path, krate) in [("", "one"), ("sub", "one"), ("", "two")] {
                let (lib, readme) = crate_badge_ids(c, path, krate);
                out.push((lib.concat(), readme.concat()));
            }
        });

        assert_eq!(errors, Vec::<String>::new());

        let expected = [("ad", "abd"), ("ad", "ab"), ("b", "abc")];
        assert_eq!(
            out,
            expected.map(|(lib, readme)| (lib.to_owned(), readme.to_owned()))
        );
    }

    #[test]
    fn crate_lints_layer_over_repo() {
        let defaults = Table::new();
        let config = r#"
disabled = ["readme"]

[lint.cargo-documentation]
existing = "replace"

[crate.one]
lints = ["+readme"]
lint.cargo-documentation.existing = "keep"

[crate.two]
disabled = ["cargo-documentation"]
"#;

        let errors = load_badges_config(config, &defaults, |c| {
            let repo = crate::model::RepoRef::for_test("", None);

            for (krate, readme, documentation, existing) in [
                ("one", true, true, "keep"),
                ("two", false, false, "replace"),
                ("three", false, true, "replace"),
            ] {
                assert_eq!(c.is_crate_enabled(&repo, krate, "readme"), readme);
                assert_eq!(
                    c.is_crate_enabled(&repo, krate, "cargo-documentation"),
                    documentation
                );
                assert_eq!(
                    c.crate_lint_str(&repo, krate, "cargo-documentation", "existing"),
                    Some(existing)
                );
            }

            assert!(!c.is_enabled(&repo, "readme"));
        });

        assert!(errors.is_empty(), "{errors:?}");
    }

    /// Lints which check the repo as a whole are skipped with a warning, and
    /// the others in the same setting are kept.
    #[test]
    fn crate_tables_refuse_repo_lints() {
        let defaults = Table::new();

        for (setting, key) in [
            ("disabled = [\"ci\", \"readme\"]", ".disabled[0]"),
            ("lints = [\"-readme\", \"-ci\"]", ".lints[1]"),
            (
                "disabled = [\"readme\"]\nlint.ci.level = \"pedantic\"",
                ".lint",
            ),
        ] {
            let config = format!("[crate.a]\n{setting}\n");

            let errors = load_badges_config(&config, &defaults, |c| {
                let repo = crate::model::RepoRef::for_test("", None);
                assert!(!c.is_crate_enabled(&repo, "a", "readme"), "{setting}");
                assert!(c.is_crate_enabled(&repo, "a", "ci"), "{setting}");
                assert!(c.base.crates["a"].config.lint.is_empty(), "{setting}");
            });

            assert_eq!(errors.len(), 1, "{setting}: {errors:?}");
            let expected = format!("crate.a{key}: lint `ci` checks the repo as a whole");
            assert!(errors[0].contains(&expected), "{setting}: {errors:?}");
        }
    }

    /// Every key of the top level is either allowed or refused for a crate
    /// with a reason.
    #[test]
    fn crate_keys_cover_the_top_level() {
        let (fs, dir) = memory();
        let templating = Templating::new().unwrap();

        let paths = Paths {
            root: &dir,
            current: None,
            config: None,
            cache: None,
            redirect: None,
            home: None,
        };

        let cx = Cx::new(&fs, paths, RelativePath::new(""), &templating);

        for key in [
            "name",
            "alias",
            "url",
            "os",
            "groups",
            "auto_groups",
            "branch",
            "workflows",
            "license",
            "authors",
            "documentation",
            "lib",
            "readme",
            "wordmark",
            "badge",
            "badges",
            "lib_badges",
            "readme_badges",
            "variables",
            "version",
            "version_group",
            "cargo_toml",
            "upgrade",
            "disabled",
            "lints",
            "lint",
            "package",
            "actions",
            "build",
            "deploy",
            "install",
            "crate",
        ] {
            let mut table = Table::from([(key, Value::from(true))]);
            _ = cx.repo_table(&mut table);
            assert!(table.is_empty(), "{key} is not a key of the top level");
            assert!(super::CrateKey::of(key).is_some(), "{key}");
        }
    }

    /// A crate which doesn't exist is only reported where the configuration is
    /// about the repo, since global settings apply to any number of them.
    #[test]
    fn unknown_crates_are_those_of_the_project() {
        let (fs, dir) = memory();
        let home = dir.join("home");
        let root = dir.join("project");
        let global_path = dir.join("config/kick/Kick.toml");
        fs.create_dir_all(root.join("sub")).unwrap();
        fs.create_dir_all(global_path.parent().unwrap()).unwrap();

        fs.write(
            &global_path,
            "[crate.shared]\nlicense = \"MIT\"\n[crate.both]\nlicense = \"MIT\"\n",
        )
        .unwrap();

        let global = Global::new(&fs, &global_path, &home, false);
        let templating = Templating::new().unwrap();
        let defaults = super::defaults();
        let known = std::collections::BTreeSet::from(["known"]);

        let unknown = |config: &str, path: &str| {
            fs.write(root.join("Kick.toml"), config).unwrap();

            let paths = Paths {
                root: &root,
                current: None,
                config: None,
                cache: None,
                redirect: None,
                home: None,
            };

            let loaded = super::load_all_with(&fs, paths, &templating, &defaults, Some(&global));
            assert!(loaded.errors.is_empty(), "{:?}", loaded.errors);
            assert!(loaded.warnings.is_empty(), "{:?}", loaded.warnings);

            let repo = crate::model::RepoRef::for_test(path, None);
            let unknown = loaded.config.unknown_crates(&repo, &known);
            unknown.into_iter().map(str::to_owned).collect::<Vec<_>>()
        };

        let crates = "[crate.known]\nlicense = \"MIT\"\n\
                      [crate.both]\nlicense = \"MIT\"\n\
                      [crate.typo]\nlicense = \"MIT\"\n";

        assert_eq!(unknown("", ""), Vec::<String>::new());
        assert_eq!(unknown(crates, ""), ["both", "typo"]);

        // The top level applies to every repo of the project.
        let repo = "[repo.\"sub\"]\nurl = \"https://example.com/sub\"\n\
                    [repo.\"sub\".crate.gone]\nlicense = \"MIT\"\n";
        assert_eq!(unknown(&format!("{crates}{repo}"), "sub"), ["gone"]);
    }

    #[test]
    fn lint_overrides_apply_on_top_of_config() {
        let defaults = Table::new();
        let mut config = super::Config {
            base: super::RepoConfig::default(),
            repos: std::collections::BTreeMap::new(),
            defaults: &defaults,
            lint_overrides: super::IdSet::default(),
            outdated: Vec::new(),
        };
        let root = crate::model::RepoRef::for_test("", None);

        assert!(!config.is_enabled(&root, "ci-feature-matrix"));
        assert!(config.is_enabled(&root, "ci-non-lib-all-features"));

        config
            .apply_lint_overrides(&[
                "ci-feature-matrix".into(),
                "+ci-feature-exists-fix".into(),
                "-ci-non-lib-all-features".into(),
            ])
            .unwrap();

        assert!(config.is_enabled(&root, "ci-feature-matrix"));
        assert!(config.is_enabled(&root, "ci-feature-exists-fix"));
        assert!(!config.is_enabled(&root, "ci-non-lib-all-features"));

        let err = config
            .apply_lint_overrides(&["no-such-lint".into()])
            .unwrap_err();
        assert!(err.to_string().contains("unknown lint `no-such-lint`"));
    }

    #[test]
    fn lints_validation_rejects_unknown_ids_and_vars() {
        let defaults = Table::new();

        let errors = load_badges_config("lints = [\"-bogus\"]\n", &defaults, |_| {});
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert!(errors[0].contains("unknown lint `bogus`"), "{errors:?}");

        // Unknown `[lint.*]` sections and variables only warn and do not fail loading.
        let errors = load_badges_config("[lint.bogus]\nlevel = \"pedantic\"\n", &defaults, |_| {});
        assert!(errors.is_empty(), "{errors:?}");

        let errors = load_badges_config(
            "[lint.ci-feature-combos]\nunknown = \"x\"\n",
            &defaults,
            |_| {},
        );
        assert!(errors.is_empty(), "{errors:?}");

        let errors = load_badges_config(
            "[lint.ci-feature-combos]\nlevel = \"ultra\"\n",
            &defaults,
            |_| {},
        );
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert!(errors[0].contains("invalid value `ultra`"), "{errors:?}");

        let errors = load_badges_config(
            "[lint.ci-feature-combos]\nrequired_features = \"alloc\"\n",
            &defaults,
            |_| {},
        );
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert!(
            errors[0].contains("expected array of strings"),
            "{errors:?}"
        );

        let errors = load_badges_config(
            "[lint.ci-feature-combos]\nrequired_features = [123]\n",
            &defaults,
            |_| {},
        );
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert!(
            errors[0].contains("expected array of strings"),
            "{errors:?}"
        );

        let mut req = None;
        let errors = load_badges_config(
            "[lint.ci-feature-combos]\nrequired_features = [\"alloc\"]\n",
            &defaults,
            |c| {
                let root = crate::model::RepoRef::for_test("", None);
                req = Some(c.lint_string_list(&root, "ci-feature-combos", "required_features"));
            },
        );
        assert!(errors.is_empty(), "{errors:?}");
        assert_eq!(req, Some(vec!["alloc".to_owned()]));

        let mut excluded = None;
        let errors = load_badges_config(
            "[lint.ci-action-versions]\nexclude = [\"dtolnay/rust-toolchain\"]\n",
            &defaults,
            |c| {
                let root = crate::model::RepoRef::for_test("", None);
                excluded = Some(c.lint_string_list(&root, "ci-action-versions", "exclude"));
            },
        );
        assert!(errors.is_empty(), "{errors:?}");
        assert_eq!(excluded, Some(vec!["dtolnay/rust-toolchain".to_owned()]));
    }

    /// A shared template which was converted along with another file is read
    /// as it is written.
    #[test]
    fn converted_template_of_outdated_file() {
        let (fs, dir) = memory();
        let templating = Templating::new().unwrap();
        let defaults = super::defaults();

        let paths = Paths {
            root: &dir,
            current: None,
            config: None,
            cache: None,
            redirect: None,
            home: None,
        };

        fs.write(dir.join("Kick.toml"), "readme = \"shared.md\"\n")
            .unwrap();

        for (template, notices) in [
            ("{% if body %}{{body}}{% endif %}", 1),
            ("{{#if body}}{{body}}{{/if}}", 0),
        ] {
            fs.write(dir.join("shared.md"), template).unwrap();

            let loaded = super::load_all(&fs, paths, &templating, &defaults);
            assert!(loaded.warnings.is_empty(), "{:?}", loaded.warnings);
            assert_eq!(loaded.notices.len(), notices, "{:?}", loaded.notices);

            for notice in &loaded.notices {
                let notice = notice.to_string();
                assert!(notice.contains("shared.md"), "{notice}");
                assert!(notice.contains("Kick.toml"), "{notice}");
            }

            let readme = loaded.config.base.readme.as_ref().unwrap();
            let data = std::collections::BTreeMap::from([("body", "text")]);
            assert_eq!(readme.render(&data).unwrap(), "text");
        }
    }

    /// Problems with settings are warnings: the settings are skipped and the
    /// rest of the configuration is loaded. A file which is not valid TOML is
    /// still an error.
    #[test]
    fn bad_settings_are_skipped() {
        let (fs, dir) = memory();
        let templating = Templating::new().unwrap();
        let defaults = super::defaults();

        let paths = || Paths {
            root: &dir,
            current: None,
            config: None,
            cache: None,
            redirect: None,
            home: None,
        };

        fs.write(
            dir.join("Kick.toml"),
            r#"
unknown = 1
branch = "main"

[build]
binary = "app"
profile = 5
features = ["a", 1, "b"]
typo = true

[repo."repos/a"]
url = "https://example.com/a"
license = 42
"#,
        )
        .unwrap();

        let loaded = super::load_all(&fs, paths(), &templating, &defaults);
        assert!(loaded.errors.is_empty(), "{:?}", loaded.errors);

        let warnings = loaded
            .warnings
            .iter()
            .map(|e| e.to_string())
            .collect::<Vec<_>>();

        let expected = [
            ".build.profile: expected string, got integer",
            ".build.features[1]: expected string, got integer",
            ".build: got unsupported key: typo",
            ": got unsupported key: unknown",
            "license: expected string, got integer",
        ];

        assert_eq!(warnings.len(), expected.len(), "{warnings:?}");

        for expected in expected {
            assert!(
                warnings
                    .iter()
                    .any(|w| w.contains("Kick.toml") && w.contains(expected)),
                "{expected}: {warnings:?}"
            );
        }

        assert!(loaded.sources[0].errors.is_empty());
        assert_eq!(loaded.sources[0].warnings.len(), expected.len());

        let config = super::load(&fs, paths(), &templating, &defaults).unwrap();
        assert_eq!(config.base.branch.as_deref(), Some("main"));

        let build = &config.base.build;
        assert_eq!(build.binary.as_deref(), Some("app"));
        assert_eq!(build.profile, None);
        assert_eq!(build.features, ["a", "b"]);

        let repo = &config.repos[RelativePath::new("repos/a")];
        assert_eq!(repo.urls.len(), 1);
        assert_eq!(repo.license, None);

        fs.write(dir.join("Kick.toml"), "[build\nbinary = \"app\"\n")
            .unwrap();

        let loaded = super::load_all(&fs, paths(), &templating, &defaults);
        assert_eq!(loaded.errors.len(), 1, "{:?}", loaded.errors);
        assert!(loaded.warnings.is_empty(), "{:?}", loaded.warnings);
        assert!(super::load(&fs, paths(), &templating, &defaults).is_err());
    }

    #[test]
    fn unreadable_files_are_not_missing() {
        let memory = Memory::new();
        let fs = Filesystem::from(memory.clone());
        let templating = Templating::new().unwrap();
        let defaults = super::defaults();

        let paths = Paths {
            root: Path::new("/project"),
            current: None,
            config: None,
            cache: None,
            redirect: None,
            home: None,
        };

        let global_path = Path::new("/kick/Kick.toml");
        let global = Global::new(&fs, global_path, Path::new("/home"), true);

        for (path, global) in [
            (Path::new("/project/Kick.toml"), None),
            (global_path, Some(&global)),
        ] {
            let load = || super::load_all_with(&fs, paths, &templating, &defaults, global);

            let loaded = load();
            assert!(loaded.errors.is_empty(), "{:?}", loaded.errors);
            assert_eq!(loaded.sources[0].state, SourceState::Missing);

            memory.put(path, b"kick = \"1.0\"\n").unwrap();
            let _ = memory.fail_reads(0, 1, ErrorKind::PermissionDenied);
            let loaded = load();
            assert_eq!(loaded.errors.len(), 1, "{:?}", loaded.errors);
            assert_eq!(loaded.sources[0].state, SourceState::Invalid);

            let loaded = load();
            assert!(loaded.errors.is_empty(), "{:?}", loaded.errors);
            assert_eq!(loaded.sources[0].state, SourceState::Loaded);
        }
    }

    #[test]
    fn distribution_is_read_from_os_release() {
        let memory = Memory::new();
        let fs = Filesystem::from(memory.clone());
        assert_eq!(Distribution::linux_distribution(&fs), None);

        for (content, expected) in [
            ("NAME=\"Fedora Linux\"\n", None),
            (
                "NAME=\"Fedora Linux\"\nVERSION_ID=43\nID=fedora\n",
                Some(Distribution::Fedora),
            ),
            ("ID=arch\n", Some(Distribution::Other)),
        ] {
            memory.put("/etc/os-release", content.as_bytes()).unwrap();
            assert_eq!(Distribution::linux_distribution(&fs), expected, "{content}");
        }
    }
}
