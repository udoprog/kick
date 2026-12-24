use std::collections::{HashMap, HashSet};
use std::env::consts::EXE_EXTENSION;
use std::fmt::{self, Write as _};
use std::io::{self, IsTerminal as _, Read, Write as _};
use std::ops::{ControlFlow, Deref};
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Output, Stdio};
use std::sync::Mutex;
use std::sync::mpsc::Receiver;

use crate::error::{Context, Error, Message as ErrorMessage, Result};
use clap::{Args, Parser};
use fanfare::Scope;
use relative_path::RelativePath;
use termcolor::WriteColor;

use crate::cargo::{self, BinTarget, Manifest};
use crate::cli::WithRepos;
use crate::cli::dangerous::{Affected, Dangerous};
use crate::cli::with_repos::repo_label;
use crate::config::{Build, ConfigCommand, Deploy, DeployFile, DeployKind, Section, SystemdScope};
use crate::ctxt::Ctxt;
use crate::glob::Glob;
use crate::manifest::{Table, Value};
use crate::model::Repo;
use crate::packaging::{self, Mode};
use crate::process::{self, Command, CommandLog};
use crate::shell::Shell;
use crate::systemd::{self, UnitKind};
use crate::terminal;

use self::events::Marker;
use self::follow::{Message, Script};
#[cfg(test)]
use self::plan::expand_home;
use self::plan::{Builtins, Dirs, Plan, local_home};
use self::state::{Checksum, State};
use self::steps::{Install, Sources, Steps, SysusersInstall};
use crate::tilde::Tilde;
use crate::workspace::{self, Crates};

mod events;
mod follow;
pub(crate) mod plan;
mod state;
mod steps;
pub(crate) mod trug;

/// The host a local deployment is reported as deploying to.
pub(crate) const LOCAL_HOST: &str = "localhost";
/// Remote commands which are always needed.
///
/// `tar` unpacks the files being deployed, which are streamed to the remote
/// host over the same ssh connection which installs them.
///
/// `stat` is used along with one of [`CHECKSUM_COMMANDS`] to find out what is
/// installed, so that only what differs is installed.
const REQUIRED_COMMANDS: &[&str] = &["install", "tar", "stat"];
/// Remote commands which calculate checksums, one of which is needed.
const CHECKSUM_COMMANDS: &[&str] = &["sha256sum", "shasum"];
/// Remote commands which are needed to install a systemd unit.
const SYSTEMD_COMMANDS: &[&str] = &["systemctl"];
/// Remote commands which are needed to install a sysusers.d file.
const SYSUSERS_COMMANDS: &[&str] = &["systemd-sysusers", "getent"];

/// The options shared by `kick install` and `kick deploy`.
#[derive(Default, Debug, Clone, Args)]
pub(crate) struct Common {
    /// The name of the binary to install.
    ///
    /// This overrides the `binary` option in the `[build]` section. By default
    /// `kick install` installs every bin target of the package being built,
    /// while `kick deploy` and an install with a systemd unit install its only
    /// one.
    pub(crate) binary: Option<String>,
    /// The profile to use, as defined in a `profiles.<name>` section.
    ///
    /// Defaults to the `default_profile` option of the section, or the only
    /// profile if there is just one. With several profiles and no default, you
    /// are asked which one to use when running in a terminal.
    ///
    /// Note that this is not the same as `--profile`, which is the cargo build
    /// profile.
    #[arg(long = "to", value_name = "PROFILE")]
    pub(crate) to: Option<String>,
    /// The cargo build profile, overrides the `profile` option in the
    /// `[build]` section.
    #[arg(long)]
    pub(crate) profile: Option<String>,
    /// The cargo package to build, overrides the `package` option in the
    /// `[build]` section.
    #[arg(long, value_name = "PACKAGE")]
    pub(crate) package: Option<String>,
    /// A feature to enable when building, can be used more than once and takes
    /// comma-separated lists.
    ///
    /// This is added to the `features` option in the `[build]` section, and
    /// has no effect if the build command is replaced through `commands`.
    #[arg(long = "features", value_name = "FEATURES")]
    pub(crate) features: Vec<String>,
    /// A command to run before the project is built, can be used more than
    /// once.
    ///
    /// This is added to the `pre_build` option in the `[build]` section.
    #[arg(long = "pre-build", value_name = "COMMAND")]
    pub(crate) pre_build: Vec<String>,
    /// Do not build the project, which is what you want when the binary has
    /// already been built.
    #[arg(long)]
    pub(crate) no_build: bool,
    /// The directory the binary is installed into, overrides the `bin_dir`
    /// option.
    #[arg(long = "bin-dir", value_name = "DIR")]
    pub(crate) bin_dir: Option<String>,
    /// The arguments the installed service is started with.
    ///
    /// Can be used more than once, and each use is split on whitespace. This
    /// defines the `args` variable, which the built-in unit template appends
    /// to `ExecStart`, and overrides `args` in the `systemd` section. An
    /// argument which itself contains whitespace has to be specified through
    /// the variable instead.
    ///
    /// Since service arguments tend to start with `-`, values are taken as
    /// they are given, which means that `--args --user x` passes `--user x` to
    /// the service rather than being read as an option to `kick`.
    #[arg(long = "args", value_name = "ARGS", allow_hyphen_values = true)]
    pub(crate) args: Vec<String>,
    /// The user the installed service runs as.
    ///
    /// This defines the `user` variable, which the built-in unit template
    /// installs as a `User=` directive, and overrides `user` in the `systemd`
    /// section. Without it a system service runs as `root`, which is what
    /// systemd does in the absence of a `User=` directive.
    ///
    /// This is the user the service runs as, not the user a deployment logs in
    /// as, which is `--user`.
    #[arg(long = "service-user", value_name = "USER")]
    pub(crate) service_user: Option<String>,
    /// The group the installed service runs as.
    ///
    /// This defines the `group` variable, which the built-in unit template
    /// installs as a `Group=` directive. It defaults to `--service-user`,
    /// since a service which runs as a dedicated user conventionally has a
    /// group of the same name, unless `group` is set in the `systemd` section.
    #[arg(long)]
    pub(crate) group: Option<String>,
    /// Do not install the systemd unit.
    #[arg(long)]
    pub(crate) no_systemd: bool,
    /// Do not stop or start the service, which also skips the `post_install`
    /// and `post_start` commands.
    #[arg(long)]
    pub(crate) no_restart: bool,
    /// Install everything and restart the service even if nothing differs
    /// from what is already installed.
    ///
    /// Without it only the files which differ in contents or mode are
    /// installed, and the service is only restarted and the `post_install`
    /// and `post_start` commands only run when something changed, or when the
    /// last deployment didn't finish.
    #[arg(long)]
    pub(crate) force: bool,
    /// Print the commands which would be run instead of running them.
    ///
    /// Note that the access check of a deployment is still performed, since
    /// it does not modify the remote host.
    #[arg(long)]
    pub(crate) dry_run: bool,
    /// The level of the global `--verbose` flag.
    ///
    /// One level `-V` prints the plan, the systemd unit and what each file is
    /// compared to, along with the commands which are run like it does for any
    /// other command. Two levels `-VV` additionally passes `-v` to `ssh`.
    #[arg(skip)]
    pub(crate) verbose: u8,
}

#[derive(Default, Debug, Clone, Parser)]
pub(crate) struct Opts {
    #[command(flatten)]
    pub(crate) common: Common,
    /// A host to deploy to, can be used more than once.
    ///
    /// This replaces the `host` option in the `[deploy]` section rather than
    /// adding to it, and each host is deployed to in turn. A login user can be
    /// spelled out as part of the host, in which case it wins over `--user`.
    ///
    /// It is required when deploying over ssh with a configuration which sets no
    /// host, such as `kick deploy --to remote --host moore`.
    #[arg(long = "host", value_name = "HOST")]
    host: Vec<String>,
    /// The user to log into the hosts as, overrides the `user` option in the
    /// `[deploy]` section.
    ///
    /// This is the user the deployment is performed as, not the user the
    /// deployed service runs as, which is `--service-user`. It is ignored for
    /// a host which spells out a user of its own.
    #[arg(long)]
    user: Option<String>,
    /// Do not check that the remote host can be accessed before deploying.
    #[arg(long)]
    no_check: bool,
    /// Allow deploying more than one repo over ssh, by giving the phrase which
    /// is asked for without this option, like `deploy-3-repos`.
    ///
    /// A single repo never needs it, whatever its hosts, and neither does
    /// `--dry-run`.
    #[arg(long, value_name = "WHAT")]
    allow_dangerous: Option<String>,
}

impl Opts {
    /// Options for an install, which has no remote options.
    pub(crate) fn local(common: Common) -> Self {
        Self {
            common,
            ..Self::default()
        }
    }
}

impl Deref for Opts {
    type Target = Common;

    #[inline]
    fn deref(&self) -> &Self::Target {
        &self.common
    }
}

/// Print a block of `#` prefixed lines describing what is being done.
fn details<'a>(
    o: &mut dyn io::Write,
    title: &str,
    lines: impl IntoIterator<Item = &'a str>,
) -> Result<()> {
    writeln!(o, "# {title}:").context(ErrorMessage::WritingOutput)?;

    for line in lines {
        if line.is_empty() {
            writeln!(o, "#").context(ErrorMessage::WritingOutput)?;
        } else {
            writeln!(o, "#   {line}").context(ErrorMessage::WritingOutput)?;
        }
    }

    Ok(())
}

pub(crate) fn entry<'repo>(with_repos: &mut WithRepos<'repo>, opts: &Opts) -> Result<()> {
    // NB: Every repo is planned before any of them is deployed, since how many
    // there are decides whether to go ahead at all.
    let plans = plan_repos(with_repos.scope(), with_repos.cx(), opts);
    let would_need = confirm(with_repos.cx(), &plans, opts)?;
    let plans = Mutex::new(plans);

    with_repos.run(
        "deploy",
        format_args!("deploy: {opts:?}"),
        |scope, cx, repo| {
            let planned = plans
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(repo.path())
                .ok_or_else(|| Error::new(ErrorMessage::MissingDeploymentPlan))??;

            let mut buf = terminal::stdout_buffer();
            let result = deploy(scope, &mut buf, cx, opts, repo, &planned);
            terminal::write_output(scope, buf.as_slice(), &[]);
            result
        },
    )?;

    if let Some(phrase) = would_need {
        tracing::info!("Deploying this for real needs `--allow-dangerous {phrase}`");
    }

    Ok(())
}

/// The plan of each repo, or why it can't be deployed.
type Plans<'repo> = HashMap<&'repo RelativePath, Result<Planned>>;

/// Plan the deployment of every selected repo, asking for profiles as needed.
fn plan_repos<'repo>(scope: &Scope, cx: &Ctxt<'repo>, opts: &Opts) -> Plans<'repo> {
    cx.repos()
        .map(|repo| {
            let span = tracing::info_span!(
                "repo",
                sources = repo.sources().to_string(),
                path = repo_label(cx, repo.path())
            );

            let planned = span.in_scope(|| Planned::new(scope, cx, opts, repo, Section::Deploy));
            (repo.path(), planned)
        })
        .collect()
}

/// Fail if more than one repo would be deployed over ssh, unless the phrase
/// for it has been given.
///
/// A dry run is always let through, and returns the phrase which is needed to
/// deploy for real, if any.
fn confirm(cx: &Ctxt<'_>, plans: &Plans<'_>, opts: &Opts) -> Result<Option<String>> {
    let affected = cx
        .repos()
        .filter_map(|repo| {
            let Planned { plan, targets } = plans.get(repo.path())?.as_ref().ok()?;

            if plan.kind != DeployKind::Ssh {
                return None;
            }

            let profile = plan.selected.iter().map(|name| format!("profile `{name}`"));
            let hosts = targets.iter().map(|target| target.ssh.clone());
            Some(Affected::repo(cx, repo, profile.chain(hosts).collect()))
        })
        .collect::<Vec<_>>();

    let count = affected.len();
    let s = if count == 1 { "" } else { "s" };

    let dangerous = Dangerous {
        action: format!("deploy {count} repo{s} over ssh"),
        phrase: format!("deploy-{count}-repos"),
        threshold: 1,
        affected,
    };

    if opts.dry_run {
        return Ok(dangerous.required().map(str::to_owned));
    }

    dangerous.check(opts.allow_dangerous.as_deref())?;
    Ok(None)
}

/// Which profile a deployment uses.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Choice<'a> {
    /// No profiles are defined, so the `[deploy]` section is used as it is.
    Base,
    /// The named profile.
    Profile(&'a str),
    /// Several profiles are defined and none is selected, so the user has to
    /// be asked which one to use.
    Ask(Vec<&'a str>),
}

/// The names of the defined profiles as a comma-separated list.
fn profile_names(config: &Deploy) -> String {
    config
        .profiles
        .keys()
        .map(|name| format!("`{name}`"))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Pick the profile to deploy.
///
/// `--to` wins, followed by `default_profile`, followed by the only profile
/// there is. With several profiles and nothing to pick between them, the user
/// is asked if `interactive` is set, and it is an error otherwise.
pub(crate) fn choose_profile<'a>(
    config: &'a Deploy,
    section: Section,
    to: Option<&'a str>,
    interactive: bool,
) -> Result<Choice<'a>> {
    let section = section.as_str();

    if let Some(to) = to {
        if config.profiles.is_empty() {
            return Err(ErrorMessage::DeployNoProfilesDefined {
                section: section.to_owned(),
                profile: to.to_owned(),
            }
            .into());
        }

        if !config.profiles.contains_key(to) {
            return Err(ErrorMessage::DeployUnknownProfile {
                section: section.to_owned(),
                profile: to.to_owned(),
                available: profile_names(config),
            }
            .into());
        }

        return Ok(Choice::Profile(to));
    }

    if config.profiles.is_empty() {
        if let Some(default) = &config.default_profile {
            return Err(ErrorMessage::DeployDefaultProfileNoneDefined {
                section: section.to_owned(),
                default: default.clone(),
            }
            .into());
        }

        return Ok(Choice::Base);
    }

    if let Some(default) = &config.default_profile {
        if !config.profiles.contains_key(default) {
            return Err(ErrorMessage::DeployDefaultProfileUnknown {
                section: section.to_owned(),
                default: default.clone(),
                available: profile_names(config),
            }
            .into());
        }

        return Ok(Choice::Profile(default));
    }

    let mut names = config.profiles.keys().map(String::as_str);

    if let (Some(name), None) = (names.next(), names.next()) {
        return Ok(Choice::Profile(name));
    }

    if interactive {
        return Ok(Choice::Ask(
            config.profiles.keys().map(String::as_str).collect(),
        ));
    }

    Err(ErrorMessage::DeployAmbiguousProfile {
        section: section.to_owned(),
        available: profile_names(config),
    }
    .into())
}

/// Ask the user which of the given profiles to deploy.
fn ask_profile<'a>(label: &str, names: &[&'a str]) -> Result<&'a str> {
    let stdin = std::io::stdin();
    let mut stderr = std::io::stderr();

    writeln!(stderr, "Multiple profiles are defined in {label}:")
        .context(ErrorMessage::WritingOutput)?;

    for (index, name) in names.iter().enumerate() {
        writeln!(stderr, "  {}) {name}", index.saturating_add(1))
            .context(ErrorMessage::WritingOutput)?;
    }

    loop {
        write!(stderr, "Profile to use [1-{}]: ", names.len())
            .context(ErrorMessage::WritingOutput)?;
        stderr.flush().context(ErrorMessage::WritingOutput)?;

        let mut line = String::new();

        if stdin
            .read_line(&mut line)
            .context(ErrorMessage::ReadingInput)?
            == 0
        {
            return Err(ErrorMessage::DeployNoProfileSelected.into());
        }

        let line = line.trim();

        if let Ok(index) = line.parse::<usize>()
            && let Some(name) = index.checked_sub(1).and_then(|index| names.get(index))
        {
            return Ok(name);
        }

        if let Some(name) = names.iter().find(|name| **name == line) {
            return Ok(name);
        }

        writeln!(stderr, "No such profile `{line}`").context(ErrorMessage::WritingOutput)?;
    }
}

/// Warn about options which have no effect on a local deployment.
fn warn_ignored_for_local(layer: &Deploy, opts: &Opts, what: &str) {
    let mut ignored = Vec::new();

    if !layer.host.is_empty() {
        ignored.push("host");
    }

    if layer.user.is_some() {
        ignored.push("user");
    }

    if layer.port.is_some() {
        ignored.push("port");
    }

    if layer.identity_file.is_some() {
        ignored.push("identity_file");
    }

    if !layer.options.is_empty() {
        ignored.push("options");
    }

    if layer.staging_dir.is_some() {
        ignored.push("staging_dir");
    }

    if !ignored.is_empty() {
        tracing::warn!(
            "Ignoring {} in {what} since the deployment is local",
            ignored
                .iter()
                .map(|key| format!("`{key}`"))
                .collect::<Vec<_>>()
                .join(", ")
        );
    }

    if !opts.host.is_empty() {
        tracing::warn!("Ignoring `--host` since the deployment is local");
    }

    if opts.user.is_some() {
        tracing::warn!("Ignoring `--user` since the deployment is local");
    }

    if opts.no_check {
        tracing::warn!(
            "Ignoring `--no-check` since there is no access check for a local deployment"
        );
    }
}

/// An install or a deployment which is ready to run, along with the hosts it
/// goes to.
pub(crate) struct Planned {
    plan: Plan,
    targets: Vec<Target>,
}

impl Planned {
    /// Resolve an install or a deployment, depending on the section which
    /// configures it.
    ///
    /// This might ask for the profile to use, but runs nothing and contacts no
    /// host.
    pub(crate) fn new(
        scope: &Scope,
        cx: &Ctxt<'_>,
        opts: &Opts,
        repo: &Repo,
        section: Section,
    ) -> Result<Self> {
        let base = match section {
            Section::Install => cx.config.install(repo),
            Section::Deploy => cx.config.deploy(repo),
        };

        let selected = select_profile(scope, cx, repo, &base, section, opts)?;

        let config = match &selected {
            Some(name) => {
                base.with_profile(name)
                    .with_context(|| ErrorMessage::DeployMissingProfile {
                        name: name.to_owned(),
                    })?
            }
            None => base.clone(),
        };

        let plan = Plan::new(
            section,
            &base,
            config,
            selected,
            &cx.config.build(repo),
            opts,
        );

        let targets = targets(&plan, &base, opts)?;
        check_systemd(&plan, opts)?;
        Ok(Self { plan, targets })
    }
}

/// Run a step, unless this is a dry run in which case there is nothing worth
/// showing.
fn step<T>(
    scope: &Scope,
    opts: &Opts,
    name: impl fmt::Display,
    f: impl FnOnce(&Scope) -> Result<T>,
) -> Result<T> {
    if opts.dry_run {
        return f(scope);
    }

    scope.step(name).run(f)
}

/// Show something which is worth it even if all went well, such as a warning
/// a command printed, with secrets hidden.
pub(super) fn show(scope: &Scope, output: &[u8]) {
    let output = output.strip_suffix(b"\n").unwrap_or(output);

    if output.is_empty() {
        return;
    }

    let _logs = scope.span().entered();
    let output = terminal::secrets().hide_bytes(output);

    for line in String::from_utf8_lossy(&output).lines() {
        tracing::info!(target: "kick", "{line}");
    }
}

/// Run a planned install or deployment.
#[tracing::instrument(skip_all)]
pub(crate) fn deploy(
    scope: &Scope,
    o: &mut dyn WriteColor,
    cx: &Ctxt<'_>,
    opts: &Opts,
    repo: &Repo,
    planned: &Planned,
) -> Result<()> {
    let Planned { plan, targets } = planned;

    // NB: Closes any connections the access check leaves open when dropped,
    // whether the deployment succeeds or not.
    let mut ssh = Ssh::new(scope, plan, opts)?;
    let homes = check_access(scope, o, opts, plan, targets, &mut ssh)?;

    let binaries = binaries(cx, repo, plan)?;

    // NB: Only an install without a unit has several binaries, so this is the
    // one a unit runs whenever there is a unit.
    let binary = match &binaries[..] {
        [binary] => Some(binary.as_str()),
        _ => None,
    };

    let root = cx.to_path(repo.path());
    let manifest_dir = workspace::manifest_dir(cx, repo);

    let unit_name = plan.unit_name(binary);
    let socket_name = plan.socket_name(unit_name.as_deref());
    let sysusers_file = plan.sysusers_file(unit_name.as_deref());

    let generated = generated_destinations(
        plan,
        &binaries,
        unit_name.as_deref(),
        socket_name.as_deref(),
        sysusers_file.as_deref(),
    );

    // NB: What a wildcard matches can change with the build, so this is checked
    // again once everything has been built.
    let mut destinations = generated.clone();
    destinations.extend(configured_destinations(cx, repo, plan, &root)?);
    check_destinations(targets, &homes, &destinations)?;

    if !opts.no_build {
        build_project(scope, o, opts, plan, &root, &manifest_dir)?;
    }

    // NB: The binaries which are installed, if kick installs them rather than
    // the configured commands.
    let mut installed = Vec::new();

    if !plan.custom {
        let target_dir = cargo::target_dir(scope, &manifest_dir);

        for binary in &binaries {
            let path = built_binary(opts, plan, &target_dir, binary)?;
            installed.push((path, binary.as_str()));
        }
    }

    let files = collect_files(cx, repo, plan, &root, &installed)?;

    check_staged(
        &files.uploads,
        unit_name.as_deref(),
        socket_name.as_deref(),
        sysusers_file.as_deref(),
    )?;

    let mut destinations = generated;
    destinations.extend(
        files
            .uploads
            .iter()
            .skip(installed.len())
            .zip(&files.installs)
            .map(|((path, _), (_, dest, _))| (path.tilde().to_string(), dest.clone())),
    );
    check_destinations(targets, &homes, &destinations)?;

    // The unit file is generated locally into a temporary directory so that it
    // can be uploaded under its expected name. Each host gets its own
    // directory, since the unit is rendered for the host it belongs to.
    #[allow(
        clippy::disallowed_methods,
        reason = "the files in it are uploaded with what cargo built"
    )]
    let temp = tempfile::TempDir::new().context(ErrorMessage::CreatingTempDir)?;

    let mut checksums = HashMap::new();

    // NB: A dry run compares nothing, and the binary might not be built.
    if !opts.dry_run {
        step(scope, opts, "reading the files to install", |_| {
            for (path, name) in &files.uploads {
                #[allow(clippy::disallowed_methods, reason = "cargo builds the binaries")]
                let checksum = std::fs::File::open(path)
                    .and_then(Checksum::of)
                    .with_context(|| ErrorMessage::ReadingFile(path.clone()))?;

                checksums.insert(name.clone(), checksum);
            }

            Ok(())
        })?;
    }

    let session = Session {
        opts,
        plan,
        ssh: &ssh,
        root: &root,
    };

    // NB: The global variables are visible to a custom unit template,
    // underneath the variables of the systemd section.
    let globals = cx.config.variables(repo);

    for (index, (target, home)) in targets.iter().zip(&homes).enumerate() {
        let home = home.as_deref();

        let dirs = plan
            .dirs
            .expand(home)
            .map_err(|value| missing_home(target, &value))?;

        let installs = files
            .installs
            .iter()
            .map(|(name, dest, mode)| {
                let dest = plan::expand_or_keep(dest, home)
                    .map_err(|value| missing_home(target, &value))?;
                Ok((name.clone(), dest, *mode))
            })
            .collect::<Result<Vec<_>>>()?;

        let mut uploads = files.uploads.clone();
        let mut checksums = checksums.clone();
        let mut sysusers = None;

        let units = match (&unit_name, binary) {
            (Some(name), Some(binary)) => {
                let units = render_units(
                    plan,
                    opts,
                    &globals,
                    target,
                    home,
                    &dirs,
                    binary,
                    name,
                    socket_name.as_deref(),
                )?;

                let dir = temp.path().join(index.to_string());

                #[allow(
                    clippy::disallowed_methods,
                    reason = "in a temporary directory, uploaded with what cargo built"
                )]
                std::fs::create_dir_all(&dir)
                    .with_context(|| ErrorMessage::CreatingDir(dir.clone()))?;

                for unit in units.socket.iter().chain([&units.service]) {
                    let path = dir.join(&unit.file_name);

                    #[allow(
                        clippy::disallowed_methods,
                        reason = "in a temporary directory, uploaded with what cargo built"
                    )]
                    std::fs::write(&path, &unit.contents)
                        .with_context(|| ErrorMessage::WritingFile(path.clone()))?;

                    checksums.insert(
                        unit.file_name.clone(),
                        Checksum::of(unit.contents.as_bytes())
                            .with_context(|| ErrorMessage::ReadingFile(path.clone()))?,
                    );
                    uploads.push((path, unit.file_name.clone()));
                }

                if let Some(file_name) = &sysusers_file {
                    let conf = render_sysusers(plan, &units, file_name)?;
                    let path = dir.join(&conf.file_name);

                    #[allow(
                        clippy::disallowed_methods,
                        reason = "in a temporary directory, uploaded with what cargo built"
                    )]
                    std::fs::write(&path, &conf.contents)
                        .with_context(|| ErrorMessage::WritingFile(path.clone()))?;

                    checksums.insert(
                        conf.file_name.clone(),
                        Checksum::of(conf.contents.as_bytes())
                            .with_context(|| ErrorMessage::ReadingFile(path.clone()))?,
                    );
                    uploads.push((path, conf.file_name.clone()));
                    sysusers = Some(conf);
                }

                Some(units)
            }
            _ => None,
        };

        let host = HostDeployment {
            target,
            dirs,
            binaries: installed.iter().map(|(_, binary)| *binary).collect(),
            installs,
            uploads,
            checksums,
            units,
            sysusers,
        };

        // NB: With `commands` installing the binary there might be nothing
        // left to do.
        if host.binaries.is_empty()
            && host.installs.is_empty()
            && host.units.is_none()
            && plan.config.post_install.is_empty()
            && plan.config.post_start.is_empty()
        {
            continue;
        }

        step(scope, opts, &target.host, |scope| {
            session.deploy(scope, o, index, &binaries, &host)
        })?;
    }

    Ok(())
}

/// Pick the profile to deploy, asking the user if needs be and they are there
/// to be asked.
fn select_profile(
    scope: &Scope,
    cx: &Ctxt<'_>,
    repo: &Repo,
    base: &Deploy,
    section: Section,
    opts: &Opts,
) -> Result<Option<String>> {
    // NB: Being interrupted while asking about one repo shouldn't go on to ask
    // about the next.
    let interactive =
        !cx.is_terminated() && std::io::stdin().is_terminal() && std::io::stdout().is_terminal();

    Ok(
        match choose_profile(base, section, opts.to.as_deref(), interactive)? {
            Choice::Base => None,
            Choice::Profile(name) => Some(name.to_owned()),
            Choice::Ask(names) => {
                let label = repo_label(cx, repo.path());
                // NB: Ctrl-C is only seen once this is answered, until fanfare
                // can interrupt a blocking read of stdin.
                let _terminal = scope.interactive();
                Some(ask_profile(&label, &names)?.to_owned())
            }
        },
    )
}

/// The hosts being deployed to, warning about options which have no effect on
/// a local deployment.
fn targets(plan: &Plan, base: &Deploy, opts: &Opts) -> Result<Vec<Target>> {
    let section = plan.section.as_str();

    match plan.kind {
        DeployKind::Ssh => ssh_targets(&plan.config, plan.selected.as_deref(), opts),
        DeployKind::Local => {
            match &plan.selected {
                Some(name) => {
                    if let Some(profile) = base.profiles.get(name) {
                        warn_ignored_for_local(
                            profile,
                            opts,
                            &format!("`[{section}.profiles.{name}]`"),
                        );
                    }
                }
                None => warn_ignored_for_local(&plan.config, opts, &format!("`[{section}]`")),
            }

            Ok(vec![Target::local()])
        }
    }
}

/// Point out unit options and configuration which would not end up in a
/// unit, and refuse options which cannot.
fn check_systemd(plan: &Plan, opts: &Opts) -> Result<()> {
    let Some(systemd) = &plan.systemd else {
        if opts.service_user.is_some() {
            tracing::warn!("Ignoring `--service-user` since no systemd unit is being installed");
        }

        if opts.group.is_some() {
            tracing::warn!("Ignoring `--group` since no systemd unit is being installed");
        }

        if !opts.args.is_empty() {
            tracing::warn!("Ignoring `--args` since no systemd unit is being installed");
        }

        return Ok(());
    };

    // NB: Configuration which doesn't end up in a unit is pointed out before
    // anything else happens, since a misspelled variable would otherwise
    // quietly do nothing.
    let label = format!("[{}.systemd]", plan.section.as_str());
    let template = systemd.template.as_ref().map(|t| &*t.source);

    for warning in systemd::lint(
        UnitKind::Service,
        &label,
        template,
        &systemd.variables,
        &systemd.directives,
    ) {
        tracing::warn!("{warning}");
    }

    if let Some(socket) = plan.socket() {
        let label = format!("[{}.systemd.socket]", plan.section.as_str());

        for warning in systemd::lint(
            UnitKind::Socket,
            &label,
            socket.template.as_ref().map(|t| &*t.source),
            &socket.variables,
            &socket.directives,
        ) {
            tracing::warn!("{warning}");
        }
    }

    if let Some(sysusers) = plan.sysusers() {
        if plan.scope == SystemdScope::User {
            return Err(ErrorMessage::DeploySysusersWithUserScope { label }.into());
        }

        if sysusers.file.is_some() {
            for (key, set) in [
                ("home", sysusers.home.is_some()),
                ("members", !sysusers.members.is_empty()),
            ] {
                if set {
                    tracing::warn!(
                        "Ignoring `{key}` in `{label}.sysusers` since the sysusers.d file is the project's own"
                    );
                }
            }
        }
    }

    if template.is_none()
        && !opts.args.is_empty()
        && systemd.directives.contains("service", "ExecStart")
    {
        return Err(ErrorMessage::DeployArgsWithExecStart {
            table: systemd::table(&label, "service"),
        }
        .into());
    }

    // NB: The option and an `ExecStart` directive both replace the variable, and
    // what a custom template makes of it is its own business.
    if template.is_none()
        && opts.args.is_empty()
        && !systemd.directives.contains("service", "ExecStart")
        && let Some(args) = systemd.variables.get("args")
        && args.as_array().is_none()
    {
        return Err(ErrorMessage::DeployArgsNotList { label }.into());
    }

    Ok(())
}

/// Check that every host can be deployed to, returning the home directory of
/// the user on each host if it is known.
///
/// Access is checked before anything is built, since discovering that we
/// cannot log in after a lengthy build is not very helpful. Every host is
/// checked up front for the same reason, so a fleet which cannot be fully
/// deployed to says so before the first host is touched.
///
/// The check also reports the home directory of the user being logged in as,
/// which is what a leading `~` in a path expands to.
fn check_access(
    scope: &Scope,
    o: &mut dyn WriteColor,
    opts: &Opts,
    plan: &Plan,
    targets: &[Target],
    ssh: &mut Ssh,
) -> Result<Vec<Option<String>>> {
    let mut homes = Vec::with_capacity(targets.len());

    let mut commands = REQUIRED_COMMANDS.to_vec();

    if plan.systemd.is_some() {
        commands.extend(SYSTEMD_COMMANDS);
    }

    if plan.sysusers().is_some() {
        commands.extend(SYSUSERS_COMMANDS);
    }

    match plan.kind {
        DeployKind::Ssh => {
            for (index, target) in targets.iter().enumerate() {
                if opts.no_check {
                    homes.push(None);
                } else {
                    let name = format!("checking access to {}", target.host);

                    homes.push(step(scope, opts, &name, |scope| {
                        check(
                            scope,
                            o,
                            opts,
                            &plan.config,
                            ssh,
                            index,
                            target,
                            plan.sudo,
                            &commands,
                        )
                    })?);
                }
            }
        }
        DeployKind::Local => {
            homes.push(local_home());
        }
    }

    Ok(homes)
}

/// Build the project, with trug if it is enabled, followed by cargo or the
/// configured commands.
fn build_project(
    scope: &Scope,
    o: &mut dyn WriteColor,
    opts: &Opts,
    plan: &Plan,
    root: &Path,
    manifest_dir: &Path,
) -> Result<()> {
    pre_build(scope, o, opts, &plan.build, root)?;

    step(scope, opts, "building", |scope| {
        if let Some(mut command) = trug::command(&plan.build, &plan.cargo_profile) {
            step(scope, opts, "trug", |scope| {
                trug::build(scope, o, opts.dry_run, &mut command, root)
            })?;
        }

        if plan.custom {
            return run_configured(scope, o, opts, &plan.config.commands, root);
        }

        cargo_build(
            scope,
            o,
            opts,
            &plan.build,
            root,
            manifest_dir,
            &plan.cargo_profile,
            plan.package.as_deref(),
        )?;

        if !opts.dry_run {
            scope.result(format_args!("{} profile", plan.cargo_profile));
        }

        Ok(())
    })
}

/// Run configured commands as part of the step `scope` is.
fn run_configured(
    scope: &Scope,
    o: &mut dyn WriteColor,
    opts: &Opts,
    commands: &[ConfigCommand],
    root: &Path,
) -> Result<()> {
    for (index, command) in commands.iter().enumerate() {
        let mut command = command.to_command(root);

        if !opts.dry_run {
            scope.activity(command.display().abbreviated());

            if commands.len() > 1 {
                scope.progress(index.saturating_add(1), commands.len());
            }
        }

        run(scope, o, opts, &mut command)?;
    }

    Ok(())
}

/// The path of the built binary which is installed.
#[allow(clippy::disallowed_methods, reason = "cargo builds the binary")]
fn built_binary(opts: &Opts, plan: &Plan, target_dir: &Path, binary: &str) -> Result<PathBuf> {
    let mut path = target_dir.to_owned();
    path.push(profile_dir(&plan.cargo_profile));
    path.push(binary);
    path.set_extension(EXE_EXTENSION);

    // NB: The build is only printed during a dry run, so the binary is only
    // required to exist when it will actually be installed.
    if !path.is_file() {
        if opts.dry_run && !opts.no_build {
            tracing::warn!(
                "Missing binary to install: {} (it would be built first)",
                path.tilde()
            );
        } else {
            return Err(ErrorMessage::DeployMissingBinary(path).into());
        }
    }

    Ok(path)
}

/// The files a deployment uploads and installs, other than its units.
struct Files {
    /// Files to upload, as `(local path, staged file name)`. The units are
    /// added per host, since they are rendered for the host they are
    /// installed on.
    uploads: Vec<(PathBuf, String)>,
    /// Files to install, as `(staged file name, destination, mode)`.
    installs: Vec<(String, String, Mode)>,
}

/// Collect the files to upload and install, which are the built binaries as
/// `(path, name)` which kick installs and the configured files.
fn collect_files(
    cx: &Ctxt<'_>,
    repo: &Repo,
    plan: &Plan,
    root: &Path,
    binaries: &[(PathBuf, &str)],
) -> Result<Files> {
    let mut uploads = Vec::new();
    let mut installs = Vec::new();

    for (path, binary) in binaries {
        uploads.push((path.clone(), (*binary).to_owned()));
    }

    for file in &plan.config.files {
        let glob = Glob::new(cx.fs, root, &file.source)?;
        let mut matched = false;

        for source in glob.matcher() {
            let relative = source.with_context(|| ErrorMessage::ListingDir(root.to_owned()))?;

            let Some(file_name) = relative.file_name() else {
                return Err(ErrorMessage::DeployMissingFileName {
                    path: relative.to_string(),
                }
                .into());
            };

            let path = cx.to_path(repo.path().join(&relative));

            let dest = file_dest(file, file_name);

            let mode = match file.mode {
                Some(mode) => mode,
                None => packaging::infer(cx.fs, &path)?.mode,
            };

            installs.push((file_name.to_owned(), dest, mode));
            uploads.push((path, file_name.to_owned()));
            matched = true;
        }

        if !matched {
            return Err(ErrorMessage::DeployNoFilesMatched {
                pattern: file.source.to_string(),
            }
            .into());
        }
    }

    // NB: A local deployment installs straight from where the files are, which
    // is only unambiguous with absolute paths since the script is not
    // necessarily run from the repo.
    if plan.kind == DeployKind::Local {
        for (path, _) in &mut uploads {
            *path = crate::fs::absolute(cx.fs, path)
                .with_context(|| ErrorMessage::MakingPathAbsolute(path.clone()))?;
        }
    }

    Ok(Files { uploads, installs })
}

/// Where a file matched by an entry in `files` is installed.
fn file_dest(file: &DeployFile, file_name: &str) -> String {
    if file.dest.ends_with('/') {
        format!("{}{file_name}", file.dest)
    } else {
        file.dest.clone()
    }
}

/// The configured files which exist, as `(what is installed, destination)`.
///
/// Anything which is wrong with them, other than an invalid pattern, is left to
/// [`collect_files`], since they might not have been built yet.
fn configured_destinations(
    cx: &Ctxt<'_>,
    repo: &Repo,
    plan: &Plan,
    root: &Path,
) -> Result<Vec<(String, String)>> {
    let mut out = Vec::new();

    for file in &plan.config.files {
        let glob = Glob::new(cx.fs, root, &file.source)?;

        for relative in glob.matcher().filter_map(Result::ok) {
            if let Some(file_name) = relative.file_name() {
                let path = cx.to_path(repo.path().join(&relative));
                out.push((path.tilde().to_string(), file_dest(file, file_name)));
            }
        }
    }

    Ok(out)
}

/// Everything which is installed other than the configured files, as `(what is
/// installed, destination)`.
fn generated_destinations(
    plan: &Plan,
    binaries: &[String],
    unit_name: Option<&str>,
    socket_name: Option<&str>,
    sysusers_file: Option<&str>,
) -> Vec<(String, String)> {
    let dirs = &plan.dirs;
    let mut out = Vec::new();

    if !plan.custom {
        for binary in binaries {
            out.push((
                format!("the binary `{binary}`"),
                plan::exec(&dirs.bin_dir, binary),
            ));
        }
    }

    for (what, name, kind) in [
        ("the systemd unit", unit_name, UnitKind::Service),
        ("the systemd socket unit", socket_name, UnitKind::Socket),
    ] {
        if let Some(name) = name {
            let file_name = plan::unit_file(name, kind);
            out.push((what.to_owned(), format!("{}/{file_name}", dirs.unit_dir)));
        }
    }

    if let Some(file_name) = sysusers_file {
        out.push((
            String::from("the sysusers.d file"),
            format!("{}/{file_name}", dirs.sysusers_dir),
        ));
    }

    out
}

/// Check that no two files would be installed to the same path on any of the
/// hosts, given everything which is as `(what is installed, destination)`.
///
/// They would otherwise replace each other on every deployment.
fn check_destinations(
    targets: &[Target],
    homes: &[Option<String>],
    destinations: &[(String, String)],
) -> Result<()> {
    for (target, home) in targets.iter().zip(homes) {
        let mut installed = HashMap::new();

        for (what, dest) in destinations {
            let dest = plan::expand_or_keep(dest, home.as_deref())
                .map_err(|value| missing_home(target, &value))?;
            let dest = normalize_dest(&dest);

            if let Some(first) = installed.insert(dest.clone(), what) {
                return Err(ErrorMessage::DeployDuplicateDestination {
                    dest,
                    first: first.clone(),
                    second: what.clone(),
                }
                .into());
            }
        }
    }

    Ok(())
}

/// Spell a destination in one way, without `.` and repeated slashes.
///
/// `..` is left alone, since what it refers to depends on the symlinks of the
/// host.
fn normalize_dest(dest: &str) -> String {
    let root = if dest.starts_with('/') { "/" } else { "" };

    let parts = dest
        .split('/')
        .filter(|part| !matches!(*part, "" | "."))
        .collect::<Vec<_>>();

    format!("{root}{}", parts.join("/"))
}

/// Check that no two files would be staged under the same name, including the
/// units which are rendered later.
fn check_staged(
    uploads: &[(PathBuf, String)],
    unit_name: Option<&str>,
    socket_name: Option<&str>,
    sysusers_file: Option<&str>,
) -> Result<()> {
    let mut staged = HashMap::new();

    for (path, name) in uploads {
        if let Some(existing) = staged.insert(name.clone(), path.clone()) {
            return Err(ErrorMessage::DeployDuplicateStagedName {
                name: name.clone(),
                first: existing,
                second: path.clone(),
            }
            .into());
        }
    }

    // NB: The unit is generated as part of the deployment instead of being one
    // of the files being uploaded, so it is checked on its own.
    if let Some(name) = unit_name {
        let file_name = plan::unit_file(name, UnitKind::Service);

        if let Some(existing) = staged.get(&file_name) {
            return Err(ErrorMessage::DeployUnitStageConflict {
                path: existing.clone(),
                file_name,
            }
            .into());
        }
    }

    if let Some(name) = socket_name {
        let file_name = plan::unit_file(name, UnitKind::Socket);

        if let Some(existing) = staged.get(&file_name) {
            return Err(ErrorMessage::DeploySocketStageConflict {
                path: existing.clone(),
                file_name,
            }
            .into());
        }
    }

    if let Some(file_name) = sysusers_file {
        if let Some(existing) = staged.get(file_name) {
            return Err(ErrorMessage::DeploySysusersStageConflict {
                path: existing.clone(),
                file_name: file_name.to_owned(),
            }
            .into());
        }

        let units = [
            unit_name.map(|name| plan::unit_file(name, UnitKind::Service)),
            socket_name.map(|name| plan::unit_file(name, UnitKind::Socket)),
        ];

        if units.iter().flatten().any(|unit| unit == file_name) {
            return Err(ErrorMessage::DeploySysusersUnitConflict {
                file_name: file_name.to_owned(),
            }
            .into());
        }
    }

    Ok(())
}

/// A unit rendered for a host.
pub(crate) struct Unit {
    /// The name of the unit, without its suffix.
    pub(crate) name: String,
    /// The file name of the unit.
    pub(crate) file_name: String,
    /// The variables the unit was rendered with, which `kick inspect` is
    /// tested against.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) variables: systemd::Variables,
    /// The rendered unit.
    pub(crate) contents: String,
}

/// The units rendered for a host.
pub(crate) struct Units {
    pub(crate) service: Unit,
    /// The socket unit which activates the service, if any.
    pub(crate) socket: Option<Unit>,
}

/// Render the units for the given host.
///
/// `home` is the home directory of the user deploying on the host, if it is
/// known, and `dirs` are the directories with it expanded. `name` and
/// `socket_name` are the names of the units, from [`Plan::unit_name`] and
/// [`Plan::socket_name`].
#[allow(clippy::too_many_arguments)]
pub(crate) fn render_units(
    plan: &Plan,
    opts: &Common,
    globals: &Table,
    target: &Target,
    home: Option<&str>,
    dirs: &Dirs,
    binary: &str,
    name: &str,
    socket_name: Option<&str>,
) -> Result<Units> {
    let Some(systemd) = &plan.systemd else {
        return Err(ErrorMessage::DeployNoSystemdUnit.into());
    };

    let file_name = plan::unit_file(name, UnitKind::Service);
    let socket_file_name = socket_name.map(|name| plan::unit_file(name, UnitKind::Socket));
    let state_directory = plan.state_directory(name);

    // NB: Both units are rendered with the same set of built-in variables,
    // but each with its own name.
    let provide =
        |variables: &mut systemd::Variables, kind: UnitKind, name: &str, peer: Option<&str>| {
            let string = |value: &str| Value::String(value.to_owned());

            let builtins = Builtins {
                name: string(name),
                binary: string(binary),
                exec: string(&plan::exec(&dirs.bin_dir, binary)),
                bin_dir: string(&dirs.bin_dir),
                unit_dir: string(&dirs.unit_dir),
                host: string(&target.host),
                scope: string(plan.scope.as_str()),
                peer: peer.map(string),
                state_directory: state_directory.as_deref().map(string),
            };

            for (key, value) in builtins.into_vec(kind) {
                variables.provide(key, value);
            }
        };

    let expand_variables = |variables: &mut Table| -> Result<()> {
        plan.expand_variables(variables, home)
            .map_err(|value| missing_home(target, &value))
    };

    let mut socket_unit = None;

    if let (Some(socket), Some(socket_name), Some(socket_file_name)) =
        (plan.socket(), socket_name, &socket_file_name)
    {
        // NB: The socket is rendered with its own variables rather than those
        // of the service, since a `Description=` or `WantedBy=` meant for one
        // is wrong for the other.
        let mut configured = socket.variables.clone();
        expand_variables(&mut configured)?;

        let template = socket.template.as_ref().map(|t| &*t.source);
        let mut variables = systemd::configured(template, globals, &configured);
        provide(
            &mut variables,
            UnitKind::Socket,
            socket_name,
            Some(&file_name),
        );

        let contents = variables
            .render(
                template.unwrap_or(systemd::DEFAULT_SOCKET_TEMPLATE),
                UnitKind::Socket,
                &socket.directives,
            )
            .with_context(|| ErrorMessage::DeployRenderingUnit {
                file_name: socket_file_name.clone(),
                host: target.ssh.clone(),
            })?;

        socket_unit = Some(Unit {
            name: socket_name.to_owned(),
            file_name: socket_file_name.clone(),
            variables,
            contents,
        });
    }

    // NB: The unit is rendered with the variables which are scoped to it in
    // the `[deploy.systemd]` section, since a unit directive is not something
    // anything else in the configuration has any use for.
    let mut configured = systemd.variables.clone();
    expand_variables(&mut configured)?;

    let template = systemd.template.as_ref().map(|t| &*t.source);
    let mut variables = systemd::configured(template, globals, &configured);
    provide(
        &mut variables,
        UnitKind::Service,
        name,
        socket_file_name.as_deref(),
    );

    let mut directives = systemd.directives.clone();

    // NB: Which user a service runs as and what it is started with are things
    // a deployment which has no configuration at all still needs to be able to
    // say. The options are the most specific thing there is, so they override
    // both the variables and the directives.
    if let Some(user) = &opts.service_user {
        variables.insert("user", Value::String(user.clone()), systemd::Origin::Option);
        directives.remove("service", "User");
    }

    // NB: A service which runs as a dedicated user conventionally has a group
    // of the same name, but a configured group is not something to be
    // overridden by that convention.
    let group_configured = variables.origin("group") == Some(systemd::Origin::Configured)
        || directives.contains("service", "Group");

    let group = match &opts.group {
        Some(group) => Some(group),
        None if !group_configured => opts.service_user.as_ref(),
        None => None,
    };

    if let Some(group) = group {
        variables.insert(
            "group",
            Value::String(group.clone()),
            systemd::Origin::Option,
        );
        directives.remove("service", "Group");
    }

    let args = opts
        .args
        .iter()
        .flat_map(|args| args.split_whitespace())
        .map(|arg| Value::String(arg.to_owned()))
        .collect::<Vec<_>>();

    if !args.is_empty() {
        variables.insert("args", Value::Array(args), systemd::Origin::Option);
    }

    let contents = variables
        .render(
            template.unwrap_or(systemd::DEFAULT_TEMPLATE),
            UnitKind::Service,
            &directives,
        )
        .with_context(|| ErrorMessage::DeployRenderingUnit {
            file_name: file_name.clone(),
            host: target.ssh.clone(),
        })?;

    Ok(Units {
        service: Unit {
            name: name.to_owned(),
            file_name,
            variables,
            contents,
        },
        socket: socket_unit,
    })
}

/// A sysusers.d file rendered for a host.
pub(crate) struct SysusersConf {
    /// The file name the file is installed as.
    pub(crate) file_name: String,
    /// The contents of the file.
    pub(crate) contents: String,
    /// The users the file creates, which are checked to exist.
    pub(crate) users: Vec<String>,
}

/// Render the sysusers.d file which creates the user a service runs as, or
/// use the project's own.
///
/// The generated file creates the user the service runs as, with a group of
/// its own unless the service runs with another group, and adds the
/// configured members to that group.
pub(crate) fn render_sysusers(plan: &Plan, units: &Units, file_name: &str) -> Result<SysusersConf> {
    let (Some(systemd), Some(sysusers)) = (&plan.systemd, plan.sysusers()) else {
        return Err(ErrorMessage::DeployNoSysusersFile.into());
    };

    let label = format!("[{}.systemd]", plan.section.as_str());
    let variables = &units.service.variables;

    // NB: Mirrors how the unit is rendered: an option beats a directive, which
    // beats a variable.
    let value = |variable: &str, section: &str, directive: &str| -> Option<String> {
        let from_variable = || variables.get(variable).and_then(Value::as_str);

        if variables.origin(variable) == Some(systemd::Origin::Option) {
            return from_variable().map(str::to_owned);
        }

        let from_directive = systemd
            .directives
            .section(section)
            .and_then(|table| table.get(directive))
            .and_then(|value| match value {
                Value::Array(values) => values.last().and_then(Value::as_str),
                value => value.as_str(),
            });

        from_directive.or_else(from_variable).map(str::to_owned)
    };

    let user = value("user", "service", "User").filter(|user| !user.is_empty());

    if let Some(file) = &sysusers.file {
        // NB: The users the project's own file creates are what the script
        // checks for, so that a machine where they are missing is repaired.
        let users = file
            .contents
            .lines()
            .filter_map(|line| {
                let mut fields = line.split_whitespace();
                (fields.next()? == "u").then_some(fields.next()?)
            })
            .filter(|name| !name.contains('%'))
            .map(str::to_owned)
            .collect();

        return Ok(SysusersConf {
            file_name: file_name.to_owned(),
            contents: file.contents.to_string(),
            users,
        });
    }

    let Some(user) = user else {
        return Err(ErrorMessage::DeployMissingSysusersUser { label }.into());
    };

    let group = value("group", "service", "Group")
        .filter(|group| !group.is_empty())
        .unwrap_or_else(|| user.clone());

    let unit_name = &units.service.name;
    let home = plan.sysusers_home(unit_name);

    let description = value("description", "unit", "Description")
        .unwrap_or_else(|| format!("{unit_name} service"));

    let field = |what: &str, value: &str| -> Result<String> {
        if value.is_empty() || value.contains(char::is_whitespace) || value.contains('"') {
            return Err(ErrorMessage::DeployInvalidSysusersField {
                what: what.to_owned(),
                value: value.to_owned(),
            }
            .into());
        }

        // NB: `%` starts a specifier in sysusers.d.
        Ok(value.replace('%', "%%"))
    };

    let gecos = description
        .replace(['"', '\\'], "")
        .replace(['\n', '\r'], " ")
        .replace('%', "%%");

    let mut contents = String::new();
    let _ = writeln!(
        contents,
        "# Created by kick for {}",
        units.service.file_name
    );

    let user_field = field("user", &user)?;
    let group_field = field("group", &group)?;

    if group == user {
        let _ = writeln!(
            contents,
            "u {user_field} - \"{gecos}\" {}",
            field("home directory", &home)?
        );
    } else {
        let _ = writeln!(contents, "g {group_field} -");
        let _ = writeln!(
            contents,
            "u {user_field} -:{group_field} \"{gecos}\" {}",
            field("home directory", &home)?
        );
    }

    for member in &sysusers.members {
        let _ = writeln!(contents, "m {} {group_field}", field("member", member)?);
    }

    Ok(SysusersConf {
        file_name: file_name.to_owned(),
        contents,
        users: vec![user],
    })
}

/// What is deployed to one host.
struct HostDeployment<'a> {
    target: &'a Target,
    /// The directories, with `~` expanded for the host.
    dirs: Dirs,
    /// The binaries being installed, none if they are installed by
    /// `commands`.
    binaries: Vec<&'a str>,
    /// Files to install, as `(staged file name, destination, mode)`.
    installs: Vec<(String, String, Mode)>,
    /// Files which can be uploaded, as `(local path, staged file name)`,
    /// including the rendered units.
    uploads: Vec<(PathBuf, String)>,
    /// The checksums of the uploads by their staged file name, which a dry run
    /// goes without.
    checksums: HashMap<String, Checksum>,
    /// The units rendered for the host.
    units: Option<Units>,
    /// The sysusers.d file rendered for the host.
    sysusers: Option<SysusersConf>,
}

impl HostDeployment<'_> {
    /// Where files are installed from.
    fn sources(&self, kind: DeployKind) -> Sources<'_> {
        match kind {
            DeployKind::Ssh => Sources::Staged(&self.dirs.staging_dir),
            DeployKind::Local => Sources::Local(&self.uploads),
        }
    }

    fn install<'a>(&'a self, plan: &'a Plan, opts: &'a Opts) -> Install<'a> {
        let units = self.units.as_ref();

        Install {
            command: plan.section.as_str(),
            profile: plan.selected.as_deref(),
            opts,
            config: &plan.config,
            sudo: plan.sudo_prefix(),
            scope: plan.scope,
            binaries: &self.binaries,
            bin_dir: &self.dirs.bin_dir,
            files: &self.installs,
            unit_dir: &self.dirs.unit_dir,
            unit: units.map(|units| (&*units.service.name, &*units.service.file_name)),
            socket: units
                .and_then(|units| units.socket.as_ref())
                .map(|socket| &*socket.file_name),
            sysusers: self.sysusers.as_ref().map(|conf| SysusersInstall {
                dir: &self.dirs.sysusers_dir,
                file_name: &conf.file_name,
                users: &conf.users,
            }),
            sources: self.sources(plan.kind),
        }
    }
}

/// Deploys to one host after the other.
struct Session<'a> {
    opts: &'a Opts,
    plan: &'a Plan,
    ssh: &'a Ssh,
    /// The root of the repo, which local deployments run in.
    root: &'a Path,
}

impl Session<'_> {
    /// Bring a host up to date with what is being deployed.
    fn deploy(
        &self,
        scope: &Scope,
        o: &mut dyn WriteColor,
        index: usize,
        binaries: &[String],
        host: &HostDeployment<'_>,
    ) -> Result<()> {
        let install = host.install(self.plan, self.opts);

        let steps = if self.opts.dry_run {
            install.decide(&host.checksums, &State::nothing(&install))?
        } else {
            self.compare(scope, index, host, &install)?
        };

        // NB: A local deployment installs files from where they are.
        let uploads = match self.plan.kind {
            DeployKind::Ssh => host
                .uploads
                .iter()
                .filter(|(_, name)| steps.installed.contains(name))
                .cloned()
                .collect(),
            DeployKind::Local => Vec::new(),
        };

        let describe =
            |o: &mut dyn io::Write| print_details(o, self.plan, binaries, host, &uploads);

        if self.opts.dry_run {
            describe(o)?;
            print_commands(o, self.plan.kind, &steps)?;
            return self.print_command(o, index, host.target, &uploads, &steps);
        }

        if self.opts.verbose >= 1 {
            let mut out = Vec::new();
            describe(&mut out)?;
            show(scope, &out);
        }

        self.apply(scope, index, host.target, uploads, &steps)?;
        scope.result(&steps.summary);
        Ok(())
    }

    /// Decide what to do by comparing what is deployed with what is installed.
    fn compare(
        &self,
        scope: &Scope,
        index: usize,
        host: &HostDeployment<'_>,
        install: &Install<'_>,
    ) -> Result<Steps> {
        step(
            scope,
            self.opts,
            "comparing with what is installed",
            |scope| {
                let state = self.ask(scope, index, host.target, install)?;
                let steps = install.decide(&host.checksums, &state)?;

                if self.opts.verbose >= 1 {
                    let mut out = String::new();

                    for (dest, why) in &steps.files {
                        match why {
                            Some(why) => {
                                let _ = writeln!(out, "{dest}: {why}");
                            }
                            None => {
                                let _ = writeln!(out, "{dest}: unchanged");
                            }
                        }
                    }

                    show(scope, out.as_bytes());
                }

                if let Some(compared) = steps.compared() {
                    scope.result(compared);
                }

                Ok(steps)
            },
        )
    }

    /// The command which runs a script on a host.
    fn command(&self, index: usize, target: &Target, script: &str) -> Command {
        match self.plan.kind {
            DeployKind::Ssh => {
                let mut command = self
                    .ssh
                    .command(self.opts, &self.plan.config, index, target);
                command.arg(remote_command(script));
                command
            }
            DeployKind::Local => {
                let mut command = Command::new("sh");
                command.arg("-c");
                command.arg(script);
                command.current_dir(self.root);
                command
            }
        }
    }

    /// Whether running a command on a host might prompt on the terminal, which
    /// then has to be left alone.
    ///
    /// Without a shared connection ssh logs in again, and locally sudo asks for
    /// a password.
    fn prompts(&self, index: usize) -> bool {
        match self.plan.kind {
            DeployKind::Ssh => !self.ssh.is_connected(index),
            DeployKind::Local => self.plan.sudo,
        }
    }

    /// Ask a host for the state of everything the deployment might change.
    ///
    /// This is separate from the access check since that runs before the
    /// project is built, which leaves time for the state to change.
    fn ask(
        &self,
        scope: &Scope,
        index: usize,
        target: &Target,
        install: &Install<'_>,
    ) -> Result<State> {
        let Some(question) = install.question() else {
            return Ok(State::default());
        };

        let mut command = self.command(index, target, &question);
        command.stdin(Stdio::null()).stdout(Stdio::piped());

        let output = if self.prompts(index) {
            command.stderr(Stdio::inherit());
            let _terminal = scope.interactive();
            self.ssh.client.output(scope, &mut command)?
        } else {
            command.stderr(Stdio::piped());
            self.ssh.client.output(scope, &mut command)?
        };

        let host = &target.ssh;

        if !output.status.success() {
            let status = process::describe_status(output.status);

            // NB: With `--verbose` it has already been shown.
            let printed = match self.opts.verbose {
                0 => &output.stderr[..],
                _ => &[],
            };

            process::command_failed(scope, &status, printed);
            return Err(ErrorMessage::DeployProbeStatus {
                host: host.to_owned(),
                status,
            }
            .into());
        }

        install
            .answer(&String::from_utf8_lossy(&output.stdout))
            .with_context(|| ErrorMessage::DeployProbeHost {
                host: host.to_owned(),
            })
    }

    /// Print the command which would carry out the steps on a host.
    fn print_command(
        &self,
        o: &mut dyn WriteColor,
        index: usize,
        target: &Target,
        uploads: &[(PathBuf, String)],
        steps: &Steps,
    ) -> Result<()> {
        let label = match self.plan.kind {
            DeployKind::Ssh => "remote script",
            DeployKind::Local => "local script",
        };

        let script = steps.script(&Marker::random())?;
        let command = self.command(index, target, &script);
        let repr = command.display().abbreviated_as(label);

        if uploads.is_empty() {
            writeln!(o, "{repr}").context(ErrorMessage::WritingOutput)?;
        } else {
            writeln!(o, "{repr} < <tar archive of the uploads>")
                .context(ErrorMessage::WritingOutput)?;
        }

        Ok(())
    }

    /// Carry out the steps on a host.
    ///
    /// Everything happens over a single command. Files are streamed to it as a
    /// tar archive over its stdin, and it reports back what it is doing over
    /// its stdout.
    fn apply(
        &self,
        scope: &Scope,
        index: usize,
        target: &Target,
        uploads: Vec<(PathBuf, String)>,
        steps: &Steps,
    ) -> Result<()> {
        if steps.steps.is_empty() {
            return Ok(());
        }

        let marker = Marker::random();
        let script = steps.script(&marker)?;
        let mut command = self.command(index, target, &script);

        let size = follow::upload_size(&uploads);
        let remote = self.plan.kind == DeployKind::Ssh;
        let prompts = self.prompts(index);

        if remote && prompts {
            tell_login(scope, target);
        }

        // NB: The commands in the script are shown as they run, and how this
        // one ends comes after all of them.
        let log =
            CommandLog::start_by_level(scope, 1, None, || command.command_line(Shell::native()));
        command.shown_by_caller();

        let messages = self
            .ssh
            .client
            .start(scope, &mut command, remote.then_some(uploads))
            .inspect_err(|error| log.not_started(error))?;

        let mut script = Script::new(&target.host, remote, &marker, log, messages);
        script.size = size;

        match (prompts, remote) {
            (true, true) => {
                script.login(scope);
                script.follow(scope, steps)
            }
            (true, false) => script.follow_interactive(scope, steps),
            (false, _) => script.follow(scope, steps),
        }
    }
}

/// Say that a host is being logged into.
///
/// What is running isn't drawn in the meantime since ssh might ask for
/// something, so it would otherwise look as if nothing happens.
fn tell_login(scope: &Scope, target: &Target) {
    if terminal::is_live() {
        show(scope, format!("logging into {}", target.ssh).as_bytes());
    }
}

/// Print what is deployed to a host, which is what `--verbose` and
/// `--dry-run` show.
fn print_details(
    o: &mut dyn io::Write,
    plan: &Plan,
    binaries: &[String],
    host: &HostDeployment<'_>,
    uploads: &[(PathBuf, String)],
) -> Result<()> {
    let kind = plan.kind;
    let target = host.target;
    let Dirs {
        bin_dir,
        unit_dir,
        staging_dir,
        sysusers_dir,
    } = &host.dirs;
    let unit = host.units.as_ref().map(|units| &units.service);
    let socket = host.units.as_ref().and_then(|units| units.socket.as_ref());

    let mut lines = Vec::new();

    if let Some(name) = &plan.selected {
        lines.push(format!("profile: {name}"));
    }

    if !plan.profiles.is_empty() {
        lines.push(format!("profiles: {}", plan.profiles.join(", ")));
    }

    if plan.section == Section::Deploy {
        lines.push(format!("kind: {kind}"));
    }

    if kind == DeployKind::Ssh {
        lines.push(format!("host: {}", target.host));

        if let Some(user) = &target.user {
            lines.push(format!("user: {user}"));
        }

        if let Some(port) = plan.config.port {
            lines.push(format!("port: {port}"));
        }
    }

    match binaries {
        [] => {}
        [binary] => lines.push(format!("binary: {binary}")),
        binaries => lines.push(format!("binaries: {}", binaries.join(", "))),
    }

    if plan.custom {
        lines.push(String::from("build: replaced by `commands`"));
    } else {
        if let Some(package) = &plan.package {
            lines.push(format!("package: {package}"));
        }

        lines.push(format!("cargo profile: {}", plan.cargo_profile));
    }

    lines.push(format!("sudo: {}", if plan.sudo { "yes" } else { "no" }));
    lines.push(format!("bin_dir: {bin_dir}"));

    if let Some(unit) = unit {
        lines.push(format!("unit_dir: {unit_dir}"));
        lines.push(format!("unit: {}", unit.file_name));

        if let Some(socket) = socket {
            lines.push(format!("socket: {}", socket.file_name));
        }

        if let Some(conf) = &host.sysusers {
            lines.push(format!("sysusers: {sysusers_dir}/{}", conf.file_name));
        }

        lines.push(format!("scope: {}", plan.scope));
    }

    if kind == DeployKind::Ssh {
        lines.push(format!("staging_dir: {staging_dir}"));
    }

    let title = match plan.section {
        Section::Install => "install",
        Section::Deploy => "deployment",
    };

    details(o, title, lines.iter().map(String::as_str))?;

    if !uploads.is_empty() {
        let uploaded = uploads
            .iter()
            .map(|(path, name)| format!("{} -> {staging_dir}/{name}", path.tilde()))
            .collect::<Vec<_>>();

        details(
            o,
            "uploads (streamed as a tar archive to the remote script)",
            uploaded.iter().map(String::as_str),
        )?;
    }

    let sources = host.sources(kind);
    let from = |name: &str| sources.display(name);

    let mut installed = Vec::new();

    for binary in &host.binaries {
        installed.push(format!("{} -> {bin_dir}/{binary} (0755)", from(binary)));
    }

    for (name, dest, mode) in &host.installs {
        installed.push(format!(
            "{} -> {dest} ({:04o})",
            from(name),
            mode.permissions()
        ));
    }

    for unit in unit.into_iter().chain(socket) {
        installed.push(format!(
            "{} -> {unit_dir}/{} (0644)",
            from(&unit.file_name),
            unit.file_name
        ));
    }

    if let Some(conf) = &host.sysusers {
        installed.push(format!(
            "{} -> {sysusers_dir}/{} (0644)",
            from(&conf.file_name),
            conf.file_name
        ));
    }

    details(o, "installs", installed.iter().map(String::as_str))?;

    for unit in unit.into_iter().chain(socket) {
        details(
            o,
            &format!("{unit_dir}/{}", unit.file_name),
            unit.contents.lines(),
        )?;
    }

    if let Some(conf) = &host.sysusers {
        details(
            o,
            &format!("{sysusers_dir}/{}", conf.file_name),
            conf.contents.lines(),
        )?;
    }

    Ok(())
}

/// Print the commands which would be run on a host.
fn print_commands(o: &mut dyn io::Write, kind: DeployKind, steps: &Steps) -> Result<()> {
    let title = match kind {
        DeployKind::Ssh => "remote commands",
        DeployKind::Local => "local commands",
    };

    // NB: A dry run doesn't ask the host for what is already installed.
    details(
        o,
        &format!("{title} (if nothing is installed yet)"),
        steps.commands().flat_map(str::lines),
    )
}

/// The error raised when a path starts with `~` but the home directory it
/// refers to is not known.
fn missing_home(target: &Target, value: &str) -> Error {
    if target.local {
        ErrorMessage::DeployMissingLocalHome {
            value: value.to_owned(),
        }
        .into()
    } else {
        ErrorMessage::DeployMissingRemoteHome {
            value: value.to_owned(),
            host: target.ssh.clone(),
        }
        .into()
    }
}

/// The hosts an ssh deployment goes to, from `--host` or else the `host`
/// option of the deployment being performed.
///
/// A configuration can leave the host out entirely, in which case it has to be
/// given with `--host`, so the same profile can be deployed to any machine.
fn ssh_targets(config: &Deploy, selected: Option<&str>, opts: &Opts) -> Result<Vec<Target>> {
    // NB: Hosts given on the command line replace the configured ones rather
    // than adding to them, since `--host` is how you deploy somewhere other
    // than where the project usually goes.
    let hosts = if opts.host.is_empty() {
        &config.host[..]
    } else {
        &opts.host[..]
    };

    if hosts.is_empty() {
        return Err(match selected {
            Some(name) => ErrorMessage::DeployMissingHostForProfile {
                profile: name.to_owned(),
            },
            None => ErrorMessage::DeployMissingHost,
        }
        .into());
    }

    let login = opts.user.as_deref().or(config.user.as_deref());

    Ok(hosts.iter().map(|host| Target::new(login, host)).collect())
}

/// A host being deployed to, along with the user we log into it as.
#[derive(Debug)]
pub(crate) struct Target {
    /// The argument handed to `ssh` and `scp`, which is `<user>@<host>` when
    /// there is a user to log in as.
    ssh: String,
    /// The host on its own, without any login user.
    host: String,
    /// The user we expect to end up as after logging in, if we know it.
    user: Option<String>,
    /// Whether this is the local machine.
    local: bool,
}

impl Target {
    /// Combine a configured login user with a host.
    ///
    /// A user which is spelled out as part of the host wins, since it is the
    /// more specific of the two.
    pub(crate) fn new(login: Option<&str>, host: &str) -> Self {
        // NB: ssh separates the user from the host at the last `@`.
        if let Some((user, bare)) = host.rsplit_once('@') {
            return Self {
                ssh: host.to_owned(),
                host: bare.to_owned(),
                user: Some(user.to_owned()),
                local: false,
            };
        }

        let Some(login) = login else {
            return Self {
                ssh: host.to_owned(),
                host: host.to_owned(),
                user: None,
                local: false,
            };
        };

        Self {
            ssh: format!("{login}@{host}"),
            host: host.to_owned(),
            user: Some(login.to_owned()),
            local: false,
        }
    }

    /// The machine kick is running on.
    pub(crate) fn local() -> Self {
        Self {
            ssh: String::from(LOCAL_HOST),
            host: String::from(LOCAL_HOST),
            user: None,
            local: true,
        }
    }
}

/// Run the `pre_build` commands, followed by any passed with `--pre-build`.
fn pre_build(
    scope: &Scope,
    o: &mut dyn WriteColor,
    opts: &Opts,
    build: &Build,
    root: &Path,
) -> Result<()> {
    let extra = opts
        .pre_build
        .iter()
        .filter_map(|c| ConfigCommand::split(c));

    let commands = build
        .pre_build
        .iter()
        .cloned()
        .chain(extra)
        .collect::<Vec<_>>();

    for command in &commands {
        step(scope, opts, "running pre_build", |scope| {
            if !opts.dry_run {
                let command = command.to_command(root);
                scope.result(command.display().abbreviated());
            }

            run_configured(scope, o, opts, std::slice::from_ref(command), root)
        })?;
    }

    Ok(())
}

/// Build the project.
///
/// The build command is generated from the profile, the package and the
/// features being enabled unless it has been replaced through `commands`.
fn cargo_build(
    scope: &Scope,
    o: &mut dyn WriteColor,
    opts: &Opts,
    build: &Build,
    root: &Path,
    manifest_dir: &Path,
    profile: &str,
    package: Option<&str>,
) -> Result<()> {
    let features = build
        .features
        .iter()
        .chain(&opts.features)
        .flat_map(|f| f.split([',', ' ']))
        .filter(|f| !f.is_empty())
        .collect::<Vec<_>>()
        .join(",");

    if !build.commands.is_empty() {
        if !features.is_empty() {
            tracing::warn!(
                "Ignoring features `{features}` since the build command is replaced by `commands`"
            );
        }

        return run_configured(scope, o, opts, &build.commands, root);
    }

    let mut command = Command::new("cargo");
    command.arg("build");

    match profile {
        "dev" => {}
        "release" => {
            command.arg("--release");
        }
        profile => {
            command.arg("--profile");
            command.arg(profile);
        }
    }

    if let Some(package) = package {
        command.arg("--package");
        command.arg(package);
    }

    if !features.is_empty() {
        command.arg("--features");
        command.arg(&features);
    }

    command.current_dir(manifest_dir);
    run(scope, o, opts, &mut command)
}

/// The binaries kick knows about: those it installs, unless `commands` install
/// them, and the one a unit runs.
///
/// That is the configured binary, else every bin target of the package being
/// built for an install which installs every one, else its only bin target.
/// See [`Plan::installs_every_binary`] and [`package_manifest`].
fn binaries(cx: &Ctxt<'_>, repo: &Repo, plan: &Plan) -> Result<Vec<String>> {
    choose_binaries(plan, || {
        let workspace = repo.workspace(cx)?;
        let manifest = package_manifest(workspace, plan.package.as_deref())?;
        let name = manifest.ensure_package()?.name()?.to_owned();
        Ok((name, manifest.bin_targets(cx)?))
    })
}

/// Choose the binaries of a plan, where `package` is the name and the bin
/// targets of the package being built, which are only looked for when no
/// binary is configured.
fn choose_binaries(
    plan: &Plan,
    package: impl FnOnce() -> Result<(String, Vec<BinTarget>)>,
) -> Result<Vec<String>> {
    if let Some(binary) = &plan.binary {
        return Ok(vec![binary.clone()]);
    }

    if !plan.needs_binary() {
        return Ok(Vec::new());
    }

    let (name, targets) = package()?;

    if plan.installs_every_binary() {
        cargo::every_binary(&name, &targets)
    } else {
        Ok(vec![cargo::default_binary(&name, &targets)?])
    }
}

/// The manifest of the package being built: the configured package, else the
/// primary package of the project, else the package at its root.
fn package_manifest<'w>(workspace: &'w Crates, package: Option<&str>) -> Result<&'w Manifest> {
    let manifest = match package {
        Some(name) => workspace
            .packages()
            .find(|m| m.as_package().and_then(|p| p.name().ok()) == Some(name))
            .context(ErrorMessage::DeployCannotDetermineBinary)?,
        None => match workspace.primary_package() {
            Ok(manifest) => manifest,
            Err(error) => match workspace.manifests().next() {
                Some(manifest) if manifest.is_package() => manifest,
                _ => {
                    return Err(error).context(ErrorMessage::DeployCannotDetermineBinary);
                }
            },
        },
    };

    Ok(manifest)
}

/// The directory under `target` which cargo puts the given profile in.
fn profile_dir(profile: &str) -> &str {
    match profile {
        "dev" | "test" => "debug",
        "bench" => "release",
        profile => profile,
    }
}

/// How long a shared connection outlives its last use.
///
/// The master is closed explicitly once the deployment is over, so this only
/// matters if `kick` is interrupted, and if the build outlasts it, which only
/// costs the deployment logging in again.
const CONTROL_PERSIST: &str = "1h";

/// How commands are run on the machines being deployed to, and how [`Ssh`]
/// looks for control sockets.
trait Client {
    /// Run a command to completion, returning what it captured.
    fn output(&self, scope: &Scope, command: &mut Command) -> Result<Output>;

    /// Start a command, see [`follow::start`].
    fn start(
        &self,
        scope: &Scope,
        command: &mut Command,
        files: Option<Vec<(PathBuf, String)>>,
    ) -> Result<Receiver<Message>>;

    /// Run a command to completion without capturing anything.
    fn status(&self, scope: &Scope, command: &mut Command) -> Result<ExitStatus>;

    /// Whether there is a control socket at the given path.
    fn has_socket(&self, path: &Path) -> bool;
}

/// The client which runs commands as processes.
struct ProcessClient;

impl Client for ProcessClient {
    fn output(&self, scope: &Scope, command: &mut Command) -> Result<Output> {
        command.output(scope)
    }

    fn start(
        &self,
        scope: &Scope,
        command: &mut Command,
        files: Option<Vec<(PathBuf, String)>>,
    ) -> Result<Receiver<Message>> {
        follow::start(scope, command, files)
    }

    fn status(&self, scope: &Scope, command: &mut Command) -> Result<ExitStatus> {
        command.status(scope)
    }

    #[allow(clippy::disallowed_methods, reason = "ssh makes the socket")]
    fn has_socket(&self, path: &Path) -> bool {
        path.exists()
    }
}

/// The `ssh` connections of a deployment.
///
/// Where OpenSSH connection multiplexing can be used, the access check of each
/// host opens a master connection which stays open while the project is built.
/// Asking what is installed and the deployment itself are run over it, so each
/// host is only logged into once while an unreachable host is still found out
/// about before building. The masters are closed when this is dropped.
///
/// Multiplexing is not used on Windows, whose OpenSSH doesn't support it, with
/// `--no-check` where nothing opens a connection up front, or when the
/// configured `options` set up multiplexing of their own.
struct Ssh {
    /// What closing the masters is shown with.
    scope: Scope,
    client: Box<dyn Client>,
    /// The directory holding the control sockets, if connections are shared.
    control: Option<tempfile::TempDir>,
    /// The masters which have been opened, as `(destination, control path)`.
    masters: Vec<(String, PathBuf)>,
}

impl Ssh {
    fn new(scope: &Scope, plan: &Plan, opts: &Opts) -> Result<Self> {
        let multiplex = plan.kind == DeployKind::Ssh
            && !cfg!(windows)
            && !opts.no_check
            && !configures_multiplexing(&plan.config.options);

        Self::with_client(scope, Box::new(ProcessClient), multiplex)
    }

    fn with_client(scope: &Scope, client: Box<dyn Client>, multiplex: bool) -> Result<Self> {
        let control = if multiplex {
            // NB: Control sockets are unix sockets, whose paths are limited to
            // around a hundred bytes, so they are kept short.
            #[allow(clippy::disallowed_methods, reason = "ssh makes its sockets there")]
            let dir = tempfile::Builder::new()
                .prefix("kick-ssh-")
                .tempdir()
                .context(ErrorMessage::DeployCreatingControlDir)?;
            Some(dir)
        } else {
            None
        };

        Ok(Self {
            scope: scope.clone(),
            client,
            control,
            masters: Vec::new(),
        })
    }

    fn control_path(&self, index: usize) -> Option<PathBuf> {
        Some(self.control.as_ref()?.path().join(index.to_string()))
    }

    /// Whether the shared connection to the given host is open.
    fn is_connected(&self, index: usize) -> bool {
        self.control_path(index)
            .is_some_and(|path| self.client.has_socket(&path))
    }

    fn base(&self, opts: &Opts, config: &Deploy) -> Command {
        let mut command = Command::new("ssh");

        if let Some(port) = config.port {
            command.arg("-p");
            command.arg(port.to_string());
        }

        options(&mut command, opts, config);
        command
    }

    /// Construct an `ssh` command towards the given host which opens the
    /// shared connection to it, if connections are shared.
    fn master(&mut self, opts: &Opts, config: &Deploy, index: usize, target: &Target) -> Command {
        let mut command = self.base(opts, config);

        if let Some(path) = self.control_path(index) {
            command.args(["-o", "ControlMaster=yes", "-o"]);
            command.arg(control_path_option(&path));
            command.args(["-o", &format!("ControlPersist={CONTROL_PERSIST}")]);
            self.masters.push((target.ssh.clone(), path));
        }

        command.arg(&target.ssh);
        command
    }

    /// Construct an `ssh` command towards the given host, which runs over the
    /// shared connection if one is open and logs in otherwise.
    fn command(&self, opts: &Opts, config: &Deploy, index: usize, target: &Target) -> Command {
        let mut command = self.base(opts, config);

        if let Some(path) = self.control_path(index) {
            command.args(["-o", "ControlMaster=no", "-o"]);
            command.arg(control_path_option(&path));
        }

        command.arg(&target.ssh);
        command
    }
}

impl Drop for Ssh {
    fn drop(&mut self) {
        for (destination, path) in std::mem::take(&mut self.masters) {
            // NB: A master which never came up, since logging in failed, has no
            // socket to close.
            if !self.client.has_socket(&path) {
                continue;
            }

            let mut command = Command::new("ssh");
            command.arg("-o");
            command.arg(control_path_option(&path));
            command.args(["-O", "exit"]);
            command.arg(&destination);
            command
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());

            if let Err(error) = self.client.status(&self.scope, &mut command) {
                tracing::warn!("Failed to close the ssh connection to `{destination}`: {error}");
            }
        }
    }
}

fn control_path_option(path: &Path) -> String {
    format!("ControlPath={}", path.display())
}

/// Test if the given `-o` options configure connection multiplexing, which the
/// deployment then leaves to them.
fn configures_multiplexing(options: &[String]) -> bool {
    options.iter().any(|option| {
        let key = option
            .trim_start()
            .split(|c: char| c == '=' || c.is_whitespace())
            .next()
            .unwrap_or_default();

        ["ControlMaster", "ControlPath", "ControlPersist"]
            .iter()
            .any(|name| key.eq_ignore_ascii_case(name))
    })
}

/// The command which runs a script on a remote host.
///
/// `ssh` hands its command to the login shell of the remote user, which might
/// not be a POSIX shell (such as fish), so the script is run with `/bin/sh`
/// instead of being interpreted by it.
fn remote_command(script: &str) -> String {
    format!("exec /bin/sh -c {}", quote_portable(script))
}

/// Quote a value as a single literal word which reads back the same in a POSIX
/// shell and in fish.
///
/// The two agree on everything inside single quotes except a backslash, which
/// fish treats as an escape before a quote or another backslash. So single
/// quotes and backslashes are escaped outside of the quotes, where both read
/// them the same.
fn quote_portable(value: &str) -> String {
    let mut out = String::with_capacity(value.len().saturating_add(2));
    let mut open = false;

    for c in value.chars() {
        match c {
            '\'' | '\\' => {
                if open {
                    out.push('\'');
                    open = false;
                }

                out.push('\\');
                out.push(c);
            }
            c => {
                if !open {
                    out.push('\'');
                    open = true;
                }

                out.push(c);
            }
        }
    }

    if open {
        out.push('\'');
    }

    if out.is_empty() {
        out.push_str("''");
    }

    out
}

fn options(command: &mut Command, opts: &Opts, config: &Deploy) {
    // NB: `ssh` is only made verbose at the second level, since
    // what they print is about the connection rather than the deployment.
    if opts.verbose >= 2 {
        command.arg("-v");
    }

    if let Some(identity_file) = &config.identity_file {
        command.arg("-i");
        command.arg(identity_file);
    }

    for option in &config.options {
        command.arg("-o");
        command.arg(option);
    }
}

/// Run a command, or only print it in a dry run.
///
/// Long arguments are abbreviated in what is printed and logged, see
/// [`Display::abbreviated`](crate::process::Display::abbreviated).
fn run(scope: &Scope, o: &mut dyn WriteColor, opts: &Opts, command: &mut Command) -> Result<()> {
    let repr = command.display().abbreviated().to_string();
    run_as(scope, o, opts, command, &repr)
}

/// Run a command, printing it as `repr`.
fn run_as(
    scope: &Scope,
    o: &mut dyn WriteColor,
    opts: &Opts,
    command: &mut Command,
    repr: &str,
) -> Result<()> {
    if opts.dry_run {
        writeln!(o, "{repr}").context(ErrorMessage::WritingOutput)?;
        return Ok(());
    }

    // NB: Neither cargo nor any other command may write to the terminal
    // while what runs is drawn, see `Command::status_captured`.
    let status = if crate::cargo::runner::is_cargo_command(command) {
        crate::cargo::runner::run(scope, command)?.status
    } else {
        command.status_captured(scope)?
    };

    if !status.success() {
        return Err(ErrorMessage::CommandFailed {
            status: status.to_string(),
            command: repr.to_owned(),
        }
        .into());
    }

    Ok(())
}

/// Read until the end or `f` breaks.
fn read_chunks(
    from: &mut dyn Read,
    f: &mut dyn FnMut(&[u8]) -> ControlFlow<()>,
) -> std::io::Result<()> {
    let mut buf = vec![0; 8192];

    loop {
        let n = match from.read(&mut buf) {
            Ok(0) => return Ok(()),
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };

        if f(buf.get(..n).unwrap_or_default()).is_break() {
            return Ok(());
        }
    }
}

/// Check that the host being deployed to can actually be accessed before doing
/// any work.
///
/// This logs in over ssh and makes sure that we end up as the expected user,
/// that the commands we depend on are available, and that we can elevate
/// privileges without being prompted for a password. Nothing is modified on the
/// remote host.
///
/// Returns the home directory of the user being logged in as, if it could be
/// determined.
#[allow(clippy::too_many_arguments)]
fn check(
    scope: &Scope,
    o: &mut dyn WriteColor,
    opts: &Opts,
    config: &Deploy,
    ssh: &mut Ssh,
    index: usize,
    target: &Target,
    use_sudo: bool,
    commands: &[&str],
) -> Result<Option<String>> {
    let host = &target.ssh;

    let mut script = String::new();

    let _ = writeln!(
        script,
        r#"printf 'user=%s
' "$(id -un 2>/dev/null || true)""#
    );
    let _ = writeln!(
        script,
        r#"printf 'home=%s
' "$HOME""#
    );
    let asked = [commands, CHECKSUM_COMMANDS].concat();
    let _ = writeln!(script, "for cmd in {}; do", asked.join(" "));
    let _ = writeln!(
        script,
        r#"if command -v "$cmd" >/dev/null 2>&1; then printf 'command=%s
' "$cmd"; fi"#
    );
    let _ = writeln!(script, "done");

    if use_sudo {
        let _ = writeln!(
            script,
            r#"if sudo -n true >/dev/null 2>&1; then printf 'sudo=yes
'; else printf 'sudo=no
'; fi"#
        );
    }

    let mut command = ssh.master(opts, config, index, target);
    command.arg(remote_command(&script));

    if opts.dry_run {
        let repr = command.display().abbreviated_as("access check").to_string();
        writeln!(o, "{repr}").context(ErrorMessage::WritingOutput)?;
    } else {
        tell_login(scope, target);
    }

    // NB: Only stdout is captured, since ssh reports failures to authenticate
    // and any prompts it needs to make over stderr.
    command.stdout(Stdio::piped()).stderr(Stdio::inherit());
    let terminal = scope.interactive();
    let output = ssh.client.output(scope, &mut command)?;
    drop(terminal);

    if !output.status.success() {
        let status = process::describe_status(output.status);
        process::command_failed(scope, &status, &[]);
        return Err(ErrorMessage::DeploySshAccessFailed {
            host: host.to_owned(),
            status,
        }
        .into());
    }

    let stdout = String::from_utf8_lossy(&output.stdout);

    let mut user = None;
    let mut home = None;
    let mut available = HashSet::new();
    let mut sudo = None;

    for line in stdout.lines() {
        let Some((key, value)) = line.trim().split_once('=') else {
            continue;
        };

        match key {
            "user" if !value.is_empty() => user = Some(value.to_owned()),
            "home" if !value.is_empty() => home = Some(value.to_owned()),
            "command" => {
                available.insert(value.to_owned());
            }
            "sudo" => sudo = Some(value == "yes"),
            _ => {}
        }
    }

    match (target.user.as_deref(), user.as_deref()) {
        (Some(expected), Some(user)) if expected != user => {
            tracing::warn!("Logged into `{host}` as `{user}`, but expected `{expected}`");
        }
        (_, Some(user)) if !opts.dry_run => {
            scope.result(format_args!("logged in as {user}"));
        }
        (_, Some(..)) => {}
        (_, None) => {
            tracing::warn!("Logged into `{host}`, but could not determine which user as");
        }
    }

    for &command in commands {
        if available.contains(command) {
            continue;
        }

        return Err(match command {
            "systemctl" => ErrorMessage::DeployMissingSystemctl {
                host: host.to_owned(),
            },
            "tar" => ErrorMessage::DeployMissingTar {
                host: host.to_owned(),
            },
            "systemd-sysusers" | "getent" => ErrorMessage::DeployMissingSysusersTool {
                host: host.to_owned(),
                command: command.to_owned(),
            },
            command => ErrorMessage::DeployMissingRemoteTool {
                host: host.to_owned(),
                command: command.to_owned(),
            },
        }
        .into());
    }

    if !CHECKSUM_COMMANDS.iter().any(|&c| available.contains(c)) {
        return Err(ErrorMessage::DeployMissingChecksumTool {
            host: host.to_owned(),
        }
        .into());
    }

    // NB: The script which installs the deployment is run non-interactively
    // over ssh, so there is nowhere for a sudo password prompt to go.
    if sudo == Some(false) {
        return Err(ErrorMessage::DeploySudoNeedsPassword {
            host: host.to_owned(),
        }
        .into());
    }

    Ok(home)
}

#[cfg(test)]
mod tests {
    use crate::config::{Build, Deploy, DeployKind, Section, Systemd, SystemdScope};
    use crate::manifest::{Table, Value, parse_table};

    use super::{
        Choice, Common, Opts, Plan, Target, choose_binaries, choose_profile, expand_home,
        ssh_targets,
    };
    use crate::cargo::BinTarget;
    use crate::config::{CommandLine, ConfigCommand};

    /// The binaries chosen for a plan of the given section, configuration and
    /// options, from a package with the given bin targets.
    fn chosen(
        section: Section,
        config: Deploy,
        opts: &Common,
        bins: &[&str],
    ) -> Result<Vec<String>, String> {
        let plan = Plan::new(
            section,
            &config,
            config.clone(),
            None,
            &Build::default(),
            opts,
        );

        let targets = bins
            .iter()
            .map(|name| BinTarget {
                name: (*name).to_owned(),
                path: format!("src/bin/{name}.rs").into(),
            })
            .collect();

        choose_binaries(&plan, || Ok((String::from("app"), targets))).map_err(|e| e.to_string())
    }

    fn unit() -> Deploy {
        Deploy {
            systemd: Some(Systemd::default()),
            ..Deploy::default()
        }
    }

    /// An install without a unit installs every bin target, like `cargo
    /// install`, unless `binary` names one.
    #[test]
    fn install_every_binary() {
        let none = Common::default();
        let install = |bins| chosen(Section::Install, Deploy::default(), &none, bins);

        assert_eq!(install(&["app", "tool"]).unwrap(), ["app", "tool"]);
        assert_eq!(install(&["app"]).unwrap(), ["app"]);

        let error = install(&[]).unwrap_err();
        assert!(error.contains("no bin targets"), "{error}");

        let tool = Common {
            binary: Some(String::from("tool")),
            ..Common::default()
        };

        assert_eq!(
            chosen(Section::Install, Deploy::default(), &tool, &["app", "tool"]).unwrap(),
            ["tool"]
        );

        let config = Deploy {
            build: Build {
                binary: Some(String::from("tool")),
                ..Build::default()
            },
            ..Deploy::default()
        };

        assert_eq!(
            chosen(Section::Install, config, &none, &["app", "tool"]).unwrap(),
            ["tool"]
        );
    }

    /// A deployment, and an install with a unit, install one binary and have
    /// to be told which when there are several.
    #[test]
    fn deploy_one_binary() {
        let none = Common::default();

        for (section, config) in [
            (Section::Deploy, Deploy::default()),
            (Section::Install, unit()),
        ] {
            assert_eq!(
                chosen(section, config.clone(), &none, &["app"]).unwrap(),
                ["app"]
            );

            let error = chosen(section, config.clone(), &none, &["app", "tool"]).unwrap_err();
            assert!(error.contains("`app`, `tool`"), "{error}");

            let tool = Common {
                binary: Some(String::from("tool")),
                ..Common::default()
            };

            assert_eq!(
                chosen(section, config, &tool, &["app", "tool"]).unwrap(),
                ["tool"]
            );
        }
    }

    /// Commands which install the binaries leave nothing for kick to install,
    /// unless a unit runs one of them.
    #[test]
    fn custom_commands_choose_binary_for_unit() {
        let none = Common::default();

        let commands = vec![ConfigCommand {
            line: CommandLine::Line(String::from("make install")),
            sudo: false,
        }];

        let config = Deploy {
            commands: commands.clone(),
            ..Deploy::default()
        };

        assert!(
            chosen(Section::Install, config, &none, &["app", "tool"])
                .unwrap()
                .is_empty()
        );

        let config = Deploy { commands, ..unit() };

        let error = chosen(Section::Install, config.clone(), &none, &["app", "tool"]).unwrap_err();
        assert!(error.contains("`app`, `tool`"), "{error}");
        assert_eq!(
            chosen(Section::Install, config, &none, &["app"]).unwrap(),
            ["app"]
        );
    }

    fn profiles(names: &[&str]) -> Deploy {
        let mut deploy = Deploy::default();

        for name in names {
            deploy
                .profiles
                .insert((*name).to_owned(), Deploy::default());
        }

        deploy
    }

    #[test]
    fn profile_without_profiles_is_the_base() {
        let deploy = Deploy::default();
        assert_eq!(
            choose_profile(&deploy, Section::Deploy, None, false).unwrap(),
            Choice::Base
        );
        assert_eq!(
            choose_profile(&deploy, Section::Deploy, None, true).unwrap(),
            Choice::Base
        );

        let error = choose_profile(&deploy, Section::Deploy, Some("local"), false).unwrap_err();
        assert!(error.to_string().contains("no profiles are defined"));
    }

    #[test]
    fn profile_from_flag() {
        let mut deploy = profiles(&["local", "remote"]);
        deploy.default_profile = Some(String::from("remote"));

        assert_eq!(
            choose_profile(&deploy, Section::Deploy, Some("local"), false).unwrap(),
            Choice::Profile("local")
        );
    }

    #[test]
    fn profile_from_default() {
        let mut deploy = profiles(&["local", "remote"]);
        deploy.default_profile = Some(String::from("remote"));

        assert_eq!(
            choose_profile(&deploy, Section::Deploy, None, false).unwrap(),
            Choice::Profile("remote")
        );

        deploy.default_profile = Some(String::from("missing"));
        let error = choose_profile(&deploy, Section::Deploy, None, false).unwrap_err();
        assert!(error.to_string().contains("`local`, `remote`"));
    }

    #[test]
    fn profile_single() {
        let deploy = profiles(&["local"]);

        assert_eq!(
            choose_profile(&deploy, Section::Deploy, None, false).unwrap(),
            Choice::Profile("local")
        );
    }

    #[test]
    fn profile_ambiguous() {
        let deploy = profiles(&["local", "remote"]);

        let error = choose_profile(&deploy, Section::Deploy, None, false).unwrap_err();
        let hints = error.hints().join("\n");
        let message = error.to_string();
        assert!(hints.contains("--to <profile>"), "{hints}");
        assert!(hints.contains("default_profile"), "{hints}");
        assert!(message.contains("`local`, `remote`"), "{message}");

        assert_eq!(
            choose_profile(&deploy, Section::Deploy, None, true).unwrap(),
            Choice::Ask(vec!["local", "remote"])
        );
    }

    #[test]
    fn profile_unknown() {
        let deploy = profiles(&["local", "remote"]);

        let error = choose_profile(&deploy, Section::Deploy, Some("nope"), true).unwrap_err();
        let error = error.to_string();
        assert!(error.contains("`nope`"), "{error}");
        assert!(error.contains("`local`, `remote`"), "{error}");
    }

    #[test]
    fn profile_layers_over_base() {
        let mut deploy = Deploy {
            build: Build {
                binary: Some(String::from("kanban")),
                features: vec![String::from("bundle")],
                ..Build::default()
            },
            bin_dir: Some(String::from("/usr/local/bin")),
            default_profile: Some(String::from("local")),
            ..Deploy::default()
        };

        deploy.profiles.insert(
            String::from("local"),
            Deploy {
                kind: Some(DeployKind::Local),
                bin_dir: Some(String::from("~/.cargo/bin")),
                ..Deploy::default()
            },
        );

        let local = deploy.with_profile("local").unwrap();
        assert_eq!(local.kind, Some(DeployKind::Local));
        assert_eq!(local.build.binary.as_deref(), Some("kanban"));
        assert_eq!(local.build.features, ["bundle"]);
        assert_eq!(local.bin_dir.as_deref(), Some("~/.cargo/bin"));
        assert!(local.profiles.is_empty());
        assert!(local.default_profile.is_none());

        assert!(deploy.with_profile("missing").is_none());
    }

    /// A configuration with a `remote` ssh profile which names no host.
    fn hostless_remote() -> Deploy {
        let mut deploy = Deploy::default();

        deploy.profiles.insert(
            String::from("remote"),
            Deploy {
                kind: Some(DeployKind::Ssh),
                user: Some(String::from("integration")),
                ..Deploy::default()
            },
        );

        deploy
    }

    fn hosts(targets: &[Target]) -> Vec<&str> {
        targets.iter().map(|t| t.ssh.as_str()).collect()
    }

    #[test]
    fn host_from_flag_for_hostless_profile() {
        let config = hostless_remote().with_profile("remote").unwrap();

        let opts = Opts {
            host: vec![String::from("moore")],
            ..Opts::default()
        };

        let targets = ssh_targets(&config, Some("remote"), &opts).unwrap();
        assert_eq!(hosts(&targets), ["integration@moore"]);
        assert_eq!(targets[0].host, "moore");
    }

    #[test]
    fn host_missing_for_profile() {
        let config = hostless_remote().with_profile("remote").unwrap();

        let error = ssh_targets(&config, Some("remote"), &Opts::default()).unwrap_err();
        let message = error.to_string();
        let hints = error.hints().join("\n");
        assert!(message.contains("profile `remote`"), "{message}");
        assert!(
            hints.contains("`kick deploy --to remote --host <host>`"),
            "{hints}"
        );
        assert!(hints.contains("`[deploy.profiles.remote]`"), "{hints}");
    }

    #[test]
    fn host_missing_without_profile() {
        let error = ssh_targets(&Deploy::default(), None, &Opts::default()).unwrap_err();
        let hints = error.hints().join("\n");
        assert!(hints.contains("`kick deploy --host <host>`"), "{hints}");
        assert!(hints.contains("`[deploy]`"), "{hints}");
    }

    #[test]
    fn host_layers_from_base_into_profile() {
        let mut deploy = hostless_remote();
        deploy.host = vec![String::from("dahl")];

        let config = deploy.with_profile("remote").unwrap();
        let targets = ssh_targets(&config, Some("remote"), &Opts::default()).unwrap();
        assert_eq!(hosts(&targets), ["integration@dahl"]);

        // A host named on the command line replaces the layered one.
        let opts = Opts {
            host: vec![String::from("moore"), String::from("root@hilbert")],
            ..Opts::default()
        };

        let targets = ssh_targets(&config, Some("remote"), &opts).unwrap();
        assert_eq!(hosts(&targets), ["integration@moore", "root@hilbert"]);

        // A host set by the profile wins over the one in `[deploy]`.
        deploy.profiles.get_mut("remote").unwrap().host = vec![String::from("moore")];
        let config = deploy.with_profile("remote").unwrap();
        let targets = ssh_targets(&config, Some("remote"), &Opts::default()).unwrap();
        assert_eq!(hosts(&targets), ["integration@moore"]);
    }

    #[test]
    fn expands_home() {
        let home = Some("/home/me");

        assert_eq!(expand_home("~", home), Ok(Some(String::from("/home/me"))));
        assert_eq!(
            expand_home("~/.cargo/bin", home),
            Ok(Some(String::from("/home/me/.cargo/bin")))
        );
        assert_eq!(
            expand_home("$HOME/x", home),
            Ok(Some(String::from("/home/me/x")))
        );
        assert_eq!(
            expand_home("${HOME}/x", Some("/home/me/")),
            Ok(Some(String::from("/home/me/x")))
        );
        assert_eq!(expand_home("~other/x", home), Ok(None));
        assert_eq!(expand_home("$HOMEDIR", home), Ok(None));
        assert_eq!(expand_home("/usr/local/bin", home), Ok(None));
        assert_eq!(expand_home("/usr/local/bin", None), Ok(None));
        assert_eq!(expand_home("~/x", None), Err(()));
    }

    /// Everything which is generated is compared, with the home directory of
    /// each host.
    #[test]
    fn compares_generated_destinations() {
        let config = Deploy {
            bin_dir: Some(String::from("~/bin")),
            unit_dir: Some(String::from("/units")),
            ..Deploy::default()
        };

        let plan = Plan::new(
            Section::Deploy,
            &config,
            config.clone(),
            None,
            &Build::default(),
            &Common::default(),
        );

        let generated = super::generated_destinations(
            &plan,
            &[String::from("track")],
            Some("track"),
            Some("track-api"),
            Some("track.conf"),
        );

        let targets = [Target::new(None, "moore"), Target::new(None, "dahl")];
        let homes = [Some(String::from("/root")), Some(String::from("/home/me"))];

        let check = |dest: &str| {
            let mut all = generated.clone();
            all.push((String::from("x"), dest.to_owned()));
            super::check_destinations(&targets, &homes, &all).map_err(|e| e.to_string())
        };

        check("/etc/track.conf").unwrap();
        check("/track").unwrap();

        for (dest, expected, what) in [
            (
                "/home/me//bin/track",
                "/home/me/bin/track",
                "the binary `track`",
            ),
            (
                "/units/track.service",
                "/units/track.service",
                "the systemd unit",
            ),
            (
                "/units/./track-api.socket",
                "/units/track-api.socket",
                "the systemd socket unit",
            ),
            (
                "//etc/sysusers.d/track.conf",
                "/etc/sysusers.d/track.conf",
                "the sysusers.d file",
            ),
        ] {
            assert_eq!(
                check(dest).unwrap_err(),
                format!("Multiple files would be installed as `{expected}`: {what} and x")
            );
        }
    }

    /// Render the service and sysusers.d file of a deployment of `track`.
    fn render_sysusers(
        systemd: &str,
        opts: &Common,
    ) -> crate::error::Result<(super::Units, super::SysusersConf)> {
        let table = parse_table(systemd).unwrap();
        let mut directives = crate::systemd::Directives::default();
        let mut variables = table.clone();

        for section in ["unit", "service"] {
            if let Some(Value::Table(t)) = variables.remove(section) {
                let t = t
                    .into_iter()
                    .map(|(k, v)| {
                        let v = crate::systemd::directive(&k, v).unwrap();
                        (k, v)
                    })
                    .collect();
                directives.insert(section, t);
            }
        }

        let sysusers = match variables.remove("sysusers") {
            Some(Value::Table(t)) => crate::config::Sysusers {
                home: t.get("home").and_then(|v| v.as_str()).map(str::to_owned),
                members: t
                    .get("members")
                    .and_then(|v| v.as_array())
                    .into_iter()
                    .flatten()
                    .filter_map(|v| v.as_str().map(str::to_owned))
                    .collect(),
                ..crate::config::Sysusers::default()
            },
            _ => crate::config::Sysusers::default(),
        };

        let base = Deploy {
            host: vec![String::from("example")],
            systemd: Some(Systemd {
                sysusers: Some(sysusers),
                directives,
                variables,
                ..Systemd::default()
            }),
            ..Deploy::default()
        };

        let plan = super::Plan::new(
            Section::Deploy,
            &base,
            base.clone(),
            None,
            &Build::default(),
            opts,
        );

        let target = Target::new(None, "example");
        let file_name = plan.sysusers_file(Some("track")).unwrap();
        let units = super::render_units(
            &plan,
            opts,
            &Table::new(),
            &target,
            None,
            &plan.dirs,
            "track",
            "track",
            None,
        )?;
        let conf = super::render_sysusers(&plan, &units, &file_name)?;
        Ok((units, conf))
    }

    #[test]
    fn sysusers_generated_from_the_unit() {
        let (units, conf) = render_sysusers(
            "user = \"track\"\ndescription = \"Track 100% of it\"\n",
            &Common::default(),
        )
        .unwrap();

        assert_eq!(conf.file_name, "track.conf");
        assert_eq!(
            conf.contents,
            "# Created by kick for track.service\nu track - \"Track 100%% of it\" /var/lib/track\n"
        );
        assert_eq!(conf.users, ["track"]);
        assert!(
            units.service.contents.contains("\nStateDirectory=track\n"),
            "{}",
            units.service.contents
        );
    }

    #[test]
    fn sysusers_with_group_members_and_home() {
        let (units, conf) = render_sysusers(
            "user = \"track\"\ngroup = \"web\"\n[sysusers]\nhome = \"/srv/track\"\nmembers = [\"alice\", \"bob\"]\n",
            &Common::default(),
        )
        .unwrap();

        assert_eq!(
            conf.contents,
            "\
# Created by kick for track.service
g web -
u track -:web \"track service\" /srv/track
m alice web
m bob web
"
        );
        // NB: Only the default home is created as the state directory.
        assert!(
            !units.service.contents.contains("StateDirectory="),
            "{}",
            units.service.contents
        );
    }

    #[test]
    fn sysusers_options_and_directives() {
        // A directive beats a variable.
        let (_, conf) = render_sysusers(
            "user = \"track\"\n[service]\nUser = \"other\"\nStateDirectory = \"elsewhere\"\n",
            &Common::default(),
        )
        .unwrap();
        assert_eq!(conf.users, ["other"]);

        // An option beats both, and the group follows it.
        let opts = Common {
            service_user: Some(String::from("svc")),
            ..Common::default()
        };
        let (units, conf) =
            render_sysusers("user = \"track\"\n[service]\nUser = \"other\"\n", &opts).unwrap();
        assert!(conf.contents.contains("\nu svc - "), "{}", conf.contents);
        assert!(units.service.contents.contains("\nUser=svc\n"));

        // A configured state directory is kept.
        let (units, _) = render_sysusers(
            "user = \"track\"\nstate_directory = \"data\"\n",
            &Common::default(),
        )
        .unwrap();
        assert!(
            units.service.contents.contains("\nStateDirectory=data\n"),
            "{}",
            units.service.contents
        );

        let Err(error) = render_sysusers("", &Common::default()) else {
            panic!("expected an error");
        };
        assert!(
            error.to_string().starts_with("Missing the user to create"),
            "{error}"
        );
    }

    #[test]
    fn sysusers_refused_for_user_units() {
        let base = Deploy {
            systemd: Some(Systemd {
                scope: Some(SystemdScope::User),
                sysusers: Some(crate::config::Sysusers::default()),
                ..Systemd::default()
            }),
            ..Deploy::default()
        };

        let opts = Opts::default();
        let plan = super::Plan::new(
            Section::Deploy,
            &base,
            base.clone(),
            None,
            &Build::default(),
            &opts,
        );

        let error = super::check_systemd(&plan, &opts).unwrap_err();
        assert!(error.to_string().contains("with a user unit"), "{error}");
    }

    /// The built-in template can't tell which arguments a string stands for.
    #[test]
    fn args_have_to_be_a_list() {
        use clap::Parser;

        let check = |args: Value, opts: &Opts| {
            let base = Deploy {
                systemd: Some(Systemd {
                    variables: Table::from_iter([(String::from("args"), args)]),
                    ..Systemd::default()
                }),
                ..Deploy::default()
            };

            let plan = super::Plan::new(
                Section::Deploy,
                &base,
                base.clone(),
                None,
                &Build::default(),
                opts,
            );

            super::check_systemd(&plan, opts).map_err(|e| e.to_string())
        };

        let none = Opts::default();
        check(Value::from(vec!["--port", "80"]), &none).unwrap();

        let error = check(Value::from("--port 80"), &none).unwrap_err();
        assert_eq!(
            error,
            r#"Expected `args` in `[deploy.systemd]` to be a list with an item for each argument, such as `["--port", "80"]`"#
        );

        // The option replaces it.
        let opts = Opts::try_parse_from(["deploy", "--args", "--port 80"]).unwrap();
        check(Value::from("--port 80"), &opts).unwrap();
    }

    /// Runs the command over configured repos, none of which are deployed for
    /// real.
    mod many {
        use clap::Parser;
        use std::sync::Arc;
        use std::sync::atomic::AtomicBool;

        use crate::cli::{WithRepos, install};
        use crate::config::{self, Distribution, Os};
        use crate::ctxt::{Ctxt, Paths};
        use crate::env::Env;
        use crate::model::{Repo, RepoSource, State};
        use crate::overlay::Overlay;
        use crate::repo_sets::RepoSets;
        use crate::system::System;
        use crate::templates::Templating;

        use super::super::{Opts, confirm, entry, plan_repos};

        const CONFIG: &str = r#"
[repo.alpha.deploy]
host = ["moore", "root@hilbert"]
user = "integration"

[repo.beta.deploy.profiles.server]
host = "dahl"

[repo.local.deploy]
kind = "local"

[repo.hostless.deploy]
user = "integration"

[repo.ambiguous.deploy]
host = "moore"
profiles = { a = {}, b = {} }

[repo.refused.deploy]
host = "moore"
systemd = { scope = "user", sysusers = {} }
"#;

        fn repo(name: &str) -> Repo {
            Repo::new([RepoSource::Config(name.into())], name.into(), None)
        }

        fn repos(names: &[&str]) -> Vec<Repo> {
            names.iter().map(|name| repo(name)).collect()
        }

        fn opts(args: &[&str]) -> Opts {
            Opts::try_parse_from(["deploy"].iter().chain(args)).unwrap()
        }

        /// Unless `live`, this is as if kick was interrupted, so that it stops
        /// ahead of the first repo.
        fn with_repos<T>(
            repos: &[Repo],
            config: &str,
            live: bool,
            f: impl FnOnce(&mut WithRepos<'_>) -> T,
        ) -> T {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().join("root");

            for repo in repos {
                std::fs::create_dir_all(repo.path().to_path(&root)).unwrap();
            }

            std::fs::write(root.join("Kick.toml"), config).unwrap();

            let templating = Templating::new().unwrap();
            let defaults = config::defaults();

            let paths = Paths {
                root: &root,
                current: None,
                config: None,
                cache: None,
                redirect: None,
                home: Some(&root),
            };

            let loaded =
                config::load_all_with(&crate::testing::real(), paths, &templating, &defaults, None);
            assert!(loaded.errors.is_empty(), "{:?}", loaded.errors);
            assert!(loaded.warnings.is_empty(), "{:?}", loaded.warnings);

            let mut sets =
                RepoSets::new(&terrarium::Memory::new().into(), "/sets", "/tmp-sets").unwrap();

            let cx = Ctxt {
                fs: &crate::testing::real(),
                term: Arc::new(AtomicBool::new(!live)),
                system: &System::default(),
                git_credentials: &None,
                os: Os::Linux,
                dist: Distribution::Other,
                paths,
                config: &loaded.config,
                repos,
                rustc_version: None,
                warnings: std::sync::Mutex::new(Vec::new()),
                changes: std::sync::Mutex::new(Vec::new()),
                env: &Env::new(),
                overlay: Overlay::new(&crate::testing::real()),
            };

            f(&mut WithRepos::new(
                &fanfare::testing::Recorder::new(),
                cx,
                &mut sets,
                1,
            ))
        }

        fn deploy(repos: &[Repo], args: &[&str]) -> crate::error::Result<()> {
            with_repos(repos, CONFIG, false, |repos| entry(repos, &opts(args)))
        }

        /// The phrase a dry run says is needed.
        fn would_need(repos: &[Repo], args: &[&str]) -> Option<String> {
            let opts = opts(&[args, &["--dry-run"]].concat());

            with_repos(repos, CONFIG, false, |repos| {
                let plans = plan_repos(repos.scope(), repos.cx(), &opts);
                confirm(repos.cx(), &plans, &opts).unwrap()
            })
        }

        #[test]
        fn more_than_one_repo_needs_exact_phrase() {
            let discovered = Repo::new(
                [RepoSource::Discovered(String::from("~/src"))],
                "beta".into(),
                None,
            );

            let repos = [repo("alpha"), discovered];

            assert_eq!(
                deploy(&repos, &[]).unwrap_err().report(),
                "Error: Refusing to deploy 2 repos over ssh:\n  \
                 ~/alpha: integration@moore, root@hilbert\n  \
                 ~/beta (found through `discover`): profile `server`, dahl\n\n\
                 Hint: pass `--allow-dangerous deploy-2-repos` to go ahead\n"
            );

            for wrong in ["deploy-3-repos", "deploy", ""] {
                let error = deploy(&repos, &["--allow-dangerous", wrong]).unwrap_err();
                let error = error.report();
                assert!(error.contains("is not the phrase needed"), "{error}");
                assert!(
                    error.contains("`--allow-dangerous deploy-2-repos`"),
                    "{error}"
                );
            }

            deploy(&repos, &["--allow-dangerous", "deploy-2-repos"]).unwrap();
        }

        #[test]
        fn one_repo_needs_no_phrase() {
            deploy(&repos(&["alpha"]), &[]).unwrap();
            deploy(&repos(&["beta"]), &["--host", "a", "--host", "b"]).unwrap();
            assert_eq!(would_need(&repos(&["alpha"]), &[]), None);
        }

        #[test]
        fn only_plannable_ssh_repos_count() {
            let disabled = repo("beta");
            disabled.disable();

            let mut repos = repos(&["alpha", "local", "hostless", "ambiguous", "refused"]);
            repos.push(disabled);
            deploy(&repos, &[]).unwrap();

            repos.push(repo("beta"));
            let error = deploy(&repos, &[]).unwrap_err().report();
            assert!(
                error.contains("`--allow-dangerous deploy-2-repos`"),
                "{error}"
            );

            for name in ["local", "hostless", "ambiguous", "refused"] {
                assert!(!error.contains(name), "{error}");
            }

            // A host on the command line makes another repo deployable.
            let error = deploy(&repos, &["--host", "moore"]).unwrap_err();
            let error = error.report();
            assert!(
                error.contains("`--allow-dangerous deploy-3-repos`"),
                "{error}"
            );
            assert!(error.contains("hostless: integration@moore\n"), "{error}");
        }

        #[test]
        fn unplannable_repos_fail() {
            let repos = repos(&["hostless", "ambiguous", "refused"]);

            // NB: An unknown profile, since `ambiguous` would otherwise ask for
            // one when the tests run in a terminal.
            with_repos(&repos, CONFIG, true, |repos| {
                entry(repos, &opts(&["--to", "missing"])).unwrap();
            });

            for repo in &repos {
                assert!(matches!(repo.state(), State::Error), "{repo:?}");
            }
        }

        #[test]
        fn dry_run_tells_the_phrase() {
            let repos = repos(&["alpha", "beta", "local"]);
            let phrase = Some(String::from("deploy-2-repos"));

            assert_eq!(would_need(&repos, &[]), phrase);
            assert_eq!(would_need(&repos, &["--allow-dangerous", "x"]), phrase);
            deploy(&repos, &["--dry-run"]).unwrap();
        }

        /// The first thing a deployment without an access check does is to run
        /// the `pre_build` commands.
        #[test]
        fn refusal_runs_nothing() {
            let config = "[build]\npre_build = [\"touch built\"]\n\
                 [deploy]\nhost = \"kick.invalid\"\n\
                 [repo.alpha]\n[repo.beta]\n";

            with_repos(&repos(&["alpha", "beta"]), config, true, |repos| {
                assert!(entry(repos, &opts(&["--no-check"])).is_err());

                for repo in repos.cx().repos() {
                    let built = repos.cx().to_path(repo.path()).join("built");
                    assert!(!built.exists());
                }
            });
        }

        /// The error of deploying a repo with `conf/a.conf` and `conf/b.conf`,
        /// which has to come before anything is built.
        #[track_caller]
        fn destination_error(config: &str) -> String {
            let config = format!("build.pre_build = [\"touch built\"]\n{config}\n[repo.alpha]\n");

            with_repos(&repos(&["alpha"]), &config, true, |repos| {
                let opts = opts(&["--no-check"]);
                let (scope, cx) = (repos.scope(), repos.cx());
                let repo = cx.repos().next().unwrap();
                let root = cx.to_path(repo.path());

                std::fs::create_dir(root.join("conf")).unwrap();

                for name in ["a.conf", "b.conf"] {
                    std::fs::write(root.join("conf").join(name), name).unwrap();
                }

                let planned = plan_repos(scope, cx, &opts).remove(repo.path());
                let planned = planned.unwrap().unwrap();
                let mut o = termcolor::NoColor::new(Vec::new());

                let error =
                    super::super::deploy(scope, &mut o, cx, &opts, repo, &planned).unwrap_err();

                assert!(!root.join("built").exists());
                error.to_string()
            })
        }

        /// Files which would replace each other are refused, whatever installs
        /// them.
        #[test]
        fn duplicate_destinations() {
            // A wildcard. The order of what it matches isn't defined.
            let error = destination_error(
                r#"
build.binary = "track"
[deploy]
kind = "local"
systemd = false
files = [{ source = "conf/*.conf", dest = "/etc/svc.conf" }]
"#,
            );
            assert!(
                error.starts_with("Multiple files would be installed as `/etc/svc.conf`: "),
                "{error}"
            );
            assert!(error.contains("a.conf"), "{error}");
            assert!(error.contains("b.conf"), "{error}");

            // Two entries, which spell it differently.
            let error = destination_error(
                r#"
build.binary = "track"
[deploy]
kind = "local"
systemd = false
files = [
    { source = "conf/a.conf", dest = "/etc/b.conf" },
    { source = "conf/b.conf", dest = "/etc//./" },
]
"#,
            );
            assert!(error.contains("installed as `/etc/b.conf`: "), "{error}");
            assert!(error.ends_with("b.conf"), "{error}");

            // The path of the generated unit.
            let error = destination_error(
                r#"
build.binary = "track"
[deploy]
kind = "local"
unit_dir = "/units/"
files = [{ source = "conf/a.conf", dest = "/units/track.service" }]
"#,
            );
            assert!(
                error.contains("installed as `/units/track.service`: the systemd unit and "),
                "{error}"
            );
            assert!(error.ends_with("a.conf"), "{error}");
        }

        #[test]
        fn invalid_pattern() {
            let error = destination_error(
                r#"
build.binary = "track"
[deploy]
kind = "local"
systemd = false
files = [{ source = "conf/[ab.conf", dest = "/etc/" }]
"#,
            );
            assert!(
                error.starts_with("Invalid pattern `conf/[ab.conf`"),
                "{error}"
            );
        }

        #[test]
        fn install_never_asks() {
            let repos = repos(&["alpha", "beta"]);
            let opts = install::Opts::default();
            with_repos(&repos, CONFIG, false, |repos| install::entry(repos, &opts)).unwrap();
            assert!(install::Opts::try_parse_from(["install", "--allow-dangerous", "x"]).is_err());
        }
    }

    #[test]
    fn multiplexing_options() {
        let options = |values: &[&str]| {
            super::configures_multiplexing(
                &values.iter().map(|v| String::from(*v)).collect::<Vec<_>>(),
            )
        };

        assert!(!options(&[]));
        assert!(!options(&[
            "StrictHostKeyChecking=no",
            "ServerAliveInterval 5"
        ]));
        assert!(options(&["ControlMaster=auto"]));
        assert!(options(&["controlpath ~/.ssh/%C"]));
        assert!(options(&["ControlPersist = 10m"]));
    }

    #[test]
    fn remote_command_runs_sh() {
        assert_eq!(
            super::remote_command("echo 'a' \\ $HOME"),
            "exec /bin/sh -c 'echo '\\''a'\\'' '\\\\' $HOME'"
        );
        assert_eq!(super::quote_portable(""), "''");
    }

    #[test]
    fn quote_portable_escapes_outside_of_quotes() {
        let cases = [
            ("", "''"),
            ("plain", "'plain'"),
            ("it's", r"'it'\''s'"),
            (
                r"back\slash \\ and \' quote",
                r"'back'\\'slash '\\\\' and '\\\'' quote'",
            ),
            (
                "$HOME `x` $(y) \"z\" !1 * ? ~ # ; & | < >",
                "'$HOME `x` $(y) \"z\" !1 * ? ~ # ; & | < >'",
            ),
            ("new\nline\ttab", "'new\nline\ttab'"),
            (r"''\\''", r"\'\'\\\\\'\'"),
        ];

        for (value, expected) in cases {
            assert_eq!(super::quote_portable(value), expected, "{value:?}");
        }
    }

    mod ssh {
        use std::cell::RefCell;
        use std::collections::{HashMap, HashSet};
        use std::path::{Path, PathBuf};
        use std::process::{ExitStatus, Output};
        use std::rc::Rc;
        use std::sync::mpsc::{self, Receiver};

        use crate::manifest::Table;

        use crate::error::Result;
        use fanfare::Scope;
        use fanfare::testing::{DescribedNode, Outcome};
        use termcolor::NoColor;

        use crate::config::{Build, CommandLine, ConfigCommand, Deploy, DeployKind, Section};
        use crate::packaging::Mode;
        use crate::process::Command;
        use crate::terminal::{self, Shown};

        use super::super::state::Checksum;
        use super::super::{
            CHECKSUM_COMMANDS, Client, Common, HostDeployment, Message, Opts, Plan,
            REQUIRED_COMMANDS, Session, Ssh, Target, check, render_units,
        };

        /// Records each command as `<what> <destination> <control path>`, where
        /// what is `master` for one which opens a shared connection, `reuse`
        /// for one which runs over it, `login` for one which logs in on its own
        /// and `exit` for one which closes it. One which doesn't use ssh is
        /// `local`.
        #[derive(Default)]
        struct State {
            log: Vec<String>,
            sockets: HashSet<PathBuf>,
            /// The answer to what is installed.
            answer: String,
            /// The command which fails, what it exits with and what it prints.
            fails: Option<(&'static str, i32, &'static str)>,
            /// The commands which have been run.
            ran: Vec<String>,
            /// The names of the files sent with each deployment.
            sent: Vec<Option<Vec<String>>>,
        }

        #[derive(Default, Clone)]
        struct FakeClient {
            state: Rc<RefCell<State>>,
        }

        impl FakeClient {
            fn call(&self, command: &Command) {
                if command.command.to_string_lossy() == "sh" {
                    self.state.borrow_mut().log.push(String::from("local"));
                    return;
                }

                assert_eq!(command.command.to_string_lossy(), "ssh");

                let mut path = String::new();
                let mut master = false;
                let mut operation = None;
                let mut rest = Vec::new();

                let mut args = command.args.iter().map(|arg| arg.to_string_lossy());

                while let Some(arg) = args.next() {
                    match arg.as_ref() {
                        "-o" => {
                            let option = args.next().unwrap();

                            match option.split_once('=').unwrap() {
                                ("ControlPath", value) => path = value.to_owned(),
                                ("ControlMaster", value) => master = value == "yes",
                                ("ControlPersist", _) => {}
                                _ => panic!("unexpected option: {option}"),
                            }
                        }
                        "-O" => operation = Some(args.next().unwrap().into_owned()),
                        _ => rest.push(arg.into_owned()),
                    }
                }

                let mut state = self.state.borrow_mut();
                let socket = PathBuf::from(&path);

                let (what, destination) = match (operation, &rest[..]) {
                    (Some(operation), [destination]) => {
                        assert_eq!(operation, "exit");
                        assert!(state.sockets.remove(&socket), "not open: {path}");
                        ("exit", destination)
                    }
                    (None, [destination, script]) => {
                        assert!(script.starts_with("exec /bin/sh -c "), "{script}");

                        let what = if master {
                            assert!(state.sockets.insert(socket), "already open: {path}");
                            "master"
                        } else if state.sockets.contains(&socket) {
                            "reuse"
                        } else {
                            "login"
                        };

                        (what, destination)
                    }
                    (_, rest) => panic!("unexpected arguments: {rest:?}"),
                };

                state.log.push(format!("{what} {destination} {path}"));
            }
        }

        /// The script a command runs, read back from how it is quoted for a
        /// remote shell.
        fn script(command: &Command) -> String {
            let script = command.args.last().unwrap().to_string_lossy().into_owned();

            let Some(quoted) = script.strip_prefix("exec /bin/sh -c ") else {
                return script;
            };

            let mut out = String::new();
            let mut chars = quoted.chars();
            let mut open = false;

            while let Some(c) = chars.next() {
                match c {
                    '\'' => open = !open,
                    '\\' if !open => out.extend(chars.next()),
                    c => out.push(c),
                }
            }

            out
        }

        #[cfg(unix)]
        fn exit_status(code: i32) -> ExitStatus {
            std::os::unix::process::ExitStatusExt::from_raw(code << 8)
        }

        #[cfg(windows)]
        fn exit_status(code: i32) -> ExitStatus {
            std::os::windows::process::ExitStatusExt::from_raw(code as u32)
        }

        impl Client for FakeClient {
            fn output(&self, _: &Scope, command: &mut Command) -> Result<Output> {
                self.call(command);

                let stdout = if script(command).contains("kick-state") {
                    self.state.borrow().answer.clone()
                } else {
                    REQUIRED_COMMANDS
                        .iter()
                        .chain(CHECKSUM_COMMANDS)
                        .map(|command| format!("command={command}\n"))
                        .collect()
                };

                Ok(Output {
                    status: ExitStatus::default(),
                    stdout: stdout.into_bytes(),
                    stderr: Vec::new(),
                })
            }

            /// Reports every command in the script as run, up to the one which
            /// fails.
            fn start(
                &self,
                _: &Scope,
                command: &mut Command,
                files: Option<Vec<(PathBuf, String)>>,
            ) -> Result<Receiver<Message>> {
                self.call(command);

                let mut state = self.state.borrow_mut();
                let (sender, messages) = mpsc::channel();

                if files.as_ref().is_some_and(|files| !files.is_empty()) {
                    sender.send(Message::Sent(1000)).unwrap();
                    sender.send(Message::Sent(12_300_000)).unwrap();
                }

                state
                    .sent
                    .push(files.map(|files| files.into_iter().map(|(_, name)| name).collect()));

                let script = script(command);
                let mut lines = script.lines();

                let define = lines.find(|line| line.starts_with("kick_event()"));
                let quoted = define.unwrap().split('\'').collect::<Vec<_>>();
                let marker = format!("{}{}", quoted[3], quoted[5]);

                let send = |event: &str| {
                    let line = format!("{marker} {event}\n");
                    sender.send(Message::Stdout(line.into_bytes())).unwrap();
                };

                while let Some(line) = lines.next() {
                    let Some(event) = line
                        .strip_prefix("kick_event '")
                        .and_then(|line| line.strip_suffix('\''))
                    else {
                        continue;
                    };

                    send(event);

                    if !event.starts_with("start ") {
                        continue;
                    }

                    let line = lines.next().unwrap();
                    state.ran.push(line.to_owned());

                    let fails = state.fails.filter(|(fails, ..)| line.contains(fails));

                    if let Some((_, code, printed)) = fails {
                        sender
                            .send(Message::Stdout(printed.as_bytes().to_vec()))
                            .unwrap();
                        send(&format!("exit {code}"));
                        sender.send(Message::Exited(Ok(exit_status(code)))).unwrap();
                        return Ok(messages);
                    }
                }

                send("exit 0");
                sender
                    .send(Message::Exited(Ok(ExitStatus::default())))
                    .unwrap();
                Ok(messages)
            }

            fn status(&self, _: &Scope, command: &mut Command) -> Result<ExitStatus> {
                self.call(command);
                Ok(ExitStatus::default())
            }

            fn has_socket(&self, path: &Path) -> bool {
                self.state.borrow().sockets.contains(path)
            }
        }

        fn checksum(contents: &str) -> Checksum {
            Checksum::of(contents.as_bytes()).unwrap()
        }

        /// A deployment of a binary, a file and a unit.
        struct Fixture {
            plan: Plan,
            targets: Vec<Target>,
        }

        impl Fixture {
            fn new(kind: DeployKind, hosts: &[&str]) -> Self {
                let config = Deploy {
                    kind: Some(kind),
                    post_install: vec![ConfigCommand {
                        line: CommandLine::Line(String::from("track migrate")),
                        sudo: false,
                    }],
                    ..Deploy::default()
                };

                let mut plan = Plan::new(
                    Section::Deploy,
                    &config,
                    config.clone(),
                    None,
                    &Build::default(),
                    &Common::default(),
                );

                plan.dirs.bin_dir = String::from("/usr/local/bin");
                plan.dirs.unit_dir = String::from("/etc/systemd/system");

                let targets = match kind {
                    DeployKind::Ssh => hosts.iter().map(|host| Target::new(None, host)).collect(),
                    DeployKind::Local => vec![Target::local()],
                };

                Self { plan, targets }
            }

            fn host<'a>(&self, target: &'a Target) -> HostDeployment<'a> {
                let units = render_units(
                    &self.plan,
                    &Common::default(),
                    &Table::new(),
                    target,
                    None,
                    &self.plan.dirs,
                    "track",
                    "track",
                    None,
                )
                .unwrap();

                let names = ["track", "track.toml", "track.service"];

                HostDeployment {
                    target,
                    dirs: self.plan.dirs.clone(),
                    binaries: vec!["track"],
                    installs: vec![(
                        String::from("track.toml"),
                        String::from("/etc/track.toml"),
                        Mode::READ_WRITE,
                    )],
                    uploads: names
                        .iter()
                        .map(|name| (Path::new("/src").join(name), name.to_string()))
                        .collect(),
                    checksums: HashMap::from([
                        (String::from("track"), checksum("binary")),
                        (String::from("track.toml"), checksum("config")),
                        (
                            String::from("track.service"),
                            checksum(&units.service.contents),
                        ),
                    ]),
                    units: Some(units),
                    sysusers: None,
                }
            }

            /// An answer where the binary has the given contents and everything
            /// else is up to date.
            fn answer(&self, binary: &str, active: &str) -> String {
                let host = self.host(&self.targets[0]);

                format!(
                    "\nkick-state file 0 755 {}\nkick-state file 1 644 {}\nkick-state file 2 644 {}\nkick-state service {active}\nkick-state unfinished no\n",
                    checksum(binary),
                    host.checksums["track.toml"],
                    host.checksums["track.service"],
                )
            }

            /// Check access and deploy to each host.
            fn deploy(&self, client: &FakeClient, opts: &Opts, multiplex: bool) -> Deployed {
                let mut o = NoColor::new(Vec::new());
                let mut paths = Vec::new();

                let (result, shown) = terminal::capture(opts.verbose, |scope| {
                    scope.step("deploy").run(|scope| {
                        let mut ssh = Ssh::with_client(scope, Box::new(client.clone()), multiplex)?;
                        self.deploy_with(scope, &mut o, &mut ssh, opts, &mut paths)
                    })
                });

                assert!(client.state.borrow().sockets.is_empty());

                Deployed {
                    printed: String::from_utf8(o.into_inner()).unwrap(),
                    shown,
                    result,
                    paths,
                }
            }

            fn deploy_with(
                &self,
                scope: &Scope,
                o: &mut NoColor<Vec<u8>>,
                ssh: &mut Ssh,
                opts: &Opts,
                paths: &mut Vec<PathBuf>,
            ) -> Result<()> {
                if self.plan.kind == DeployKind::Ssh && !opts.no_check {
                    for (index, target) in self.targets.iter().enumerate() {
                        check(
                            scope,
                            o,
                            opts,
                            &self.plan.config,
                            ssh,
                            index,
                            target,
                            false,
                            REQUIRED_COMMANDS,
                        )?;
                    }
                }

                paths.extend((0..self.targets.len()).filter_map(|index| ssh.control_path(index)));

                let session = Session {
                    opts,
                    plan: &self.plan,
                    ssh,
                    root: Path::new("/src"),
                };

                for (index, target) in self.targets.iter().enumerate() {
                    super::super::step(scope, opts, &target.host, |scope| {
                        session.deploy(
                            scope,
                            o,
                            index,
                            &[String::from("track")],
                            &self.host(target),
                        )
                    })?;
                }

                Ok(())
            }
        }

        struct Deployed {
            /// What a dry run prints.
            printed: String,
            shown: Shown,
            result: Result<()>,
            /// The control paths used.
            paths: Vec<PathBuf>,
        }

        /// The deployment to `host`, which ends the same as all of them.
        fn deployed<'a>(shown: &'a Shown, host: &str) -> DescribedNode<'a> {
            let deploy = shown.group("deploy").task("deploy");
            let host = deploy.step(host);
            assert_eq!(deploy.outcome(), host.outcome(), "{shown}");
            host
        }

        /// How each step of a deployment ended, and its result.
        fn told<'a>(host: &DescribedNode<'a>) -> Vec<(&'a str, Outcome<'a>, Option<&'a str>)> {
            let steps = host.steps();
            let steps = steps.iter();
            steps.map(|s| (s.name(), s.outcome(), s.result())).collect()
        }

        fn client(answer: String) -> FakeClient {
            let client = FakeClient::default();
            client.state.borrow_mut().answer = answer;
            client
        }

        #[test]
        fn shares_one_connection_per_host() {
            let f = Fixture::new(DeployKind::Ssh, &["moore", "deploy@dahl"]);
            let client = client(f.answer("binary", "active"));
            let out = f.deploy(&client, &Opts::default(), true);
            out.result.unwrap();

            let [moore, dahl] = &out.paths[..] else {
                panic!("{:?}", out.paths);
            };

            assert_ne!(moore, dahl);

            // The directory holding the sockets is gone.
            for path in &out.paths {
                assert!(!path.parent().unwrap().exists(), "{}", path.display());
            }

            let moore = moore.display();
            let dahl = dahl.display();

            assert_eq!(
                client.state.borrow().log,
                [
                    format!("master moore {moore}"),
                    format!("master deploy@dahl {dahl}"),
                    format!("reuse moore {moore}"),
                    format!("reuse moore {moore}"),
                    format!("reuse deploy@dahl {dahl}"),
                    format!("reuse deploy@dahl {dahl}"),
                    format!("exit moore {moore}"),
                    format!("exit deploy@dahl {dahl}"),
                ]
            );
        }

        /// The access check, asking for the state and the deployment each log
        /// in when they can't share a connection.
        #[test]
        fn logs_in_for_each_command_without_multiplexing() {
            let f = Fixture::new(DeployKind::Ssh, &["moore"]);
            let answer = f.answer("binary", "active");

            let checked = client(answer.clone());
            let out = f.deploy(&checked, &Opts::default(), false);
            out.result.unwrap();
            assert!(out.paths.is_empty());
            assert_eq!(checked.state.borrow().log, ["login moore "; 3]);

            let opts = Opts {
                no_check: true,
                ..Opts::default()
            };

            let unchecked = client(answer);
            f.deploy(&unchecked, &opts, false).result.unwrap();
            assert_eq!(unchecked.state.borrow().log, ["login moore "; 2]);
        }

        #[test]
        fn sends_only_what_differs() {
            let f = Fixture::new(DeployKind::Ssh, &["moore"]);
            let client = client(f.answer("old binary", "active"));
            let out = f.deploy(&client, &Opts::default(), true);
            out.result.unwrap();

            assert_eq!(out.printed, "");

            let moore = deployed(&out.shown, "moore");
            assert_eq!(
                moore.result(),
                Some("changed 1 of 3 files, track restarted")
            );
            assert_eq!(
                told(&moore),
                [
                    (
                        "comparing with what is installed",
                        Outcome::Ok,
                        Some("1 of 3 files to install")
                    ),
                    ("uploading 1 file", Outcome::Ok, Some("12.3 MB")),
                    (
                        "leaving a marker until everything is done",
                        Outcome::Ok,
                        None
                    ),
                    ("stopping track", Outcome::Ok, Some("binary changed")),
                    (
                        "installing /usr/local/bin/track",
                        Outcome::Ok,
                        Some("changed")
                    ),
                    ("running post_install", Outcome::Ok, Some("track migrate")),
                    ("enabling track", Outcome::Ok, None),
                    ("restarting track", Outcome::Ok, Some("binary changed")),
                    ("checking that track is active", Outcome::Ok, Some("active")),
                    ("removing the marker", Outcome::Ok, None),
                    ("cleaning up the uploaded files", Outcome::Ok, None),
                ]
            );

            let state = client.state.borrow();
            assert_eq!(state.sent, [Some(vec![String::from("track")])]);
            assert_eq!(
                state.ran,
                [
                    "mkdir -p .kick-deploy",
                    "tar -x -f - -C .kick-deploy",
                    r#"mkdir -p "${XDG_STATE_HOME:-$HOME/.local/state}/kick/deploy""#,
                    r#"touch "${XDG_STATE_HOME:-$HOME/.local/state}/kick/deploy/track.service-71020625c7be6c88""#,
                    "sudo -n systemctl stop track 2>/dev/null || true",
                    "sudo -n mkdir -p /usr/local/bin",
                    "sudo -n install -m 0755 .kick-deploy/track /usr/local/bin/track",
                    "track migrate",
                    "sudo -n systemctl enable track",
                    "sudo -n systemctl restart track",
                    "sleep 1",
                    "if sudo -n systemctl is-active --quiet track; then :; else",
                    r#"rm -f "${XDG_STATE_HOME:-$HOME/.local/state}/kick/deploy/track.service-71020625c7be6c88""#,
                    "rm -f .kick-deploy/track",
                ]
            );
        }

        #[test]
        fn stages_nothing_when_nothing_differs() {
            let f = Fixture::new(DeployKind::Ssh, &["moore"]);
            let client = client(f.answer("binary", "active"));
            let out = f.deploy(&client, &Opts::default(), true);
            out.result.unwrap();

            let moore = deployed(&out.shown, "moore");
            assert_eq!(
                moore.result(),
                Some("up to date, 3 files unchanged, track not restarted")
            );
            assert_eq!(
                told(&moore),
                [
                    (
                        "comparing with what is installed",
                        Outcome::Ok,
                        Some("3 files unchanged")
                    ),
                    ("enabling track", Outcome::Ok, None),
                ]
            );

            let state = client.state.borrow();
            assert_eq!(state.sent, [Some(vec![])]);
            assert_eq!(state.ran, ["sudo -n systemctl enable track"]);
        }

        #[test]
        fn failure_names_the_step_and_ends_the_deployment() {
            let f = Fixture::new(DeployKind::Ssh, &["moore", "dahl"]);
            let client = client(f.answer("old binary", "active"));
            client.state.borrow_mut().fails = Some(("track migrate", 7, "no such table"));

            let out = f.deploy(&client, &Opts::default(), true);
            let error = out.result.unwrap_err().to_string();
            assert_eq!(
                error,
                "Failed on `moore` while running post_install `track migrate`: exit code 7"
            );

            let moore = deployed(&out.shown, "moore");
            assert_eq!(moore.outcome(), Outcome::Failed);

            let running = moore.step("running post_install");
            assert_eq!(running.outcome(), Outcome::Failed);
            assert_eq!(running.result(), Some("exit code 7"));
            assert_eq!(running.error(), None, "{}", out.shown);
            assert_eq!(moore.error(), None, "{}", out.shown);
            assert_eq!(running.output(), b"no such table\n");
            assert_eq!(
                running.hints(),
                [
                    "track is stopped; the next `kick deploy` reloads systemd, runs post_install and restarts track, even if no file has changed"
                ]
            );

            // Nothing is sent to the second host.
            assert_eq!(client.state.borrow().sent.len(), 1);
        }

        /// The files which the last deployment installed are left alone, and
        /// everything after them is done again.
        #[test]
        fn finishes_the_last_deployment() {
            let f = Fixture::new(DeployKind::Ssh, &["moore"]);
            let answer = f.answer("binary", "active");
            let client = client(answer.replace("unfinished no", "unfinished yes"));
            let out = f.deploy(&client, &Opts::default(), true);
            out.result.unwrap();

            let moore = deployed(&out.shown, "moore");
            assert_eq!(
                moore.result(),
                Some("finished what was left, 3 files unchanged, track restarted")
            );

            let unfinished = Some("didn't finish last time");
            assert_eq!(
                told(&moore),
                [
                    (
                        "comparing with what is installed",
                        Outcome::Ok,
                        Some("3 files unchanged, didn't finish last time")
                    ),
                    ("reloading systemd", Outcome::Ok, unfinished),
                    ("running post_install", Outcome::Ok, Some("track migrate")),
                    ("enabling track", Outcome::Ok, None),
                    ("restarting track", Outcome::Ok, unfinished),
                    ("checking that track is active", Outcome::Ok, Some("active")),
                    ("removing the marker", Outcome::Ok, None),
                ]
            );

            let state = client.state.borrow();
            assert_eq!(state.sent, [Some(vec![])]);
            assert_eq!(
                state.ran,
                [
                    "sudo -n systemctl daemon-reload",
                    "track migrate",
                    "sudo -n systemctl enable track",
                    "sudo -n systemctl restart track",
                    "sleep 1",
                    "if sudo -n systemctl is-active --quiet track; then :; else",
                    r#"rm -f "${XDG_STATE_HOME:-$HOME/.local/state}/kick/deploy/track.service-71020625c7be6c88""#,
                ]
            );
        }

        /// The service is still running and nothing has been installed.
        #[test]
        fn nothing_is_changed_without_a_marker() {
            let f = Fixture::new(DeployKind::Ssh, &["moore"]);
            let client = client(f.answer("old binary", "active"));
            client.state.borrow_mut().fails = Some(("touch ", 1, "Permission denied"));
            let out = f.deploy(&client, &Opts::default(), true);

            assert_eq!(
                out.result.unwrap_err().to_string(),
                "Failed on `moore` while leaving a marker until everything is done: exit code 1"
            );
            let moore = deployed(&out.shown, "moore");
            assert_eq!(moore.outcome(), Outcome::Failed);

            let marking = moore.step("leaving a marker until everything is done");
            assert_eq!(marking.outcome(), Outcome::Failed);
            assert_eq!(marking.result(), Some("exit code 1"));
            assert_eq!(marking.error(), None, "{}", out.shown);
            assert_eq!(marking.output(), b"Permission denied\n");
            assert_eq!(told(&moore).len(), 3, "{}", out.shown);

            let state = client.state.borrow();
            assert!(state.ran.last().unwrap().starts_with("touch "));
        }

        #[test]
        fn nothing_is_changed_without_an_answer() {
            let f = Fixture::new(DeployKind::Ssh, &["moore"]);
            let client = client(String::from("Welcome to moore!\n"));
            let out = f.deploy(&client, &Opts::default(), true);

            assert_eq!(
                out.result.unwrap_err().display_chain().to_string(),
                "Finding out what is installed on `moore`: No answer for /usr/local/bin/track"
            );
            assert!(client.state.borrow().sent.is_empty());
        }

        /// A dry run only checks access, and prints the commands for a host
        /// where nothing is installed.
        #[test]
        fn dry_run_asks_for_nothing() {
            let f = Fixture::new(DeployKind::Ssh, &["moore"]);
            let client = FakeClient::default();

            let opts = Opts::local(Common {
                dry_run: true,
                ..Common::default()
            });

            let out = f.deploy(&client, &opts, false);
            out.result.unwrap();
            let deploy = out.shown.group("deploy").task("deploy");
            assert_eq!(deploy.outcome(), Outcome::Ok);
            assert!(deploy.steps().is_empty(), "{}", out.shown);
            assert_eq!(client.state.borrow().log, ["login moore "]);
            assert!(client.state.borrow().sent.is_empty());

            let (_, commands) = out
                .printed
                .split_once("# remote commands (if nothing is installed yet):\n")
                .unwrap();

            assert!(
                commands
                    .starts_with("#   mkdir -p .kick-deploy\n#   tar -x -f - -C .kick-deploy\n"),
                "{commands}"
            );
            assert!(!commands.contains("kick_event"), "{commands}");
            assert!(
                commands.ends_with(" bytes> < <tar archive of the uploads>\n"),
                "{commands}"
            );
        }

        #[test]
        fn local_deployment_installs_from_the_sources() {
            let f = Fixture::new(DeployKind::Local, &[]);
            let client = client(f.answer("old binary", "active"));
            let out = f.deploy(&client, &Opts::default(), false);
            out.result.unwrap();

            let localhost = deployed(&out.shown, "localhost");
            assert_eq!(localhost.outcome(), Outcome::Ok);
            assert_eq!(
                localhost.result(),
                Some("changed 1 of 3 files, track restarted")
            );

            let state = client.state.borrow();
            assert_eq!(state.log, ["local", "local"]);
            assert_eq!(state.sent, [None]);
            assert_eq!(
                state.ran,
                [
                    r#"mkdir -p "${XDG_STATE_HOME:-$HOME/.local/state}/kick/deploy""#,
                    r#"touch "${XDG_STATE_HOME:-$HOME/.local/state}/kick/deploy/track.service-71020625c7be6c88""#,
                    "systemctl --user stop track 2>/dev/null || true",
                    "mkdir -p /usr/local/bin",
                    "install -m 0755 /src/track /usr/local/bin/track",
                    "track migrate",
                    "systemctl --user enable track",
                    "systemctl --user restart track",
                    "sleep 1",
                    "if systemctl --user is-active --quiet track; then :; else",
                    r#"rm -f "${XDG_STATE_HOME:-$HOME/.local/state}/kick/deploy/track.service-71020625c7be6c88""#,
                ]
            );
        }
    }
}
