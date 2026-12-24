mod actions;
mod cat;
pub(crate) mod changes;
pub(crate) mod check;
mod compress;
mod config;
mod crate_names;
mod dangerous;
mod deb;
mod define;
mod deploy;
mod deps;
mod execution;
mod gh;
mod github_action;
pub(crate) mod index;
mod init;
mod inspect;
mod install;
mod lint;
mod login;
mod msi;
mod msix;
mod msrv;
mod output;
pub(crate) mod publish;
mod rpm;
mod run;
mod self_update;
mod set;
mod sync;
mod upgrade;
mod variables;
pub(crate) mod version;
mod with_repos;
pub(crate) use self::with_repos::WithRepos;

use crate::manifest::Table;
use std::collections::{BTreeSet, HashSet};
use std::ffi::OsString;
use std::fmt;
use std::path::{Component, Path, PathBuf};
use std::process::ExitCode;
use std::str::{Chars, FromStr};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;

use clap::{Args, CommandFactory, FromArgMatches, Parser, Subcommand};
use directories::{BaseDirs, ProjectDirs};
use fanfare::Scope;
use relative_path::{RelativePath, RelativePathBuf};
use termcolor::StandardStream;
use terrarium::Filesystem;

use crate::config::{Config, Distribution, Os};
use crate::ctxt::Paths;
use crate::env::{Env, GithubToken, SecretString};
use crate::error::{Context, Error, Message, Result};
use crate::execution::{Execution, ExecutionWorktree};
use crate::git_cache::GitCache;
use crate::glob::Fragment;
use crate::model::{Repo, RepoSource, State, load_from_git};
use crate::repo_sets::{RepoSet, SpecialSet, is_expression_char};
use crate::rstr::Secrets;
use crate::tilde::Tilde;
use crate::{GITHUB_TOKEN, KICK_TOML, PARALLELISM, VERSION};
use crate::{
    ctxt, global, model, overlay, repo_sets, system, templates, terminal, tilde, worktree,
};

#[derive(Subcommand)]
enum Command {
    /// Inspect the GitHub actions used by workflows.
    Actions(SharedAction<self::actions::Opts>),
    /// Print the effective name, configuration and variables of each repo.
    ///
    /// The configuration is every layer of `Kick.toml` which applies to the
    /// repo merged as written, and the variables are those templates such as
    /// the readme and workflows are rendered with.
    Cat(SharedAction<self::cat::Opts>),
    /// Review or apply staged changes.
    Changes(ChangesAction),
    /// Checks each repo (default action).
    ///
    /// Problems are reported and fixes are staged, to be written with
    /// `--save`.
    ///
    /// Exits with status 3 if any change is staged but not saved, or if any
    /// problem is reported which kick can't fix, so that `kick check` can gate
    /// CI. Exits with status 1 on errors.
    Check(SharedAction<self::check::Opts>),
    /// Manage the global configuration and the projects registered in it.
    ///
    /// The global configuration is a `Kick.toml` in kick's user configuration
    /// directory (see `kick info`). When kick runs outside of a project it
    /// acts on the projects registered in it. If that directory is a git
    /// checkout, changes made through this command are committed, and `kick
    /// config sync` synchronizes it with its upstream.
    #[command(alias = "project")]
    Config(ConfigAction),
    /// Build a .deb package (builtin).
    Deb(SharedAction<self::deb::Opts>),
    /// Collect and define release variables.
    Define(SharedAction<self::define::Opts>),
    /// Deploy a project over ssh.
    Deploy(SharedAction<self::deploy::Opts>),
    /// Find the repos which depend on a crate.
    ///
    /// Reports every declaration of the crate in the Cargo.toml files of each
    /// repo's workspace, including renamed, target-specific and workspace
    /// dependencies. This only reads local manifests and never contacts a
    /// registry.
    Deps(SharedAction<self::deps::Opts>),
    /// Inspect, continue, or garbage-collect serialized execution plans.
    #[command(alias = "exec")]
    Execution(ExecutionAction),
    /// List and inspect configurable check lints.
    #[command(alias = "lints")]
    Lint(LintAction),
    /// Interact with the github API parameterized over repositories.
    #[command(name = "gh")]
    Github(SharedAction<self::gh::Opts>),
    /// Run a github action.
    GithubAction(SharedAction<self::github_action::Opts>),
    /// Build a .tar.gz package.
    Gzip(SharedAction<self::compress::Opts>),
    /// List paths used by kick.
    Info(SharedOptions),
    /// Set up kick's user configuration directory by cloning a git repository
    /// holding kick configuration into it.
    ///
    /// The directory (see `kick info`) must be missing or empty, unless
    /// `--force` is given, which moves it aside first. Afterwards `kick config
    /// sync` keeps the clone up to date with its upstream.
    Init(InitAction),
    /// Show the configuration kick loaded and the repos it would act on.
    ///
    /// This takes the same repo selection options as other commands, such as
    /// `--all`, `-p` and `--set`, and reports every configuration file which
    /// was looked for in load order, load errors, every repo and whether the
    /// selection includes it, and the effective configuration of selected
    /// repos.
    Inspect(SharedAction<self::inspect::Opts>),
    /// Build a project as described by its `[build]` section and install it on
    /// this machine.
    Install(SharedAction<self::install::Opts>),
    /// Configure github authentication.
    ///
    /// This can be configured by setting the `GITHUB_TOKEN` environment
    /// variable, passing `--github-token` with the token to any command, or
    /// writing the token to your .github-token configuration file using this
    /// command.
    Login(SharedAction<self::login::Opts>),
    /// Build an .msi package (builtin).
    Msi(SharedAction<self::msi::Opts>),
    /// Build an .msix package (builtin).
    Msix(SharedAction<self::msix::Opts>),
    /// Find the minimum supported rust version.
    Msrv(SharedAction<self::msrv::Opts>),
    /// Publish packages, each one after the packages it depends on.
    Publish(SharedAction<self::publish::Opts>),
    /// Build an .rpm package (builtin).
    Rpm(SharedAction<self::rpm::Opts>),
    /// Run a custom command.
    Run(SharedAction<self::run::Opts>),
    /// Manage persistent and temporary repository sets.
    Set(SetAction),
    /// Synchronize repositories.
    Sync(SharedAction<self::sync::Opts>),
    /// Replace the running kick with the latest release.
    SelfUpdate(SharedOptions),
    /// Removed, see `self-update` and `upgrade`.
    #[command(hide = true, disable_help_flag = true)]
    Update(RemovedAction),
    /// Perform a repository aware cargo upgrade. In particular this prevents
    /// packages which have been denylisted from being upgraded.
    ///
    /// The changes are staged and only written with `--save`.
    Upgrade(SharedAction<self::upgrade::Opts>),
    /// Print the effective variables of each repo.
    ///
    /// Prints every templating variable which applies to the repo, including
    /// merged `[variables]` layers and derived package, rust version and
    /// pseudo-random variables.
    Variables(SharedAction<self::variables::Opts>),
    /// Modify package versions.
    Version(SharedAction<self::version::Opts>),
    /// Build a .zip package.
    Zip(SharedAction<self::compress::Opts>),
}

impl Command {
    fn requires_token(&self) -> bool {
        matches!(self, Command::Github(..))
    }

    fn shared(&self) -> &SharedOptions {
        match self {
            Command::Actions(c) => &c.shared,
            Command::Cat(c) => &c.shared,
            Command::Changes(c) => &c.shared,
            Command::Check(c) => &c.shared,
            Command::Deb(c) => &c.shared,
            Command::Define(c) => &c.shared,
            Command::Deploy(c) => &c.shared,
            Command::Deps(c) => &c.shared,
            Command::Execution(c) => &c.shared,
            Command::Lint(c) => &c.shared,
            Command::Github(c) => &c.shared,
            Command::GithubAction(c) => &c.shared,
            Command::Gzip(c) => &c.shared,
            Command::Info(shared) => shared,
            Command::Init(c) => &c.shared,
            Command::Inspect(c) => &c.shared,
            Command::Install(c) => &c.shared,
            Command::Login(c) => &c.shared,
            Command::Msi(c) => &c.shared,
            Command::Msix(c) => &c.shared,
            Command::Msrv(c) => &c.shared,
            Command::Config(c) => &c.shared,
            Command::Publish(c) => &c.shared,
            Command::Rpm(c) => &c.shared,
            Command::Run(c) => &c.shared,
            Command::Set(c) => &c.shared,
            Command::Sync(c) => &c.shared,
            Command::SelfUpdate(shared) => shared,
            Command::Update(c) => &c.shared,
            Command::Upgrade(c) => &c.shared,
            Command::Variables(c) => &c.shared,
            Command::Version(c) => &c.shared,
            Command::Zip(c) => &c.shared,
        }
    }

    fn repo(&self) -> Option<&RepoOptions> {
        match self {
            Command::Actions(c) => Some(&c.repo),
            Command::Cat(c) => Some(&c.repo),
            Command::Changes(..) => None,
            Command::Check(action) => Some(&action.repo),
            Command::Deb(c) => Some(&c.repo),
            Command::Define(c) => Some(&c.repo),
            Command::Deploy(c) => Some(&c.repo),
            Command::Deps(c) => Some(&c.repo),
            Command::Execution(..) => None,
            Command::Github(c) => Some(&c.repo),
            Command::GithubAction(c) => Some(&c.repo),
            Command::Gzip(c) => Some(&c.repo),
            Command::Info(..) => None,
            Command::Init(..) => None,
            Command::Inspect(c) => Some(&c.repo),
            Command::Install(c) => Some(&c.repo),
            Command::Login(..) => None,
            Command::Msi(c) => Some(&c.repo),
            Command::Msix(c) => Some(&c.repo),
            Command::Msrv(c) => Some(&c.repo),
            Command::Config(..) => None,
            Command::Lint(..) => None,
            Command::Publish(c) => Some(&c.repo),
            Command::Rpm(c) => Some(&c.repo),
            Command::Run(c) => Some(&c.repo),
            Command::Set(c) => c.action.repo(),
            Command::Sync(c) => Some(&c.repo),
            Command::SelfUpdate(..) => None,
            Command::Update(..) => None,
            Command::Upgrade(c) => Some(&c.repo),
            Command::Variables(c) => Some(&c.repo),
            Command::Version(c) => Some(&c.repo),
            Command::Zip(c) => Some(&c.repo),
        }
    }

    /// Whether this command should evaluate in the global repo context when
    /// global repos are configured, even when invoked inside a project.
    #[inline]
    fn prefers_global_repos(&self) -> bool {
        matches!(self, Command::Set(c) if c.action.is_show())
    }
}

impl Default for Command {
    fn default() -> Self {
        Self::Check(SharedAction {
            shared: SharedOptions::default(),
            repo: RepoOptions::default(),
            action: self::check::Opts::default(),
        })
    }
}

#[derive(Default, Debug, Parser)]
struct SharedOptions {
    /// Specify custom root folder for project hierarchy.
    #[arg(long)]
    root: Option<PathBuf>,
    /// Save any proposed or loaded changes.
    ///
    /// Nothing is saved if any file changed since its changes were staged or
    /// fails to save, unless `--partial` is specified.
    #[arg(long)]
    save: bool,
    /// With `--save`, save every change which can be saved and keep the rest
    /// staged, rather than saving nothing if any change can't be saved.
    #[arg(long)]
    partial: bool,
    /// Enable trace level logging.
    #[arg(long)]
    trace: bool,
    /// Enable debug level logging.
    #[arg(long)]
    debug: bool,
    /// Print the commands which are run, repeated for more.
    ///
    /// Prints each command, quoted so that it can be pasted into a shell, with
    /// what it printed and how it ended. These may only appear once the step
    /// which ran the command is over. Small lookups such as `git rev-parse` are
    /// only printed with `-VV`.
    ///
    /// Also prints each configuration file which is loaded to stderr, in load
    /// order, marking missing ones and the `[repo."<path>"]` sections which
    /// apply. `run`, `github-action`, `msrv`, `deploy` and `install` print
    /// more as documented for them, and the packaging commands list the files
    /// they include.
    #[arg(long, short = 'V', action = clap::ArgAction::Count)]
    verbose: u8,
    /// Provide an access token to use to access the Github API.
    ///
    /// This can also be set through the GITHUB_TOKEN environment variable, or
    /// by setting a token with the login command.
    #[arg(long)]
    github_token: Option<SecretString>,
    /// List all found system tools.
    #[arg(long)]
    list_tools: bool,
    /// The number of operations to do in parallel.
    ///
    /// Defaults to 8. Can also be configured via the `KICK_PARALLELISM`
    /// environment variable.
    #[arg(long, short = 'j', global = true)]
    parallelism: Option<usize>,
    /// Don't draw what is running, only print lines as steps complete.
    ///
    /// Can also be set through the `KICK_NO_TUI` or `KICK_PLAIN` environment
    /// variables, and is the default when stderr is not a terminal, or `TERM`
    /// is `dumb`. Colors are not affected, see the `KICK_COLOR` and `NO_COLOR`
    /// environment variables.
    #[arg(long, global = true)]
    no_tui: bool,
}

impl SharedOptions {
    fn parallelism(&self) -> usize {
        if let Some(n) = self.parallelism {
            return n.max(1);
        }

        if let Ok(raw) = std::env::var("KICK_PARALLELISM")
            && let Ok(n) = raw.trim().parse::<usize>()
        {
            return n.max(1);
        }

        PARALLELISM
    }
}

#[derive(Default, Debug, Parser)]
struct RepoOptions {
    /// Force processing of all repos, even if the current directory is inside
    /// of one of them.
    ///
    /// Inside of a project, this runs over the repos declared in the global
    /// configuration instead if it declares any.
    #[arg(long)]
    all: bool,
    /// Only run over the specified repos.
    ///
    /// A path to an existing directory (relative to the current directory,
    /// absolute, or starting with `~/`) selects the repo containing it.
    /// Anything else is matched against the repo paths relative to the root,
    /// and may use the wildcards `*`, `?` and `[..]`.
    ///
    /// Inside of a project, a directory outside of it which belongs to a repo
    /// declared in the global configuration selects among the global repos
    /// instead.
    #[arg(long = "path", short = 'p', value_name = "PATH")]
    repos: Vec<String>,
    /// Only run over the repos with the specified names.
    ///
    /// A repo's name is its `alias` if configured, else its `name`, else the
    /// last component of its directory. A name which matches no repo, or more
    /// than one, is an error. Combines with `-p`, selecting the repos matched
    /// by either.
    ///
    /// Inside of a project, a name which matches no repo in it but one declared
    /// in the global configuration selects among the global repos instead.
    #[arg(long = "repo-name", short = 'n', value_name = "NAME")]
    names: Vec<String>,
    /// If we should fetch the latest updates from remotes before filtering.
    #[arg(long)]
    fetch: bool,
    /// Only run over repos which have declared that the same operating system
    /// is supported.
    #[arg(long)]
    supported_os: bool,
    /// Load sets of repositories to operate on. These can take the operators +
    /// to add, - to remove, ^ to get the difference, and & to intersect.
    ///
    /// This allows for flexible expressions like @all - ignore or good - @dirty
    ///
    /// Sets prefixed with @ are special sets. @all refers to all repos. @dirty
    /// refers to dirty repos as detected by vcs. @outdated refers to repos that
    /// are out-of-date with remote. @cached refers to repos with staged changes.
    /// @unreleased refers to repos that point to a revision which does not have
    /// a remote tag.
    ///
    /// Any other @<group> refers to the repos in that group, as configured with
    /// `groups`. Repos with a Cargo.toml are in @rust unless `auto_groups` is
    /// disabled.
    ///
    /// Specifying `--set` implies `--all`.
    #[arg(long)]
    set: Vec<SetOperations>,
    /// Save remaining or failed repos to the specified set.
    ///
    /// In case an operation is cancelled, or for repos where the operation
    /// fails, this will cause the remaining repos to be saved to the set of the
    /// specified names, which can contain a-z, A-Z, 0-9 and _.
    #[arg(long, value_parser = new_set_name)]
    set_remaining: Vec<String>,
}

fn new_set_name(name: &str) -> Result<String> {
    repo_sets::validate_new_name(name)?;
    Ok(name.to_owned())
}

impl RepoOptions {
    fn has_set(&self) -> bool {
        !self.set.iter().all(|s| s.is_empty())
    }

    fn is_all(&self) -> bool {
        self.all || self.has_set()
    }
}

#[derive(Debug, Clone)]
enum Set {
    Special(SpecialSet),
    Group(String),
    Named(String),
}

#[derive(Default, Debug, Clone)]
struct SetOperations {
    sets: Vec<(SetOp, Set)>,
}

impl FromStr for SetOperations {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        struct Parser<I>(I);

        impl Parser<Chars<'_>> {
            fn peek(&self) -> char {
                self.0.clone().next().unwrap_or('\0')
            }

            fn skip(&mut self, n: usize) {
                for _ in 0..n {
                    _ = self.0.next();
                }
            }

            fn next(&mut self) -> char {
                self.0.next().unwrap_or('\0')
            }

            fn skip_whitespace(&mut self) {
                while self.peek().is_whitespace() {
                    self.skip(1);
                }
            }

            fn remaining(&self) -> &str {
                self.0.as_str()
            }
        }

        let mut sets = Vec::new();

        let mut p = Parser(s.chars());

        // Buffer to collect identifiers.
        let mut id = String::new();
        // Only allow first set to not have an operator.
        let mut first = true;

        loop {
            p.skip_whitespace();

            let (n, op) = match p.peek() {
                '+' | '|' => (1, SetOp::Add),
                '-' => (1, SetOp::Sub),
                '^' => (1, SetOp::Difference),
                '&' => (1, SetOp::Intersection),
                _ if first => (0, SetOp::Add),
                '\0' => break,
                c => {
                    return Err(Error::new(Message::SetOpExpected { found: c }));
                }
            };

            first = false;

            p.skip(n);
            p.skip_whitespace();

            while p.peek() == '@' || is_expression_char(p.peek()) {
                id.push(p.next());
            }

            if id.is_empty() {
                return Err(Error::new(Message::SetNameExpected {
                    remaining: p.remaining().to_owned(),
                }));
            }

            let set = if let Some(special) = id.strip_prefix('@') {
                match SpecialSet::from_name(special) {
                    Some(special) => Set::Special(special),
                    None => Set::Group(special.to_owned()),
                }
            } else {
                Set::Named(id.to_string())
            };

            sets.push((op, set));
            id.clear();
        }

        Ok(SetOperations { sets })
    }
}

impl SetOperations {
    fn is_empty(&self) -> bool {
        self.sets.is_empty()
    }
}

impl fmt::Display for SetOperations {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (index, (op, set)) in self.sets.iter().enumerate() {
            match (index, op) {
                (0, SetOp::Add) => {}
                (_, SetOp::Add) => f.write_str(" + ")?,
                (_, SetOp::Sub) => f.write_str(" - ")?,
                (_, SetOp::Difference) => f.write_str(" ^ ")?,
                (_, SetOp::Intersection) => f.write_str(" & ")?,
            }

            match set {
                Set::Special(special) => write!(f, "@{}", special.name())?,
                Set::Group(group) => write!(f, "@{group}")?,
                Set::Named(name) => f.write_str(name)?,
            }
        }

        Ok(())
    }
}

#[derive(Debug, Clone, Copy)]
enum SetOp {
    Add,
    Sub,
    Difference,
    Intersection,
}

#[derive(Parser)]
#[command(version = None)]
struct SharedAction<A>
where
    A: Args,
{
    #[command(flatten)]
    action: A,
    #[command(flatten)]
    repo: RepoOptions,
    #[command(flatten)]
    shared: SharedOptions,
}

/// Accepts anything, so that every use of a removed command is told what
/// replaced it.
#[derive(Parser)]
#[command(version = None)]
struct RemovedAction {
    #[arg(trailing_var_arg = true, allow_hyphen_values = true, hide = true)]
    args: Vec<OsString>,
    #[arg(skip)]
    shared: SharedOptions,
}

#[derive(Parser)]
#[command(version = None)]
struct ConfigAction {
    #[command(flatten)]
    action: self::config::Opts,
    #[command(flatten)]
    shared: SharedOptions,
}

#[derive(Parser)]
#[command(version = None)]
struct LintAction {
    #[command(flatten)]
    action: self::lint::Opts,
    #[command(flatten)]
    shared: SharedOptions,
}

#[derive(Parser)]
#[command(version = None)]
struct InitAction {
    #[command(flatten)]
    action: self::init::Opts,
    #[command(flatten)]
    shared: SharedOptions,
}

#[derive(Parser)]
#[command(version = None)]
struct SetAction {
    #[command(flatten)]
    action: self::set::Opts,
    #[command(flatten)]
    shared: SharedOptions,
}

#[derive(Parser)]
#[command(version = None)]
struct ChangesAction {
    #[command(flatten)]
    action: self::changes::Opts,
    #[command(flatten)]
    shared: SharedOptions,
}

#[derive(Parser)]
#[command(version = None)]
struct ExecutionAction {
    #[command(flatten)]
    action: self::execution::Opts,
    #[command(flatten)]
    shared: SharedOptions,
}

/// Give your projects a good 🦶!
///
/// Kick optionally reads Kick.toml, for how to configure projects. To learn
/// how to use kick, see the manual:
///
/// https://udoprog.github.io/kick/#/manual/
#[derive(Default, Parser)]
#[command(author, version = VERSION, max_term_width = 80)]
pub(crate) struct Opts {
    /// Action to perform. Defaults to `check`.
    #[command(subcommand)]
    action: Command,
}

/// The command line, with help and usage errors colored or not.
fn command(colored: bool) -> clap::Command {
    let color = if colored {
        clap::ColorChoice::Always
    } else {
        clap::ColorChoice::Never
    };

    Opts::command().color(color)
}

/// Parse arguments. An error, which help is too, comes with whether the stream
/// it is written to is colored.
fn parse_args<I, T>(
    args: I,
    stdout_colored: bool,
    stderr_colored: bool,
) -> Result<Opts, (bool, clap::Error)>
where
    I: IntoIterator<Item = T>,
    T: Into<OsString> + Clone,
{
    let mut command = Opts::command();

    command
        .try_get_matches_from_mut(args)
        .and_then(|mut matches| {
            Opts::from_arg_matches_mut(&mut matches).map_err(|error| error.format(&mut command))
        })
        .map_err(|error| {
            let colored = if error.use_stderr() {
                stderr_colored
            } else {
                stdout_colored
            };

            (colored, error)
        })
}

/// Parse the arguments, exiting with help or a usage error.
pub(crate) fn parse() -> Opts {
    terminal::configure_colors();

    let args = std::env::args_os();

    match parse_args(
        args,
        terminal::is_stdout_colored(),
        terminal::is_stderr_colored(),
    ) {
        Ok(opts) => opts,
        Err((colored, error)) => error.with_cmd(&command(colored)).exit(),
    }
}

impl Opts {
    /// Configure how much is shown, giving the flags which say so to fanfare.
    pub(crate) fn flags(&self) -> fanfare::Flags {
        let shared = self.action.shared();
        terminal::configure(shared.no_tui, shared.verbose, shared.debug, shared.trace)
    }
}

fn update_removed() -> Error {
    Error::new(Message::UpdateCommandRemoved)
}

/// The credentials git has for GitHub, if any.
fn git_credentials(scope: &Scope, system: &system::System) -> Option<system::git::Credentials> {
    let git = system.git.first()?;

    match git.get_credentials(scope, "github.com", "https") {
        Ok(credentials) => {
            tracing::trace!("Using git credentials for github.com");
            Some(credentials)
        }
        Err(e) => {
            tracing::trace!("Failed to get git credentials: {e}");
            None
        }
    }
}

/// The environment along with the token given on the command line, if any.
fn given_env(shared: &SharedOptions) -> Env {
    let mut env = Env::new();
    let token = shared.github_token.clone();
    env.github_tokens.extend(token.map(GithubToken::cli));
    env.update_from_env();
    env
}

/// Every secret which is known without a project.
fn known_secrets(
    scope: &Scope,
    fs: &Filesystem,
    shared: &SharedOptions,
    config: Option<&Path>,
) -> Result<Secrets> {
    let mut env = given_env(shared);

    if let Some(path) = config.map(|p| p.join(GITHUB_TOKEN))
        && let Some(secret) = crate::env::read_secret_string(fs, &path)?
    {
        env.github_tokens.push(GithubToken::path(&path, secret));
    }

    let system = system::detect(scope, fs)?;
    let credentials = git_credentials(scope, &system);
    Ok(ctxt::secrets(&env, credentials.as_ref()))
}

pub(crate) async fn entry(
    scope: &Scope,
    fs: &Filesystem,
    opts: Opts,
    interrupt: fanfare::Interrupt,
) -> Result<ExitCode> {
    if let Command::Update(..) = opts.action {
        return Err(update_removed());
    }

    let term = Arc::new(AtomicBool::new(false));

    let shared = opts.action.shared();

    // NB: Programs which are run have these, so they are hidden from the start.
    terminal::add_secrets(&ctxt::secrets(&given_env(shared), None));

    thread::spawn({
        let term = term.clone();

        move || {
            interrupt.wait();
            term.store(true, Ordering::SeqCst);
        }
    });

    let repo_opts = opts.action.repo();

    let project_dirs = ProjectDirs::from("se", "tedro", "kick");
    let home = BaseDirs::new().map(|d| d.home_dir().to_owned());

    if let Some(home) = &home {
        tilde::set_home(home);
    }
    let global_path = project_dirs
        .as_ref()
        .map(|p| p.config_dir().join(KICK_TOML));

    if let Command::Init(init) = &opts.action {
        let Some(project_dirs) = &project_dirs else {
            return Err(Error::new(Message::MissingConfigDir));
        };

        let system = system::detect(scope, fs)?;

        let cx = self::init::Cx {
            dir: project_dirs.config_dir(),
            git: system.git.first(),
        };

        self::init::entry(scope, &cx, &init.action)?;
        return Ok(ExitCode::SUCCESS);
    }

    if let Command::Lint(lint) = &opts.action {
        self::lint::entry(&lint.action)?;
        return Ok(ExitCode::SUCCESS);
    }

    if let Command::Config(config) = &opts.action {
        let (Some(home), Some(global_path)) = (&home, &global_path) else {
            return Err(Error::new(Message::MissingHomeAndConfigDir));
        };

        let current_dir = fs.current_dir().context(Message::GettingCurrentDir)?;
        let system = system::detect(scope, fs)?;

        let cx = self::config::Cx {
            fs,
            config: global_path,
            home,
            current_dir: &current_dir,
            git: system.git.first(),
        };

        self::config::entry(scope, &cx, &config.action)?;
        return Ok(ExitCode::SUCCESS);
    }

    let current_dir = fs.current_dir().context(Message::GettingCurrentDir)?;

    let state_base = project_dirs
        .as_ref()
        .map(|p| p.state_dir().unwrap_or_else(|| p.data_local_dir()));
    // NB: Without a home directory they are stored in the root of the project,
    // like sets and changes are.
    let execution_fallback = match (&project_dirs, &shared.root) {
        (Some(dirs), _) => dirs.config_dir().to_owned(),
        (None, Some(root)) => root.clone(),
        (None, None) => find_root(fs, &current_dir, None, None).0,
    };
    let execution_store =
        crate::execution::ExecutionStore::new(fs, state_base, &execution_fallback);

    if let Err(error) = execution_store.secure() {
        tracing::warn!(
            "Others might be able to read stored executions: {}",
            error.display_chain()
        );
    }

    let mut continuing_execution = if let Command::Execution(exec_opts) = &opts.action {
        match exec_opts.action.continue_target() {
            None => {
                self::execution::entry_store(
                    &exec_opts.action,
                    fs,
                    &execution_store,
                    state_base,
                    exec_opts.shared.verbose,
                    || {
                        let config = project_dirs.as_ref().map(|p| p.config_dir());
                        known_secrets(scope, fs, shared, config)
                    },
                )?;
                return Ok(ExitCode::SUCCESS);
            }
            Some(id) => {
                let exec = execution_store.load_or_latest(id)?;
                if !exec.has_remaining() {
                    let (succeeded, _, _) = exec.counts();
                    println!(
                        "Execution `{}` is already complete ({succeeded} succeeded)",
                        exec.id
                    );
                    return Ok(ExitCode::SUCCESS);
                }
                Some(exec)
            }
        }
    } else {
        None
    };

    let mut global = match (&home, &global_path) {
        (Some(home), Some(path)) => Some(global::Global::new(fs, path, home, false)),
        _ => None,
    };

    let (root, current_path, global_repos) = if let Some(exec) = &continuing_execution {
        if exec.global {
            let root = home.clone().unwrap_or_else(|| exec.root.clone());
            (root, None, true)
        } else {
            (exec.root.clone(), None, false)
        }
    } else {
        match &shared.root {
            Some(root) => {
                let root = fs
                    .canonicalize(root)
                    .with_context(|| Message::CanonicalizingPath(root.clone()))?;
                let current = fs.current_dir().context(Message::GettingCurrentDir)?;
                let current = fs
                    .canonicalize(current)
                    .with_context(|| Message::CanonicalizingPath(current_dir.clone()))?;

                let current_path = if let Ok(prefix) = current.strip_prefix(&root) {
                    Some(
                        RelativePathBuf::from_path(prefix)
                            .with_context(|| Message::RelativePathFromPath(prefix.to_owned()))?,
                    )
                } else {
                    None
                };

                (root.to_owned(), current_path, false)
            }
            None => {
                let found = find_root(fs, &current_dir, home.as_deref(), global.as_ref());

                match (&home, &global) {
                    (Some(home), Some(global))
                        if !found.2
                            && ((opts.action.prefers_global_repos()
                                && global.declares_repos())
                                || selects_global_repos(
                                    scope,
                                    fs,
                                    &current_dir,
                                    &found.0,
                                    repo_opts,
                                    global,
                                )) =>
                    {
                        tracing::trace!(
                            "Using repos from global configuration {}",
                            global.path.tilde()
                        );
                        (home.clone(), None, true)
                    }
                    _ => found,
                }
            }
        }
    };

    if let Some(global) = &mut global {
        global.provides_repos = global_repos;
    }

    // NB: State written by kick is stored in the root of the project, or in
    // the user configuration directory when acting on global repos.
    let state_dir = match project_dirs.as_ref() {
        Some(dirs) if global_repos => dirs.config_dir().to_owned(),
        _ => root.clone(),
    };

    let paths = Paths {
        root: &root,
        current: current_path.as_deref(),
        config: project_dirs.as_ref().map(|p| p.config_dir()),
        cache: project_dirs.as_ref().map(|p| p.cache_dir()),
        redirect: None,
        home: home.as_deref(),
    };

    tracing::trace!(?paths, "Using paths");

    let mut env = Env::new();
    tracing::trace!(?env, "Using environment");

    if let Some(github_token) = &shared.github_token {
        env.github_tokens
            .push(GithubToken::cli(github_token.clone()));
    }

    for p in paths
        .config
        .into_iter()
        .map(|p| p.join(GITHUB_TOKEN))
        .chain((!global_repos).then(|| root.join(GITHUB_TOKEN)))
    {
        if let Some(secret) = crate::env::read_secret_string(fs, &p)? {
            env.github_tokens.push(GithubToken::path(&p, secret));
        }

        let issues = crate::fs::test_secure(fs, &p);

        for issue in issues {
            if let Err(e) = issue.fix(fs, &p).with_context(|| Message::Path(p.clone())) {
                tracing::error!("{}: {issue}: {}", p.tilde(), e.display_chain());
            }
        }
    }

    env.update_from_env();
    terminal::add_secrets(&ctxt::secrets(&env, None));

    if env.github_tokens.is_empty() {
        if opts.action.requires_token() {
            tracing::error!("No github token found");
        } else {
            tracing::warn!(
                "No github token found, heavy rate limiting will apply if accessing the Github"
            )
        }

        tracing::info!("See `kick login --help` for more information on how to set this up");
    }

    let templating = templates::Templating::new()?;
    let defaults = crate::config::defaults();

    // NB: `inspect` reports configuration errors instead of failing on them.
    let inspecting = matches!(opts.action, Command::Inspect(..));
    let mut report = self::inspect::Collected::default();

    let config = load_config(
        fs,
        paths,
        global.as_ref(),
        &templating,
        &defaults,
        inspecting,
        shared.verbose > 0,
        &mut report,
    )?;

    let os = match std::env::consts::OS {
        "linux" => Os::Linux,
        "windows" => Os::Windows,
        "macos" => Os::Mac,
        other => Os::Other(other.into()),
    };

    let dist = match &os {
        Os::Linux => Distribution::linux_distribution(fs).unwrap_or_default(),
        _ => Distribution::Other,
    };

    let system = system::detect(scope, fs)?;

    if shared.list_tools {
        println!("Os: {os}, Dist: {dist}");

        let shell = os.shell();

        for (name, path, extra) in system.tools() {
            let path = path.to_string_lossy();
            let path = shell.escape(path.as_ref());

            if let Some(extra) = extra {
                println!("{name} ({extra}): {path}");
            } else {
                println!("{name}: {path}");
            }
        }
    } else {
        tracing::debug!("Os: {os}, Dist: {dist}");
    }

    let (mut repos, from_group) = match collect_repos(scope, fs, &config, &root, system.git.first())
    {
        Ok(collected) => collected,
        Err(error) if inspecting => {
            report.selection_error = Some(error);
            (Vec::new(), false)
        }
        Err(error) => return Err(error),
    };

    let persistent_sets_dir = state_dir.join("sets");
    let temporary_sets_dir = repo_sets::RepoSets::temporary_dir(
        fs,
        state_base,
        &root,
        global_repos,
        &persistent_sets_dir,
    );
    let mut sets = repo_sets::RepoSets::new(fs, persistent_sets_dir, temporary_sets_dir)?;

    if let Some(exec) = &continuing_execution {
        let remaining: HashSet<RelativePathBuf> = exec.remaining_repos().into_iter().collect();
        for repo in &repos {
            if !remaining.contains(repo.path()) {
                repo.disable();
            }
        }
    }

    // When running from a git worktree nested inside of a registered repo, use
    // the worktree as that repo's working directory.
    // `kick changes` takes no repo options, but must write into the same
    // worktree that `kick check` staged its changes for.
    let staged_only = matches!(opts.action, Command::Changes(..));

    let worktree = match &continuing_execution {
        Some(exec) => continued_worktree(fs, &root, exec, &repos, from_group),
        None => nested_worktree(fs, paths, repo_opts, staged_only, &repos, from_group),
    };

    let worktree = match worktree {
        Ok(worktree) => worktree,
        Err(error) if inspecting => {
            report.selection_error = Some(error);
            None
        }
        Err(error) => return Err(error),
    };

    let (paths, mut config) = match &worktree {
        Some((repo, checkout)) => {
            let paths = Paths {
                redirect: Some(ctxt::Redirect {
                    repo,
                    worktree: checkout,
                }),
                ..paths
            };

            if shared.verbose > 0 {
                eprintln!("config: reloading for worktree {checkout}");
            }

            // Reload the configuration so that repo configuration and
            // templates are read from the worktree.
            let config = load_config(
                fs,
                paths,
                global.as_ref(),
                &templating,
                &defaults,
                inspecting,
                shared.verbose > 0,
                &mut report,
            )?;
            (paths, config)
        }
        None => (paths, config),
    };

    // This is `true` if the current directory is currently inside one of the
    // repos.
    let in_repo_path = paths
        .current
        .is_some_and(|p| repos.iter().any(|m| p.starts_with(m.path())));

    if let Some(opts) = repo_opts {
        let result = apply_repo_options(
            scope,
            fs,
            opts,
            paths,
            &current_dir,
            home.as_deref(),
            &config,
            &os,
            &system,
            &repos,
            &sets,
            in_repo_path,
            from_group,
            shared.parallelism(),
        );

        match result {
            Ok(exclusions) => {
                report.exclusions = exclusions;
            }
            Err(error) if inspecting && report.selection_error.is_none() => {
                report.selection_error = Some(error);
            }
            Err(error) => return Err(error),
        }
    }

    if repo_opts.is_some() || continuing_execution.is_some() {
        load_discovered_urls(scope, fs, &mut repos, &root, system.git.first());
    }

    if let Command::Inspect(inspect) = &opts.action {
        let cx = self::inspect::Inspect {
            fs,
            paths,
            worktree: worktree
                .as_ref()
                .map(|(r, c)| (r.as_relative_path(), c.as_relative_path())),
            config: &config,
            global: global.as_ref(),
            repos: &repos,
            from_group,
            in_repo_path,
            repo_opts: &inspect.repo,
            os: &os,
            collected: report,
        };

        return self::inspect::entry(&cx, &inspect.action);
    }

    if let Some((repo, checkout)) = &worktree
        && repos
            .iter()
            .any(|r| r.path().normalize() == repo.normalize() && !r.is_disabled())
    {
        let dir = checkout.to_path(&root);
        let dir = fs.canonicalize(&dir).unwrap_or(dir);
        let repo = if repo.as_str().is_empty() {
            RelativePath::new(".")
        } else {
            repo.as_relative_path()
        };
        tracing::info!("using worktree {} for repo {repo}", dir.tilde());
    }

    let worktree_dir = worktree
        .as_ref()
        .map(|(_, checkout)| checkout.to_path(&root));
    let changes_file = crate::changes::ChangesFile::new(
        fs,
        state_base,
        crate::changes::Target::new(fs, &root, worktree_dir.as_deref()),
        global_repos,
        &state_dir,
    );

    let git_credentials = git_credentials(scope, &system);
    terminal::add_secrets(&ctxt::secrets(&env, git_credentials.as_ref()));

    if let Command::Check(check) = &opts.action {
        config.apply_lint_overrides(&check.action.lints)?;
    }

    let cx = ctxt::Ctxt {
        fs,
        term,
        system: &system,
        git_credentials: &git_credentials,
        os,
        dist,
        paths,
        config: &config,
        repos: &repos,
        rustc_version: ctxt::rustc_version(scope),
        warnings: std::sync::Mutex::new(Vec::new()),
        changes: std::sync::Mutex::new(Vec::new()),
        env: &env,
        overlay: overlay::Overlay::new(fs),
    };

    let mut with_repos = WithRepos::new(scope, cx, &mut sets, shared.parallelism());
    // Commands which only show changes neither save them nor touch an
    // existing changes.gz.
    let mut read_only = false;
    // Problems found by `kick check` which are left to fix by hand, `None`
    // for other commands.
    let mut check_problems = None;

    match &opts.action {
        Command::Actions(opts) => {
            read_only = true;
            self::actions::entry(&mut with_repos, &opts.action)?;
        }
        Command::Cat(opts) => {
            read_only = true;
            self::cat::entry(&mut with_repos, &opts.action)?;
        }
        Command::Variables(opts) => {
            read_only = true;
            self::variables::entry(&mut with_repos, &opts.action)?;
        }
        Command::Check(opts) => {
            check_problems = Some(self::check::entry(&mut with_repos, &opts.action).await?);
        }
        Command::Inspect(..) => {
            return Err(Error::new(Message::Bug {
                what: "`kick inspect` was not handled before processing repos",
            }));
        }
        Command::Info(..) => {
            println!("Os: {}", with_repos.cx.os);
            println!("Dist: {}", with_repos.cx.dist);
            println!("Root: {}", with_repos.cx.paths.root.tilde());

            if let Some(current) = with_repos.cx.paths.current {
                println!("Current: {current}");
            }

            if let Some(config) = with_repos.cx.paths.config {
                println!("Config: {}", config.tilde());
            }

            if let Some(cache) = with_repos.cx.paths.cache {
                println!("Cache: {}", cache.tilde());
            }

            if let Some(global) = &global {
                let state = if fs.is_file(&global.path) {
                    "present"
                } else {
                    "absent"
                };

                println!("Global config: {} ({state})", global.path.tilde());

                for path in &global.user_d {
                    println!("Global config: {}", path.tilde());
                }

                for repo in &global.repos {
                    for path in repo.files() {
                        println!("Global config: {} ({repo})", path.tilde());
                    }
                }

                if global.provides_repos {
                    println!("Using repos from the global config");
                }
            }

            return Ok(ExitCode::SUCCESS);
        }
        Command::Changes(opts) => {
            self::changes::entry(&with_repos.cx, &changes_file)?;

            if opts.action.is_listing() {
                if opts.shared.save && with_repos.cx.can_save() {
                    tracing::warn!("Not saving changes since they are only being listed");
                }

                let mut o = std::io::stdout().lock();

                if opts.action.files {
                    self::changes::list_files(&mut o, &with_repos.cx)?;
                } else if opts.action.repos {
                    self::changes::list_repos(&mut o, &with_repos.cx)?;
                }

                return Ok(ExitCode::SUCCESS);
            }
        }
        Command::SelfUpdate(shared) => {
            self::self_update::entry(scope, &mut with_repos.cx, shared).await?;
            return Ok(ExitCode::SUCCESS);
        }
        Command::Update(..) => {
            return Err(update_removed());
        }
        Command::Login(opts) => {
            self::login::entry(fs, &mut with_repos.cx, &opts.action)?;
            return Ok(ExitCode::SUCCESS);
        }
        Command::Define(opts) => {
            self::define::entry(&mut with_repos, &opts.action)?;
        }
        Command::Deploy(opts) => {
            let mut action = opts.action.clone();
            action.common.verbose = opts.shared.verbose;
            self::deploy::entry(&mut with_repos, &action)?;
        }
        Command::Deps(opts) => {
            self::deps::entry(&mut with_repos, &opts.action).await?;
        }
        Command::Execution(opts) => {
            let exec = continuing_execution.as_mut().context(Message::Bug {
                what: "`kick execution` has nothing to continue",
            })?;
            self::execution::continue_execution(
                &mut with_repos,
                &execution_store,
                exec,
                opts.action.allow_dangerous(),
            )
            .await?;
        }
        Command::Install(opts) => {
            let mut action = opts.action.clone();
            action.common.verbose = opts.shared.verbose;
            self::install::entry(&mut with_repos, &action)?;
        }
        Command::Set(opts) => {
            read_only = true;
            self::set::entry(
                scope,
                &with_repos.cx,
                with_repos.sets,
                &opts.action,
                opts.shared.parallelism(),
            )?;
        }
        Command::Config(..) => {
            return Err(Error::new(Message::Bug {
                what: "`kick config` was not handled before loading configuration",
            }));
        }
        Command::Lint(..) => {
            return Err(Error::new(Message::Bug {
                what: "`kick lint` was not handled before loading configuration",
            }));
        }
        Command::Init(..) => {
            return Err(Error::new(Message::Bug {
                what: "`kick init` was not handled before loading configuration",
            }));
        }
        Command::Run(opts) => {
            let mut action = opts.action.clone();
            action.batch_opts.verbose = opts.shared.verbose;
            self::run::entry(&mut with_repos, &action, &execution_store, global_repos).await?;
        }
        Command::Msrv(opts) => {
            self::msrv::entry(&mut with_repos, &opts.action)?;
        }
        Command::Version(opts) => {
            read_only = opts.action.is_read_only();
            self::version::entry(&mut with_repos, &opts.action)?;
        }
        Command::Publish(opts) => {
            self::publish::entry(&mut with_repos, &opts.action).await?;
        }
        Command::Upgrade(opts) => {
            self::upgrade::entry(&mut with_repos, &opts.action)?;
        }
        Command::Msi(opts) => {
            self::msi::entry(&mut with_repos, &opts.action, opts.shared.verbose > 0)?;
        }
        Command::Msix(opts) => {
            self::msix::entry(&mut with_repos, &opts.action, opts.shared.verbose > 0)?;
        }
        Command::Rpm(opts) => {
            self::rpm::entry(&mut with_repos, &opts.action, opts.shared.verbose > 0)?;
        }
        Command::Deb(opts) => {
            self::deb::entry(&mut with_repos, &opts.action, opts.shared.verbose > 0)?;
        }
        Command::Zip(opts) => {
            self::compress::entry(
                &mut with_repos,
                self::compress::Kind::Zip,
                &opts.action,
                opts.shared.verbose > 0,
            )?;
        }
        Command::Gzip(opts) => {
            self::compress::entry(
                &mut with_repos,
                self::compress::Kind::Gzip,
                &opts.action,
                opts.shared.verbose > 0,
            )?;
        }
        Command::GithubAction(opts) => {
            let mut action = opts.action.clone();
            action.batch_opts.verbose = opts.shared.verbose;
            self::github_action::entry(&mut with_repos, &action, &execution_store, global_repos)
                .await?;
        }
        Command::Github(opts) => {
            self::gh::entry(&mut with_repos, &opts.action).await?;
        }
        Command::Sync(opts) => {
            self::sync::entry(
                &mut with_repos,
                &opts.action,
                &execution_store,
                global_repos,
            )
            .await?;
        }
    }

    let cx = with_repos.into_cx();

    let mut o = StandardStream::stdout(terminal::color_choice());

    if shared.save && read_only && cx.can_save() {
        tracing::warn!("Not saving changes since they are only being shown");
    }

    let save = shared.save && !read_only;

    let allow_dangerous = match &opts.action {
        Command::Publish(opts) => opts.action.allow_dangerous.as_deref(),
        Command::Changes(opts) => opts.action.allow_dangerous.as_deref(),
        _ => None,
    };

    let would_need = self::publish::confirm(&cx, save, allow_dangerous)?;
    let failed = crate::changes::apply_changes(scope, &mut o, &cx, save, shared.partial)?;

    if let Some(phrase) = would_need {
        tracing::info!("Publishing this for real needs `--allow-dangerous {phrase}`");
    }

    if read_only {
        // Shown changes are not recorded.
    } else if cx.can_save() {
        tracing::info!(
            "Writing to {}, use `kick changes` to review it later",
            changes_file.path.tilde()
        );
        changes_file.save(&cx.changes(), &cx.overlay.expected())?;
    } else {
        changes_file.clear()?;
    }

    let mut outcome = cx.outcome();

    if failed > 0 {
        tracing::error!("Failed to apply {failed} change(s)");
        outcome = ExitCode::FAILURE;
    }

    // NB: `kick check` fails with a distinct exit code when it leaves anything
    // to fix, errors take precedence.
    if let Some(problems) = check_problems
        && outcome == ExitCode::SUCCESS
        && self::check::leaves_work(&cx, problems)
    {
        outcome = ExitCode::from(self::check::FINDINGS);
    }

    if let Some(opts) = repo_opts {
        let remaining = remaining_repos(cx.repos());

        for name in opts.set_remaining.iter() {
            sets.save_temporary(name, remaining.clone(), "Remaining repo set");
        }
    }

    if from_group && !in_repo_path {
        sets.commit()?;
    }

    if let Err(error) = crate::execution::gc_all(&execution_store, state_base) {
        tracing::debug!(?error, "Failed to garbage collect old state");
    }

    Ok(outcome)
}

/// The repos which failed or were never reached.
fn remaining_repos<'a>(repos: impl IntoIterator<Item = &'a Repo>) -> RepoSet {
    let mut remaining = RepoSet::default();

    for repo in repos {
        if matches!(repo.state(), State::Error | State::Pending) {
            remaining.insert(repo);
        }
    }

    remaining
}

/// Load configuration, failing on errors unless `inspecting`, in which case
/// the files which were looked for, the errors and the warnings are recorded
/// in `report`.
fn load_config<'a>(
    fs: &Filesystem,
    paths: Paths<'a>,
    global: Option<&'a global::Global>,
    templating: &templates::Templating,
    defaults: &'a Table,
    inspecting: bool,
    verbose: bool,
    report: &mut self::inspect::Collected,
) -> Result<Config<'a>> {
    let loaded = crate::config::load_all_with(fs, paths, templating, defaults, global);

    if verbose {
        eprint!("{}", crate::config::describe_sources(&loaded.sources));
    }

    for notice in &loaded.notices {
        tracing::warn!("{notice}");
    }

    if !inspecting {
        return crate::config::finish_load(loaded).context(Message::LoadingKickConfig);
    }

    report.sources = loaded.sources;
    report.errors = loaded.errors;
    report.warnings = loaded.warnings;
    Ok(loaded.config)
}

/// Detect if the current directory is inside a git checkout nested in a
/// registered repo.
///
/// Returns the `(repo, worktree)` pair to redirect if it is a worktree of that
/// same repo, and errors if it is some other checkout and no repos were
/// selected explicitly. `--all` (or `--set`, which implies it) disables the
/// detection.
///
/// With `staged_only`, for commands which take no repo options and only act on
/// staged changes, a worktree is detected as if no repos were selected, but
/// any other nested checkout is left alone.
///
/// Without registered repos, the repo is the git checkout at the root itself
/// (a standalone repo with its `Kick.toml` at the checkout root). Then only a
/// worktree of it is redirected, with the root as the repo (an empty path),
/// and any other nested checkout is left alone as before.
fn nested_worktree(
    fs: &Filesystem,
    paths: Paths<'_>,
    repo_opts: Option<&RepoOptions>,
    staged_only: bool,
    repos: &[Repo],
    from_group: bool,
) -> Result<Option<(RelativePathBuf, RelativePathBuf)>> {
    let Some(current) = paths.current else {
        return Ok(None);
    };

    let explicit = match repo_opts {
        Some(opts) if opts.is_all() => return Ok(None),
        Some(opts) => !opts.repos.is_empty() || !opts.names.is_empty() || opts.has_set(),
        // Other nested checkouts are not an error, since there is nothing to
        // select.
        None if staged_only => true,
        None => return Ok(None),
    };

    if !from_group {
        if !repos
            .iter()
            .any(|r| r.path().normalize().as_str().is_empty())
        {
            return Ok(None);
        }

        let checkout = worktree::detect_root(fs, paths.root, current);
        return Ok(checkout.map(|checkout| (RelativePathBuf::new(), checkout)));
    }

    match worktree::detect(fs, paths.root, current, repos.iter().map(|r| r.path())) {
        Some(worktree::Nested::Worktree { repo, checkout }) => Ok(Some((repo, checkout))),
        Some(worktree::Nested::Other { repo, checkout }) if !explicit => {
            Err(Error::new(Message::NestedCheckout {
                root: canonical_root(fs, paths.root),
                checkout: canonical(fs, paths.root, &checkout),
                repo_dir: canonical(fs, paths.root, &repo),
                repo,
            }))
        }
        Some(worktree::Nested::Broken {
            repo,
            checkout,
            gitdir,
        }) if !explicit => Err(Error::new(Message::BrokenWorktree {
            root: canonical_root(fs, paths.root),
            checkout: canonical(fs, paths.root, &checkout),
            gitdir,
            repo_dir: canonical(fs, paths.root, &repo),
            repo,
        })),
        _ => Ok(None),
    }
}

/// The `(repo, worktree)` pair to redirect when continuing `exec`, which has to
/// be the one it was started with.
fn continued_worktree(
    fs: &Filesystem,
    root: &Path,
    exec: &Execution,
    repos: &[Repo],
    from_group: bool,
) -> Result<Option<(RelativePathBuf, RelativePathBuf)>> {
    let Some(ExecutionWorktree { repo, path }) = &exec.worktree else {
        return Ok(None);
    };

    let is_repo = |other: &RelativePath| other.normalize() == repo.normalize();

    // It might be gone for a good reason once the repo is done.
    if !exec.remaining_repos().iter().any(|repo| is_repo(repo)) {
        return Ok(None);
    }

    let is_same = if from_group {
        match worktree::detect(fs, root, path, repos.iter().map(|r| r.path())) {
            Some(worktree::Nested::Worktree {
                repo: found,
                checkout,
            }) => is_repo(&found) && checkout == *path,
            _ => false,
        }
    } else {
        is_repo(RelativePath::new(""))
            && worktree::detect_root(fs, root, path).is_some_and(|checkout| checkout == *path)
    };

    if !is_same {
        return Err(Error::new(Message::ExecutionWorktreeGone {
            id: exec.id.clone(),
            repo: display_repo_path(repo),
            worktree: canonical(fs, root, path),
        }));
    }

    Ok(Some((repo.clone(), path.clone())))
}

fn canonical_root(fs: &Filesystem, root: &Path) -> PathBuf {
    fs.canonicalize(root).unwrap_or_else(|_| root.to_owned())
}

fn canonical(fs: &Filesystem, root: &Path, path: &RelativePath) -> PathBuf {
    let dir = path.to_path(root);
    fs.canonicalize(&dir).unwrap_or(dir)
}

enum LoadedPaths<'a, 'path> {
    Owned(&'a Vec<RelativePathBuf>),
    Borrowed(&'a [&'path RelativePath]),
}

impl LoadedPaths<'_, '_> {
    fn for_each(&self, mut f: impl FnMut(&RelativePath)) {
        match self {
            Self::Owned(v) => {
                for p in *v {
                    f(p);
                }
            }
            Self::Borrowed(v) => {
                for p in *v {
                    f(p);
                }
            }
        }
    }
}

/// The named sets which are referred to but do not exist, each only once.
fn missing_sets<'a>(ops: &'a [SetOperations], sets: &repo_sets::RepoSets) -> BTreeSet<&'a str> {
    ops.iter()
        .flat_map(|s| s.sets.iter())
        .filter_map(|(_, s)| match s {
            Set::Named(name) if !sets.contains(name) => Some(name.as_str()),
            _ => None,
        })
        .collect()
}

/// Evaluate set expressions into the set of repo paths they select.
///
/// If `strict` is set, referring to a named set which does not exist is an
/// error instead of being warned about and treated as empty, which it is before
/// the first run saves a set such as `bad`. An unknown `@<group>` is always an
/// error.
fn evaluate_sets(
    fs: &Filesystem,
    ops: &[SetOperations],
    config: &Config<'_>,
    paths: Paths<'_>,
    repos: &[Repo],
    sets: &repo_sets::RepoSets,
    git_cache: &mut GitCache<'_, '_>,
    strict: bool,
) -> Result<HashSet<RelativePathBuf>> {
    let groups = config.groups();

    // NB: Checked up front since evaluating other sets might be slow.
    for (_, s) in ops.iter().flat_map(|s| s.sets.iter()) {
        if let Set::Group(group) = s
            && !groups.contains(group.as_str())
        {
            let list = |names: &mut dyn Iterator<Item = &str>| {
                names
                    .map(|name| format!("`@{name}`"))
                    .collect::<Vec<_>>()
                    .join(", ")
            };

            return Err(Error::new(Message::UnknownSet {
                group: group.clone(),
                builtin: list(&mut SpecialSet::ALL.into_iter().map(SpecialSet::name)),
                groups: list(&mut groups.iter().copied()),
            }));
        }
    }

    if !strict {
        for name in missing_sets(ops, sets) {
            tracing::warn!(
                "Set `{name}` does not exist and is treated as empty, list available sets with `kick set ls`"
            );
        }
    }

    let mut owned_work = Vec::new();
    let mut work = Vec::new();
    let mut set = HashSet::<RelativePathBuf>::new();

    for (op, s) in ops.iter().flat_map(|s| s.sets.iter()) {
        let work = match s {
            Set::Special(special) => LoadedPaths::Borrowed(match special {
                SpecialSet::All => {
                    work.clear();
                    work.extend(repos.iter().map(|repo| repo.path()));
                    &work
                }
                SpecialSet::Dirty => git_cache.dirty_set()?,
                SpecialSet::Cached => git_cache.cached_set()?,
                SpecialSet::Outdated => git_cache.outdated_set()?,
                SpecialSet::Unreleased => git_cache.unreleased_set()?,
            }),
            Set::Group(group) => {
                work.clear();
                work.extend(
                    repos
                        .iter()
                        .filter(|repo| config.in_group(fs, paths, repo, group))
                        .map(|repo| repo.path()),
                );
                LoadedPaths::Borrowed(&work)
            }
            Set::Named(id) => {
                owned_work.clear();

                match sets.load(id)? {
                    Some(s) => owned_work.extend(s.into_iter()),
                    None if strict => {
                        return Err(Error::new(Message::SetNotFound { name: id.clone() }));
                    }
                    None => {}
                }

                LoadedPaths::Owned(&owned_work)
            }
        };

        let op: fn(&mut HashSet<_>, &RelativePath) = match op {
            SetOp::Add => |set, id| {
                if !set.contains(id) {
                    set.insert(id.to_owned());
                }
            },
            SetOp::Sub => |set, id| {
                set.remove(id);
            },
            SetOp::Difference => {
                let mut other = HashSet::new();

                work.for_each(|id| {
                    other.insert(id.to_owned());
                });

                set = set
                    .symmetric_difference(&other)
                    .cloned()
                    .collect::<HashSet<_>>();
                continue;
            }
            SetOp::Intersection => {
                let mut added = HashSet::new();

                work.for_each(|id| {
                    added.insert(id.to_owned());
                });

                set.retain(|id| added.contains(id));
                continue;
            }
        };

        work.for_each(|id| {
            op(&mut set, id);
        });
    }

    Ok(set)
}

fn apply_repo_options(
    scope: &Scope,
    fs: &Filesystem,
    repo_opts: &RepoOptions,
    paths: Paths<'_>,
    current_dir: &Path,
    home: Option<&Path>,
    config: &Config<'_>,
    os: &Os,
    system: &system::System,
    repos: &[Repo],
    sets: &repo_sets::RepoSets,
    in_repo_path: bool,
    from_group: bool,
    parallelism: usize,
) -> Result<Vec<Option<Exclusion>>> {
    let has_set = repo_opts.has_set();

    // Refuse to guess when there is no explicit selection and we're running
    // from inside of a git checkout which is not one of the configured repos
    // (e.g. an unregistered worktree). Otherwise every configured repo would
    // silently be selected.
    if from_group
        && !repo_opts.is_all()
        && repo_opts.repos.is_empty()
        && repo_opts.names.is_empty()
        && !in_repo_path
        && let Some(current) = paths.current
        && let Some(checkout) = unregistered_git_checkout(fs, paths.root, current)
    {
        let dir = canonical(fs, paths.root, checkout);

        let url = system
            .git
            .first()
            .and_then(|git| git.get_url(scope, &dir, "origin").ok());

        return Err(Error::new(Message::UnregisteredCheckout {
            root: canonical_root(fs, paths.root),
            dir,
            checkout: checkout.to_owned(),
            url: url.map(|u| u.to_string()),
        }));
    }

    let mut filters = repo_opts
        .repos
        .iter()
        .map(|raw| PathFilter::new(fs, raw, current_dir, home, paths.root, repos))
        .collect::<Result<Vec<_>>>()?;

    // A `-p` filter which is neither a directory inside of a repo nor matches
    // any repo path, like `.` at the root, would silently select nothing.
    // Refuse to run in that case.
    check_path_filters(
        fs,
        paths.root,
        &repo_opts.repos,
        &filters,
        repos.iter().map(|repo| repo.path()),
    )?;

    if !repo_opts.names.is_empty() {
        let named = repos
            .iter()
            .filter_map(|repo| {
                Some((
                    config.selection_name(fs, paths.root, repo.path())?,
                    repo.path(),
                ))
            })
            .collect::<Vec<_>>();

        let selected = select_by_name(&repo_opts.names, &named)?;
        filters.extend(selected.into_iter().map(PathFilter::Repo));
    }

    let mut git_cache = GitCache::new(scope, repos, paths, system, repo_opts.fetch, parallelism);

    let set = if has_set {
        Some(evaluate_sets(
            fs,
            &repo_opts.set,
            config,
            paths,
            repos,
            sets,
            &mut git_cache,
            false,
        )?)
    } else {
        None
    };

    let in_current_path = if !repo_opts.is_all() && in_repo_path {
        paths.current
    } else {
        None
    };

    filter_repos(
        config,
        in_current_path,
        repo_opts,
        repos,
        &filters,
        set.as_ref(),
        os,
    )
}

/// Fail if any of the `-p`/`--path` `filters` (with their original spelling in
/// `raw`) matches none of the configured `repos`.
fn check_path_filters<'a>(
    fs: &Filesystem,
    root: &Path,
    raw: &[String],
    filters: &[PathFilter<'_>],
    repos: impl IntoIterator<Item = &'a RelativePath>,
) -> Result<()> {
    let repos = repos.into_iter().collect::<Vec<_>>();

    let unmatched = raw
        .iter()
        .zip(filters)
        .filter(|(_, filter)| !repos.iter().any(|repo| filter.is_match(repo)))
        .map(|(raw, _)| raw.clone())
        .collect::<Vec<_>>();

    if unmatched.is_empty() {
        return Ok(());
    }

    Err(Error::new(Message::UnmatchedPathFilters {
        root: canonical_root(fs, root),
        unmatched,
        repos: repos.into_iter().map(RelativePath::to_owned).collect(),
    }))
}

/// Find the nearest git checkout (a directory containing a `.git` directory or
/// file) at or above `current`, but strictly below `root`.
pub(crate) fn unregistered_git_checkout<'a>(
    fs: &Filesystem,
    root: &Path,
    current: &'a RelativePath,
) -> Option<&'a RelativePath> {
    let mut path = Some(current);

    while let Some(p) = path {
        if p.as_str().is_empty() {
            break;
        }

        if fs.exists(p.to_path(root).join(".git")) {
            return Some(p);
        }

        path = p.parent();
    }

    None
}

/// Why the repo selection excludes a repo.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Exclusion {
    /// The repo is not in the sets selected with `--set`.
    NotInSet,
    /// The current directory is inside of another repo.
    OutsideCurrent(RelativePathBuf),
    /// The repo matches none of the `-p`/`--path` filters or `-n`/`--repo-name` names.
    NoPathMatch,
    /// The repo does not support the current operating system, and
    /// `--supported-os` was passed.
    UnsupportedOs(Vec<String>),
    /// The repo was disabled before filtering.
    Disabled,
}

impl fmt::Display for Exclusion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Exclusion::NotInSet => write!(f, "not in the sets selected with `--set`"),
            Exclusion::OutsideCurrent(current) => write!(
                f,
                "the current directory `{current}` is in another repo, pass `--all` to include it"
            ),
            Exclusion::NoPathMatch => {
                write!(f, "not selected by any `-p`/`--path` or `-n`/`--repo-name`")
            }
            Exclusion::UnsupportedOs(os) => write!(
                f,
                "`--supported-os` was passed and it only supports {}",
                os.join(", ")
            ),
            Exclusion::Disabled => write!(f, "disabled"),
        }
    }
}

/// Perform more advanced filtering over modules.
///
/// Returns why each repo was excluded, in the same order as `repos`, or
/// `None` for repos which are selected.
fn filter_repos(
    config: &Config,
    in_current_path: Option<&RelativePath>,
    repo_opts: &RepoOptions,
    repos: &[model::Repo],
    filters: &[PathFilter<'_>],
    set: Option<&HashSet<RelativePathBuf>>,
    expected: &Os,
) -> Result<Vec<Option<Exclusion>>> {
    // Test if repo should be skipped.
    let should_disable = |repo: &Repo| -> Option<Exclusion> {
        if let Some(set) = set
            && !set.contains(repo.path())
        {
            return Some(Exclusion::NotInSet);
        }

        if filters.is_empty() {
            if set.is_none()
                && let Some(path) = in_current_path
                && !path.starts_with(repo.path())
            {
                return Some(Exclusion::OutsideCurrent(path.to_owned()));
            }

            return None;
        }

        if filters.iter().any(|filter| filter.is_match(repo.path())) {
            None
        } else {
            Some(Exclusion::NoPathMatch)
        }
    };

    let mut exclusions = Vec::with_capacity(repos.len());

    for repo in repos {
        let mut exclusion = if repo.is_disabled() {
            Some(Exclusion::Disabled)
        } else {
            should_disable(repo)
        };

        if exclusion.is_none() && repo_opts.supported_os {
            let os = config.os(repo);

            if !os.is_empty() && !os.contains(expected) {
                tracing::trace!("Operating systems {os:?} does not contain {expected:?}");
                exclusion = Some(Exclusion::UnsupportedOs(
                    os.iter().map(|os| os.to_string()).collect(),
                ));
            }
        }

        if exclusion.is_some() {
            repo.disable();
        }

        exclusions.push(exclusion);
    }

    Ok(exclusions)
}

/// Find root path to use.
fn find_from_current_dir(
    fs: &Filesystem,
    current_dir: &Path,
) -> Option<(PathBuf, RelativePathBuf)> {
    fn clone_or_current(path: &Path) -> PathBuf {
        if path.components().next().is_none() {
            PathBuf::from_iter([Component::CurDir])
        } else {
            path.to_owned()
        }
    }

    let mut parent = current_dir.to_owned();

    let mut path = PathBuf::new();
    let mut relative = Vec::<String>::new();

    let mut last_kick_toml = None;
    let mut first_git = None;

    loop {
        if first_git.is_none() {
            let git = parent.join(".git");

            if fs.exists(&git) {
                tracing::trace!("Found .git in {}", git.tilde());
                first_git = Some((clone_or_current(&path), relative.iter().rev().collect()));
            }
        }

        let kick_toml = parent.join(KICK_TOML);

        if fs.is_file(&kick_toml) {
            tracing::trace!("Found {KICK_TOML} in {}", kick_toml.tilde());
            last_kick_toml = Some((clone_or_current(&path), relative.iter().rev().collect()));
        }

        let Some(Component::Normal(normal)) = parent.components().next_back() else {
            break;
        };

        relative.push(normal.to_string_lossy().into_owned());

        path.push(Component::ParentDir);
        parent.pop();
    }

    if let Some((path, relative)) = last_kick_toml {
        return Some((path, relative));
    }

    first_git
}

/// Display a repo path, using `.` for the root itself.
fn display_repo_path(path: &RelativePath) -> String {
    let path = path.normalize();

    if path.as_str().is_empty() {
        String::from(".")
    } else {
        path.to_string()
    }
}

/// Resolve `-n`/`--repo-name` arguments to the paths of the repos they name, given
/// the selection name of each repo in `named`.
///
/// Every name must match exactly one repo. Otherwise the error lists the
/// names which match nothing and the candidate paths of those which match
/// more than one repo.
fn select_by_name<S>(names: &[String], named: &[(S, &RelativePath)]) -> Result<Vec<RelativePathBuf>>
where
    S: AsRef<str>,
{
    let mut selected = Vec::new();
    let mut unknown = Vec::new();
    let mut ambiguous = Vec::new();

    for name in names {
        let mut candidates = named
            .iter()
            .filter(|(n, _)| n.as_ref() == name)
            .map(|(_, path)| path.normalize())
            .collect::<Vec<_>>();

        candidates.sort();
        candidates.dedup();

        match candidates.len() {
            0 => unknown.push(name.clone()),
            1 => selected.extend(candidates),
            _ => {
                let candidates = candidates
                    .iter()
                    .map(|path| display_repo_path(path))
                    .collect::<Vec<_>>();

                ambiguous.push((name.clone(), candidates));
            }
        }
    }

    if unknown.is_empty() && ambiguous.is_empty() {
        return Ok(selected);
    }

    let mut known = named
        .iter()
        .map(|(n, _)| n.as_ref().to_owned())
        .collect::<Vec<_>>();
    known.sort();
    known.dedup();

    Err(Error::new(Message::InvalidRepoNames {
        unknown,
        ambiguous,
        known,
    }))
}

/// A `-p`/`--path` filter.
enum PathFilter<'a> {
    /// The argument names a directory inside of the repo at this path.
    Repo(RelativePathBuf),
    /// The argument is matched against repo paths relative to the root.
    Glob(Fragment<'a>),
}

impl<'a> PathFilter<'a> {
    /// Interpret a `-p`/`--path` argument.
    ///
    /// If it names an existing directory, relative to `current_dir`, absolute
    /// or starting with `~/`, it selects the repo containing that directory.
    /// Otherwise it is matched against the repo paths relative to `root`,
    /// which itself may be relative to `current_dir`. One which is the same as
    /// a repo path is never a pattern.
    fn new(
        fs: &Filesystem,
        raw: &'a str,
        current_dir: &Path,
        home: Option<&Path>,
        root: &Path,
        repos: &[Repo],
    ) -> Result<Self> {
        if let Some(dir) = resolve_dir(fs, raw, current_dir, home)
            && let Some(repo) = repo_containing(fs, &dir, &current_dir.join(root), repos)
        {
            return Ok(Self::Repo(repo.normalize()));
        }

        if let Some(repo) = repos.iter().find(|repo| repo.path() == raw) {
            return Ok(Self::Repo(repo.path().normalize()));
        }

        Ok(Self::Glob(Fragment::parse(raw)?))
    }

    /// Test if the filter matches the repo at `path`.
    fn is_match(&self, path: &RelativePath) -> bool {
        match self {
            Self::Repo(repo) => *repo == path.normalize(),
            Self::Glob(fragment) => fragment.is_match(path.as_str()),
        }
    }
}

/// Resolve a `-p`/`--path` argument to the canonical path of the directory it
/// names, if it names an existing directory.
fn resolve_dir(
    fs: &Filesystem,
    raw: &str,
    current_dir: &Path,
    home: Option<&Path>,
) -> Option<PathBuf> {
    if raw.is_empty() {
        return None;
    }

    let path = match home {
        Some(home) => global::resolve(home, current_dir, raw),
        None => current_dir.join(raw),
    };

    let path = fs.canonicalize(path).ok()?;
    fs.is_dir(&path).then_some(path)
}

/// Find the innermost of `repos` whose directory contains the canonical `dir`.
fn repo_containing<'r>(
    fs: &Filesystem,
    dir: &Path,
    root: &Path,
    repos: &'r [Repo],
) -> Option<&'r RelativePath> {
    repos
        .iter()
        .filter_map(|repo| {
            let repo_dir = fs.canonicalize(repo.path().to_path(root)).ok()?;
            dir.starts_with(&repo_dir)
                .then(|| (repo_dir.components().count(), repo.path()))
        })
        .max_by_key(|(depth, _)| *depth)
        .map(|(_, path)| path)
}

/// Test if a command run from inside of the project at `root` should act on
/// the repos declared or discovered in the `global` configuration instead.
///
/// This is the case if the global configuration has any such repos and either
/// `--all` or `--set` is passed, or a `-p`/`--path` argument names a directory
/// outside of the project which is inside of one of the global repos.
fn selects_global_repos(
    scope: &Scope,
    fs: &Filesystem,
    current_dir: &Path,
    root: &Path,
    repo_opts: Option<&RepoOptions>,
    global: &global::Global,
) -> bool {
    let Some(opts) = repo_opts else {
        return false;
    };

    if !global.declares_repos() {
        return false;
    }

    if opts.is_all() {
        return true;
    }

    let Ok(root) = fs.canonicalize(current_dir.join(root)) else {
        return false;
    };

    let global = global::Global {
        provides_repos: true,
        ..global.clone()
    };

    let repo_dirs = global
        .repo_dirs()
        .into_iter()
        .filter_map(|dir| fs.canonicalize(dir).ok())
        .collect::<Vec<_>>();

    let by_path = opts.repos.iter().any(|raw| {
        resolve_dir(fs, raw, current_dir, Some(&global.home)).is_some_and(|dir| {
            !dir.starts_with(&root) && repo_dirs.iter().any(|repo| dir.starts_with(repo))
        })
    });

    by_path || names_select_global_repos(scope, fs, &opts.names, &root, &global)
}

/// Test if a `-n`/`--repo-name` argument matches no repo in the project at `root`
/// but does match one of the repos declared in the `global` configuration.
fn names_select_global_repos(
    scope: &Scope,
    fs: &Filesystem,
    names: &[String],
    root: &Path,
    global: &global::Global,
) -> bool {
    if names.is_empty() {
        return false;
    }

    let Ok(templating) = templates::Templating::new() else {
        return false;
    };

    let defaults = crate::config::defaults();

    let project = global::Global {
        provides_repos: false,
        ..global.clone()
    };

    let in_project = repo_names(scope, fs, root, &project, &templating, &defaults);

    let unmatched = names
        .iter()
        .filter(|name| !in_project.iter().any(|n| n == *name))
        .collect::<Vec<_>>();

    if unmatched.is_empty() {
        return false;
    }

    let in_global = repo_names(scope, fs, &global.home, global, &templating, &defaults);
    unmatched
        .iter()
        .any(|name| in_global.iter().any(|n| n == *name))
}

/// The selection names of the repos kick would act on at `root`.
///
/// Errors loading the configuration are ignored here, they are reported when
/// the configuration is loaded for real.
fn repo_names(
    scope: &Scope,
    fs: &Filesystem,
    root: &Path,
    global: &global::Global,
    templating: &templates::Templating,
    defaults: &Table,
) -> Vec<String> {
    let paths = Paths {
        root,
        current: None,
        config: None,
        cache: None,
        redirect: None,
        home: None,
    };

    let loaded = crate::config::load_all_with(fs, paths, templating, defaults, Some(global));

    let Ok((repos, _)) = collect_repos(scope, fs, &loaded.config, root, None) else {
        return Vec::new();
    };

    let mut paths = repos
        .iter()
        .map(|repo| repo.path().to_owned())
        .collect::<Vec<_>>();

    // Without configured repos the root itself is the repo.
    if paths.is_empty() && !global.provides_repos {
        paths.push(RelativePathBuf::new());
    }

    paths
        .iter()
        .filter_map(|path| Some(loaded.config.selection_name(fs, root, path)?.into_owned()))
        .collect()
}

/// Find the root to use from the current directory, returning the root, the
/// current directory relative to it, and whether the repos come from the
/// `global` configuration.
///
/// Inside a project (a `Kick.toml` or a git checkout is found upward) that is
/// the project. Outside of one, if the global configuration declares repos,
/// the root is the home directory and the global repos are used. Otherwise
/// the current directory is the root.
fn find_root(
    fs: &Filesystem,
    current_dir: &Path,
    home: Option<&Path>,
    global: Option<&global::Global>,
) -> (PathBuf, Option<RelativePathBuf>, bool) {
    if let Some((root, current_path)) = find_from_current_dir(fs, current_dir) {
        return (root, Some(current_path), false);
    }

    if let (Some(home), Some(global)) = (home, global)
        && global.declares_repos()
    {
        tracing::trace!(
            "Using repos from global configuration {}",
            global.path.tilde()
        );
        return (home.to_owned(), None, true);
    }

    (current_dir.to_owned(), Some(RelativePathBuf::new()), false)
}

/// Set the url of each selected repo which was discovered without one from its
/// `origin` remote, if it has one.
fn load_discovered_urls(
    scope: &Scope,
    fs: &Filesystem,
    repos: &mut [Repo],
    root: &Path,
    git: Option<&system::Git>,
) {
    let Some(git) = git else {
        return;
    };

    for repo in repos {
        if repo.is_disabled()
            || repo.url().is_some()
            || !repo
                .source_list()
                .any(|s| matches!(s, RepoSource::Discovered(..)))
        {
            continue;
        }

        let dir = repo.path().to_path(root);

        // NB: git would otherwise use a checkout which the directory is in.
        if !fs.exists(dir.join(".git")) {
            continue;
        }

        match git.remote_url(scope, &dir, "origin") {
            Ok(Some(url)) => *repo = repo.with_url(url),
            Ok(None) => {}
            Err(error) => {
                tracing::warn!("{}: ignoring its `origin` remote: {error:#}", dir.tilde());
            }
        }
    }
}

/// Collect the repos kick acts on.
///
/// Repos are only ever those declared in configuration with `[repo."<path>"]`
/// or discovered through the global configuration. Without any, the project
/// root itself is the repo. The returned flag is `true` if the repos came from
/// configuration.
///
/// A discovered repo might not have a url, see [`load_discovered_urls`].
pub(crate) fn collect_repos(
    scope: &Scope,
    fs: &Filesystem,
    config: &Config<'_>,
    root: &Path,
    git: Option<&system::Git>,
) -> Result<(Vec<Repo>, bool)> {
    let mut repos = Vec::new();

    for (path, config) in config.repos.iter() {
        let url = config.urls.iter().next();

        let global = config
            .sources
            .iter()
            .find(|s| matches!(s, RepoSource::Global(..)));

        let discovered = config
            .sources
            .iter()
            .find(|s| matches!(s, RepoSource::Discovered(..)));

        let source = match (url, discovered) {
            (Some(..), _) => global
                .or(discovered)
                .cloned()
                .unwrap_or_else(|| RepoSource::Config(path.clone())),
            (None, Some(discovered)) => discovered.clone(),
            (None, None) => continue,
        };

        repos.push(Repo::new([source], path.to_owned(), url.cloned()));
    }

    tracing::trace!(
        modules = repos
            .iter()
            .map(|m| m.path().to_string())
            .collect::<Vec<_>>()
            .join(", "),
        "loaded modules"
    );

    if !repos.is_empty() {
        return Ok((repos, true));
    }

    if let Some((path, url)) = load_from_git(scope, fs, root, git)? {
        repos.push(Repo::new(BTreeSet::from([RepoSource::Git]), path, url));
    }

    Ok((repos, false))
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::Path;

    use relative_path::RelativePath;
    use terrarium::{Filesystem, Memory};

    use super::{
        PathFilter, RepoOptions, check_path_filters, collect_repos, command, continued_worktree,
        nested_worktree, parse_args, remaining_repos, selects_global_repos,
        unregistered_git_checkout,
    };
    use crate::config;
    use crate::ctxt::{Paths, Redirect};
    use crate::execution::{Execution, ExecutionItem, ExecutionSpec, ItemStatus, SyncSpec};
    use crate::glob::{Fragment, Glob};
    use crate::model::{Repo, RepoSource};
    use crate::system::Git;
    use crate::templates::Templating;
    use crate::testing::{memory, real};
    use crate::worktree::tests::{git, init};

    #[test]
    fn help_and_usage_errors_are_colored_by_their_stream() {
        let parse = |args: &[&str], stdout_colored, stderr_colored| {
            let (colored, error) =
                parse_args(args.iter().copied(), stdout_colored, stderr_colored).err()?;
            Some((error.use_stderr(), colored))
        };

        for colored in [false, true] {
            let other = !colored;

            for args in [&["kick", "--help"][..], &["kick", "check", "--help"]] {
                assert_eq!(parse(args, colored, other), Some((false, colored)));
            }

            for args in [&["kick", "--nope"][..], &["kick", "check", "--nope"]] {
                assert_eq!(parse(args, other, colored), Some((true, colored)));
            }
        }

        assert_eq!(command(true).get_color(), clap::ColorChoice::Always);
        assert_eq!(command(false).get_color(), clap::ColorChoice::Never);
    }

    #[test]
    fn no_tui_and_set_show_global_preference() {
        use clap::Parser;

        let show = super::Opts::try_parse_from(["kick", "set", "show", "@outdated"]).unwrap();
        assert!(show.action.prefers_global_repos());
        assert!(!show.action.shared().no_tui);

        let show_no_tui =
            super::Opts::try_parse_from(["kick", "set", "show", "--no-tui", "@outdated"]).unwrap();
        assert!(show_no_tui.action.prefers_global_repos());
        assert!(show_no_tui.action.shared().no_tui);

        let run_no_tui =
            super::Opts::try_parse_from(["kick", "run", "--no-tui", "--set", "@outdated", "true"])
                .unwrap();
        assert!(!run_no_tui.action.prefers_global_repos());
        assert!(run_no_tui.action.shared().no_tui);
    }

    #[test]
    fn self_update_parses() {
        use clap::Parser;

        let opts = super::Opts::try_parse_from(["kick", "self-update"]).unwrap();
        assert!(matches!(opts.action, super::Command::SelfUpdate(..)));
    }

    #[tokio::test]
    async fn update_points_at_replacements() {
        use clap::Parser;

        for args in [
            &["kick", "update"][..],
            &["kick", "update", "--save", "serde"],
            &["kick", "update", "--help"],
        ] {
            let opts = super::Opts::try_parse_from(args).unwrap();
            let recorder = fanfare::testing::Recorder::new();
            let err = super::entry(
                &recorder,
                &Memory::new().into(),
                opts,
                fanfare::Interrupt::new(),
            )
            .await
            .unwrap_err();
            assert!(err.to_string().contains("`kick update` has been removed"));
            let hints = err.hints().join("\n");
            assert!(hints.contains("`kick self-update`"), "{args:?}: {hints}");
            assert!(hints.contains("`kick upgrade`"), "{args:?}: {hints}");
        }
    }

    #[test]
    fn update_is_hidden_from_help() {
        use clap::CommandFactory;

        let command = super::Opts::command();

        for subcommand in command.get_subcommands() {
            assert_eq!(subcommand.is_hide_set(), subcommand.get_name() == "update");
        }

        assert!(command.find_subcommand("self-update").is_some());
    }

    #[test]
    fn remaining_repos_are_failed_or_unvisited() {
        let repo = |path: &str| Repo::new([RepoSource::Git], path.into(), None);

        let repos = [
            repo("succeeded"),
            repo("failed"),
            repo("unvisited"),
            repo("disabled"),
        ];

        repos[0].set_success();
        repos[1].set_error();
        repos[3].disable();

        let remaining = remaining_repos(&repos);
        assert_eq!(
            remaining.iter().collect::<Vec<_>>(),
            ["failed", "unvisited"]
        );
    }

    #[test]
    fn finds_missing_sets() {
        use super::{SetOperations, missing_sets};
        use crate::repo_sets::{RepoSet, RepoSets};

        let mut sets = RepoSets::new(&Memory::new().into(), "/persistent", "/temporary").unwrap();
        sets.create_persistent("core", &[], false).unwrap();
        sets.save_temporary("good", RepoSet::default(), "test");
        sets.commit().unwrap();

        for (expr, expected) in [
            ("core + good - @dirty", &[][..]),
            ("bad", &["bad"]),
            ("@all - my-set + my & core", &["my", "set"]),
        ] {
            let ops = [expr.parse::<SetOperations>().unwrap()];
            let missing = missing_sets(&ops, &sets).into_iter().collect::<Vec<_>>();
            assert_eq!(missing, expected, "{expr}");
        }
    }

    #[test]
    fn set_remaining_takes_names_for_expressions() {
        use clap::Parser;

        #[derive(Parser)]
        struct Opts {
            #[command(flatten)]
            repo: super::RepoOptions,
        }

        let opts = Opts::try_parse_from(["kick", "--set-remaining", "my_set"]).unwrap();
        assert_eq!(opts.repo.set_remaining, ["my_set"]);

        let error = Opts::try_parse_from(["kick", "--set-remaining", "my-set"]);
        assert!(error.is_err_and(|e| e.to_string().contains("my-set")));
    }

    #[test]
    fn evaluate_sets_selects_expressions() {
        use std::collections::BTreeSet;

        use relative_path::RelativePathBuf;

        use super::{SetOperations, evaluate_sets};
        use crate::{git_cache, repo_sets, system};

        let (fs, dir) = memory();
        let mut sets =
            repo_sets::RepoSets::new(&Memory::new().into(), "/persistent", "/temporary").unwrap();

        let url = url::Url::parse("https://example.com/repo").unwrap();
        let repos = ["repos/a", "repos/b", "repos/c"]
            .iter()
            .map(|p| Repo::new(BTreeSet::from([RepoSource::Git]), (*p).into(), url.clone()))
            .collect::<Vec<_>>();

        let paths = Paths {
            root: &dir,
            current: None,
            config: None,
            cache: None,
            redirect: None,
            home: None,
        };
        let system = system::System::default();
        let scope = fanfare::testing::Recorder::new();
        let mut cache = git_cache::GitCache::new(&scope, &repos, paths, &system, false, 1);

        sets.create_persistent(
            "core",
            &[
                RelativePathBuf::from("repos/a"),
                RelativePathBuf::from("repos/b"),
            ],
            false,
        )
        .unwrap();

        fs.write(
            dir.join("Kick.toml"),
            r#"
[repo."repos/a"]
groups = ["web"]

[repo."repos/b"]
groups = ["web", "tools"]

[repo."repos/c"]
groups = ["tools"]
"#,
        )
        .unwrap();

        let templating = Templating::new().unwrap();
        let defaults = config::defaults();
        let config = config::load(&fs, paths, &templating, &defaults).unwrap();

        let mut eval = |expr: &str, strict: bool| {
            let ops = [expr.parse::<SetOperations>().unwrap()];
            assert_eq!(ops[0].to_string(), expr);

            evaluate_sets(&fs, &ops, &config, paths, &repos, &sets, &mut cache, strict).map(|set| {
                let mut v = set.into_iter().map(|p| p.to_string()).collect::<Vec<_>>();
                v.sort();
                v
            })
        };

        assert_eq!(eval("core", true).unwrap(), ["repos/a", "repos/b"]);
        assert_eq!(eval("@all - core", true).unwrap(), ["repos/c"]);
        assert_eq!(eval("@all & core", true).unwrap(), ["repos/a", "repos/b"]);
        assert_eq!(eval("core ^ @all", true).unwrap(), ["repos/c"]);
        assert!(eval("missing", true).is_err());
        assert!(eval("@all - missing", true).is_err());
        assert!(eval("missing", false).unwrap().is_empty());

        assert_eq!(eval("@web", true).unwrap(), ["repos/a", "repos/b"]);
        assert_eq!(eval("@all - @web", true).unwrap(), ["repos/c"]);
        assert_eq!(eval("@web & @tools", true).unwrap(), ["repos/b"]);
        assert_eq!(eval("@web ^ @tools", true).unwrap(), ["repos/a", "repos/c"]);
        assert_eq!(
            eval("core + @tools", true).unwrap(),
            ["repos/a", "repos/b", "repos/c"]
        );
        assert!(eval("@rust", true).unwrap().is_empty());

        for strict in [true, false] {
            // NB: Evaluating `@dirty` would fail since there is no git command.
            let error = eval("@dirty + @missing", strict).unwrap_err();
            assert_eq!(
                error.to_string(),
                "Unknown set `@missing`, expected a built-in set (`@all`, `@dirty`, \
                 `@outdated`, `@cached`, `@unreleased`) or a group (`@rust`, `@tools`, `@web`)"
            );
        }
    }

    #[test]
    fn rust_group() {
        let (fs, dir) = memory();
        let root = dir.as_path();

        let write = |path: &str, contents: &str| {
            let path = root.join(path);
            fs.create_dir_all(path.parent().unwrap()).unwrap();
            fs.write(path, contents).unwrap();
        };

        write(
            "Kick.toml",
            r#"
[repo."nested"]
cargo_toml = "crates/nested/Cargo.toml"

[repo."moved"]
cargo_toml = "missing/Cargo.toml"

[repo."off"]
auto_groups = false

[repo."explicit"]
auto_groups = false
groups = ["rust"]
"#,
        );

        for path in ["plain", "nested/crates/nested", "moved", "off", "worktree"] {
            write(&format!("{path}/Cargo.toml"), "");
        }

        let paths = Paths {
            root,
            current: None,
            config: None,
            cache: None,
            redirect: None,
            home: None,
        };

        let templating = Templating::new().unwrap();
        let defaults = config::defaults();

        let repos = test_repos(&["plain", "nested", "moved", "none", "off", "explicit"]);

        let select = |paths: Paths<'_>| {
            let config = config::load(&fs, paths, &templating, &defaults).unwrap();

            repos
                .iter()
                .filter(|repo| config.in_group(&fs, paths, repo, "rust"))
                .map(|repo| repo.path().to_string())
                .collect::<Vec<_>>()
        };

        assert_eq!(select(paths), ["plain", "nested", "explicit"]);

        let redirected = Paths {
            redirect: Some(Redirect {
                repo: RelativePath::new("none"),
                worktree: RelativePath::new("worktree"),
            }),
            ..paths
        };

        assert_eq!(select(redirected), ["plain", "nested", "none", "explicit"]);

        let config = fs.read_to_string(root.join("Kick.toml")).unwrap();
        write("Kick.toml", &format!("auto_groups = false\n{config}"));
        assert_eq!(select(paths), ["explicit"]);

        // A repo can turn it back on.
        write(
            "Kick.toml",
            &format!("auto_groups = false\n{config}\n[repo.\"plain\"]\nauto_groups = true\n"),
        );
        assert_eq!(select(paths), ["plain", "explicit"]);
    }

    /// Load the configuration the way `entry` does when running from
    /// `current`, returning the worktree redirect, if any, and the deploy
    /// user of each repo.
    fn load_from(
        fs: &Filesystem,
        root: &Path,
        current: &str,
    ) -> (Option<String>, Vec<(String, Option<String>)>) {
        let templating = Templating::new().unwrap();
        let defaults = crate::config::defaults();

        // Paths relative to `current` are resolved from the working
        // directory, so only use it to detect the worktree and resolve
        // everything else from the root.
        let paths = Paths {
            root,
            current: None,
            config: None,
            cache: None,
            redirect: None,
            home: None,
        };

        let config = config::load(fs, paths, &templating, &defaults).unwrap();
        let url = url::Url::parse("https://example.com/repo").unwrap();

        let mut repos = config
            .repos
            .keys()
            .map(|path| {
                Repo::new(
                    [RepoSource::Config(path.clone())],
                    path.clone(),
                    url.clone(),
                )
            })
            .collect::<Vec<_>>();

        let from_group = !repos.is_empty();

        if !from_group {
            repos.push(Repo::new([RepoSource::Git], ".".into(), url));
        }

        let opts = RepoOptions::default();
        let detect = Paths {
            current: Some(RelativePath::new(current)),
            ..paths
        };

        let worktree = nested_worktree(fs, detect, Some(&opts), false, &repos, from_group).unwrap();

        let (redirect, config) = match &worktree {
            Some((repo, checkout)) => {
                let paths = Paths {
                    redirect: Some(Redirect {
                        repo,
                        worktree: checkout,
                    }),
                    ..paths
                };

                let config = config::load(fs, paths, &templating, &defaults).unwrap();
                (Some(format!("{repo} -> {checkout}")), config)
            }
            None => (None, config),
        };

        let users = repos
            .iter()
            .map(|repo| (repo.path().to_string(), config.deploy(repo).user))
            .collect();

        (redirect, users)
    }

    fn users(users: &[(&str, &str)]) -> Vec<(String, Option<String>)> {
        users
            .iter()
            .map(|(repo, user)| ((*repo).to_owned(), Some((*user).to_owned())))
            .collect()
    }

    /// A git submodule is not a repo: without any `[repo]` sections the
    /// project root is the only repo, and deploy file sources resolve against
    /// it.
    #[test]
    fn gitmodules_are_not_repos() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();

        init(root);
        git(
            root,
            &["remote", "add", "origin", "https://example.com/project"],
        );
        init(&root.join("3rdparty/heroicons"));
        fs::write(
            root.join(".gitmodules"),
            "[submodule \"3rdparty/heroicons\"]\n\
             \tpath = 3rdparty/heroicons\n\
             \turl = https://github.com/tailwindlabs/heroicons\n",
        )
        .unwrap();
        fs::create_dir_all(root.join("systemd/remote")).unwrap();
        fs::write(root.join("systemd/remote/sysusers.conf"), "u app - -\n").unwrap();
        fs::write(
            root.join("Kick.toml"),
            "[[deploy.profiles.remote.files]]\n\
             source = \"systemd/remote/sysusers.conf\"\n\
             dest = \"/usr/lib/sysusers.d/\"\n",
        )
        .unwrap();

        let templating = Templating::new().unwrap();
        let defaults = crate::config::defaults();

        let paths = Paths {
            root,
            current: None,
            config: None,
            cache: None,
            redirect: None,
            home: None,
        };

        let config = config::load(&real(), paths, &templating, &defaults).unwrap();
        let git = Git::new("git".into());
        let (repos, from_group) = collect_repos(
            &fanfare::testing::Recorder::new(),
            &real(),
            &config,
            root,
            Some(&git),
        )
        .unwrap();

        assert!(!from_group);

        let found = repos
            .iter()
            .map(|repo| (repo.path().as_str(), repo.url().unwrap().as_str()))
            .collect::<Vec<_>>();
        assert_eq!(found, [(".", "https://example.com/project")]);

        let repo = &repos[0];
        let deploy = config.deploy(repo).with_profile("remote").unwrap();
        let repo_root = repo.path().to_path(root);

        let mut matched = Vec::new();

        for file in &deploy.files {
            for source in Glob::new(&real(), &repo_root, &file.source)
                .unwrap()
                .matcher()
            {
                let path = repo_root.join(source.unwrap().as_str());
                assert!(path.is_file(), "{}", path.display());
                matched.push(path);
            }
        }

        assert_eq!(matched, [root.join("systemd/remote/sysusers.conf")]);
    }

    #[test]
    fn standalone_repo_worktree_config() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();

        init(root);
        fs::write(root.join("Kick.toml"), "[deploy]\nuser = \"main\"\n").unwrap();
        git(root, &["add", "Kick.toml"]);
        git(root, &["commit", "-q", "-m", "kick"]);
        git(root, &["worktree", "add", "-q", ".claude/worktrees/wt"]);
        fs::create_dir_all(root.join(".claude/worktrees/wt/src")).unwrap();
        fs::write(
            root.join(".claude/worktrees/wt/Kick.toml"),
            "[deploy]\nuser = \"worktree\"\n",
        )
        .unwrap();
        // A nested clone which is not a worktree.
        init(&root.join("vendor/clone"));

        let worktree = Some(String::from(" -> .claude/worktrees/wt"));

        assert_eq!(
            load_from(&real(), root, ".claude/worktrees/wt"),
            (worktree.clone(), users(&[(".", "worktree")]))
        );
        assert_eq!(
            load_from(&real(), root, ".claude/worktrees/wt/src"),
            (worktree, users(&[(".", "worktree")]))
        );
        assert_eq!(
            load_from(&real(), root, ""),
            (None, users(&[(".", "main")]))
        );
        assert_eq!(
            load_from(&real(), root, "vendor/clone"),
            (None, users(&[(".", "main")]))
        );

        // Running from the worktree as root, as with `--root .`.
        let worktree = root.join(".claude/worktrees/wt");
        assert_eq!(
            load_from(&real(), &worktree, ""),
            (None, users(&[(".", "worktree")]))
        );
    }

    #[test]
    fn registered_repo_worktree_config() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let track = root.join("repos/track");

        fs::write(
            root.join("Kick.toml"),
            "[repo.\"repos/track\"]\nurl = \"https://example.com/track\"\n\
             [repo.\"repos/other\"]\nurl = \"https://example.com/other\"\n",
        )
        .unwrap();

        init(&track);
        init(&root.join("repos/other"));
        fs::write(track.join("Kick.toml"), "[deploy]\nuser = \"main\"\n").unwrap();
        fs::write(
            root.join("repos/other/Kick.toml"),
            "[deploy]\nuser = \"other\"\n",
        )
        .unwrap();
        git(&track, &["add", "Kick.toml"]);
        git(&track, &["commit", "-q", "-m", "kick"]);
        git(&track, &["worktree", "add", "-q", ".claude/worktrees/wt"]);
        fs::write(
            track.join(".claude/worktrees/wt/Kick.toml"),
            "[deploy]\nuser = \"worktree\"\n",
        )
        .unwrap();

        assert_eq!(
            load_from(&real(), root, "repos/track/.claude/worktrees/wt"),
            (
                Some(String::from(
                    "repos/track -> repos/track/.claude/worktrees/wt"
                )),
                users(&[("repos/other", "other"), ("repos/track", "worktree")])
            )
        );
        assert_eq!(
            load_from(&real(), root, "repos/track"),
            (
                None,
                users(&[("repos/other", "other"), ("repos/track", "main")])
            )
        );
    }

    fn path_filters_error(filters: &[&str], repos: &[&str]) -> Option<String> {
        let raw = filters.iter().map(|f| f.to_string()).collect::<Vec<_>>();
        let fragments = raw
            .iter()
            .map(|f| PathFilter::Glob(Fragment::parse(f).unwrap()))
            .collect::<Vec<_>>();

        let result = check_path_filters(
            &Memory::new().into(),
            Path::new("/nonexistent-kick-root"),
            &raw,
            &fragments,
            repos.iter().map(|r| RelativePath::new(*r)),
        );

        result.err().map(|error| error.report())
    }

    #[test]
    fn path_filters_all_matching() {
        let repos = ["repos/foo", "repos/bar", "other/baz"];
        assert_eq!(path_filters_error(&[], &repos), None);
        assert_eq!(path_filters_error(&["repos/foo"], &repos), None);
        assert_eq!(path_filters_error(&["repos/*", "*baz"], &repos), None);
    }

    #[test]
    fn path_filters_single_unmatched() {
        let repos = ["repos/foo", "repos/bar", "other/baz"];

        assert_eq!(
            path_filters_error(&["."], &repos).as_deref(),
            Some(
                "Error: The `-p`/`--path` filter `.` does not match any repo configured in `/nonexistent-kick-root/Kick.toml`\n\
                 \n\
                 Hint: `-p` takes a directory inside of a repo, or a repo path relative to `/nonexistent-kick-root` which supports the wildcards `*`, `?` and `[..]`, such as `repos/foo` or `repos/bar`\n\
                 Hint: use `--all` to run over every repo, or `--set` to select repos by set\n"
            )
        );
    }

    #[test]
    fn path_filters_partially_unmatched() {
        let repos = ["repos/foo"];

        let error = path_filters_error(&["repos/foo", ".", "nope*"], &repos)
            .expect("unmatched filters should fail");

        assert!(
            error.contains(
                "The `-p`/`--path` filters `.`, `nope*` do not match any repo configured in"
            ),
            "{error}"
        );
        assert!(error.contains("such as `repos/foo`\n"), "{error}");
    }

    #[test]
    fn path_filters_without_repos() {
        let error = path_filters_error(&["foo"], &[]).expect("no repos should fail");
        assert!(error.contains("which configures no repos\n"), "{error}");
        assert!(!error.contains("such as"), "{error}");
    }

    #[test]
    fn detects_unregistered_git_checkouts() {
        let (fs, dir) = memory();
        let root = dir.as_path();

        // A worktree has a `.git` file, a regular clone a `.git` directory.
        fs.create_dir_all(root.join("worktree/src/nested")).unwrap();
        fs.write(root.join("worktree/.git"), "gitdir: /elsewhere\n")
            .unwrap();
        fs.create_dir_all(root.join("clone/.git")).unwrap();
        fs.create_dir_all(root.join("plain/sub")).unwrap();
        // A `.git` in root itself must not count.
        fs.create_dir_all(root.join(".git")).unwrap();

        let check = |p: &str| {
            unregistered_git_checkout(&fs, root, RelativePath::new(p))
                .map(|p| p.as_str().to_owned())
        };

        assert_eq!(check("worktree").as_deref(), Some("worktree"));
        assert_eq!(check("worktree/src/nested").as_deref(), Some("worktree"));
        assert_eq!(check("clone").as_deref(), Some("clone"));
        assert_eq!(check("plain/sub"), None);
        assert_eq!(check("plain"), None);
        assert_eq!(check(""), None);
    }

    /// Write the global configuration and return a [`Global`] for it.
    fn global_config(
        fs: &Filesystem,
        dir: &Path,
        contents: &str,
        provides_repos: bool,
    ) -> crate::global::Global {
        let path = dir.join("config/kick/Kick.toml");
        fs.create_dir_all(path.parent().unwrap()).unwrap();
        fs.write(&path, contents).unwrap();

        crate::global::Global::new(fs, &path, &dir.join("home"), provides_repos)
    }

    #[test]
    fn outside_project_uses_global_repos() {
        let (fs, dir) = memory();
        let home = dir.join("home");
        let outside = dir.join("outside");
        let project = dir.join("project");
        fs.create_dir_all(&home).unwrap();
        fs.create_dir_all(&outside).unwrap();
        fs.create_dir_all(project.join("sub")).unwrap();
        fs.write(project.join("Kick.toml"), "").unwrap();

        let global = global_config(
            &fs,
            &dir,
            "[repo.\"~/a\"]\nurl = \"https://example.com/a\"\n",
            true,
        );

        let (root, current, global_repos) =
            super::find_root(&fs, &outside, Some(&home), Some(&global));
        assert_eq!(root, home);
        assert_eq!(current, None);
        assert!(global_repos);

        // Inside a project the global repos are not used.
        let (_, current, global_repos) =
            super::find_root(&fs, &project.join("sub"), Some(&home), Some(&global));
        assert_eq!(current.as_deref().map(|c| c.as_str()), Some("sub"));
        assert!(!global_repos);

        // Without global repos, the current directory is the root as before.
        let empty = global_config(&fs, &dir, "license = \"MIT\"\n", true);
        let (root, current, global_repos) =
            super::find_root(&fs, &outside, Some(&home), Some(&empty));
        assert_eq!(root, outside);
        assert_eq!(current.as_deref().map(|c| c.as_str()), Some(""));
        assert!(!global_repos);

        // A repo without a url is not a repo.
        let no_url = global_config(&fs, &dir, "[repo.\"~/a\"]\nbranch = \"main\"\n", true);
        let (_, _, global_repos) = super::find_root(&fs, &outside, Some(&home), Some(&no_url));
        assert!(!global_repos);
    }

    #[test]
    fn global_repos_resolve_against_home() {
        let (fs, dir) = memory();
        let home = dir.join("home");
        let elsewhere = dir.join("elsewhere/c");

        fs.create_dir_all(home.join("a")).unwrap();
        fs.create_dir_all(home.join("templates")).unwrap();
        fs.create_dir_all(&elsewhere).unwrap();
        fs.write(home.join("a/Kick.toml"), "license = \"own\"\n")
            .unwrap();
        fs.write(home.join("templates/lib.md"), "lib template\n")
            .unwrap();

        let global = global_config(
            &fs,
            &dir,
            &format!(
                "license = \"global\"\n\
                 lib = \"~/templates/lib.md\"\n\
                 \n\
                 [deploy]\n\
                 user = \"global\"\n\
                 \n\
                 [repo.\"~/a\"]\n\
                 url = \"https://example.com/a\"\n\
                 \n\
                 [repo.\"~/b\"]\n\
                 url = \"https://example.com/b\"\n\
                 \n\
                 [repo.\"{}\"]\n\
                 url = \"https://example.com/c\"\n",
                elsewhere.display()
            ),
            true,
        );

        let templating = Templating::new().unwrap();
        let defaults = crate::config::defaults();

        let paths = Paths {
            root: &home,
            current: None,
            config: None,
            cache: None,
            redirect: None,
            home: None,
        };

        let loaded = config::load_all_with(&fs, paths, &templating, &defaults, Some(&global));
        assert!(loaded.errors.is_empty(), "{:?}", loaded.errors);
        assert!(loaded.warnings.is_empty(), "{:?}", loaded.warnings);
        let config = loaded.config;

        let keys = config.repos.keys().map(|k| k.as_str()).collect::<Vec<_>>();
        assert_eq!(keys, ["../elsewhere/c", "a", "b"]);

        let (repos, from_group) = collect_repos(
            &fanfare::testing::Recorder::new(),
            &fs,
            &config,
            &home,
            None,
        )
        .unwrap();
        assert!(from_group);
        assert_eq!(repos.len(), 3);

        let a = repos.iter().find(|r| r.path() == "a").unwrap();
        let b = repos.iter().find(|r| r.path() == "b").unwrap();

        assert!(
            a.source_list()
                .any(|s| *s == RepoSource::Global(String::from("~/a")))
        );

        // The repo's own configuration takes precedence over the global one.
        assert_eq!(config.license(a, "any"), "own");
        assert_eq!(config.license(b, "any"), "global");
        assert_eq!(config.deploy(a).user.as_deref(), Some("global"));
        assert!(config.lib(b, "any").is_some());

        // The global configuration is reported as a source.
        let global_source = loaded.sources.iter().find(|s| s.global).unwrap();
        assert!(
            global_source
                .repos
                .iter()
                .any(|r| r.path == "a" && !r.ignored)
        );
    }

    #[test]
    fn global_config_repos_layer_by_priority() {
        let (fs, dir) = memory();
        let home = dir.join("home");
        let outside = dir.join("outside");
        let kick = dir.join("config/kick");
        let repos_d = kick.join("repos.d");

        fs.create_dir_all(home.join("a")).unwrap();
        fs.create_dir_all(&outside).unwrap();

        let write = |path: &str, contents: &str| {
            let path = repos_d.join(path);
            fs.create_dir_all(path.parent().unwrap()).unwrap();
            fs.write(path, contents).unwrap();
        };

        // Loaded last despite its name, since it has the highest priority.
        write(
            "a-private/Kick.toml",
            "priority = 10
license = \"private\"\n",
        );
        write(
            "a-private/user.d/deploy.toml",
            "[repo.\"~/a\"]\n[repo.\"~/a\".deploy]\nuser = \"private\"\n",
        );
        // Ties are broken by name, so `public` is loaded after `other`.
        write(
            "public/Kick.toml",
            "license = \"public\"\n\n[repo.\"~/a\"]\nurl = \"https://example.com/a\"\nbranch = \"public\"\n\n[repo.\"projects/b\"]\nurl = \"https://example.com/b\"\n",
        );
        write(
            "other/Kick.toml",
            "license = \"other\"\n[repo.\"~/a\"]\nbranch = \"other\"\n",
        );

        // Configure sync root so relative `[repo."projects/b"]` resolves under it.
        fs.create_dir_all(&kick).unwrap();
        fs.write(
            kick.join("config.toml"),
            "version = \"1.0\"\nroot = \"~/repo\"\n",
        )
        .unwrap();

        // Only the repos.d repos declare repos.
        let global = global_config(&fs, &dir, "license = \"top\"\npriority = 100\n", true);

        assert_eq!(
            global
                .repos
                .iter()
                .map(|r| r.name.as_str())
                .collect::<Vec<_>>(),
            ["other", "public", "a-private"]
        );

        let (root, _, global_repos) = super::find_root(&fs, &outside, Some(&home), Some(&global));
        assert_eq!(root, home);
        assert!(global_repos);

        let templating = Templating::new().unwrap();
        let defaults = crate::config::defaults();

        let paths = Paths {
            root: &home,
            current: None,
            config: None,
            cache: None,
            redirect: None,
            home: None,
        };

        let loaded = config::load_all_with(&fs, paths, &templating, &defaults, Some(&global));
        assert!(loaded.errors.is_empty(), "{:?}", loaded.errors);
        assert!(loaded.warnings.is_empty(), "{:?}", loaded.warnings);
        let config = loaded.config;

        // Relative keys resolve against the configured `root` in `config.toml`.
        let keys = config.repos.keys().map(|k| k.as_str()).collect::<Vec<_>>();
        assert_eq!(keys, ["a", "repo/projects/b"]);

        let (repos, _) = collect_repos(
            &fanfare::testing::Recorder::new(),
            &fs,
            &config,
            &home,
            None,
        )
        .unwrap();
        let a = repos.iter().find(|r| r.path() == "a").unwrap();

        // Later layers override earlier ones.
        assert_eq!(config.license(a, "any"), "private");
        assert_eq!(config.deploy(a).user.as_deref(), Some("private"));
        assert_eq!(
            config.repos[RelativePath::new("a")].branch.as_deref(),
            Some("public")
        );

        // `projects/b` is only listed in `public`, so `a-private` does not
        // apply to it.
        let b = repos
            .iter()
            .find(|r| r.path() == "repo/projects/b")
            .unwrap();
        assert_eq!(config.license(b, "any"), "public");
    }

    #[test]
    fn global_config_repo_applies_only_to_listed_repos() {
        let (fs, dir) = memory();
        let home = dir.join("home");
        let kick = dir.join("config/kick");
        let repos_d = kick.join("repos.d");

        let pub_dir = home.join("pub");
        let priv_dir = home.join("priv");
        let unlisted_dir = home.join("unlisted");
        fs.create_dir_all(&pub_dir).unwrap();
        fs.create_dir_all(&priv_dir).unwrap();
        fs.create_dir_all(&unlisted_dir).unwrap();

        let write = |path: &str, contents: &str| {
            let path = repos_d.join(path);
            fs.create_dir_all(path.parent().unwrap()).unwrap();
            fs.write(path, contents).unwrap();
        };

        write(
            "public/Kick.toml",
            concat!(
                "license = \"public\"\n",
                "badges = [\"+crates-io\", \"+docs-rs\"]\n",
                "\n",
                "[repo.\"~/pub\"]\n",
                "url = \"https://example.com/pub\"\n",
            ),
        );
        write(
            "private/Kick.toml",
            concat!(
                "license = \"private\"\n",
                "badges = [\"+github\"]\n",
                "\n",
                "[repo.\"~/priv\"]\n",
                "url = \"https://example.com/priv\"\n",
            ),
        );

        let templating = Templating::new().unwrap();
        let defaults = crate::config::defaults();

        let top_kick = concat!(
            "license = \"top\"\n",
            "\n",
            "[[badge]]\n",
            "id = \"crates-io\"\n",
            "enabled = false\n",
            "alt = \"crates\"\n",
            "src = \"https://example.com/crates\"\n",
            "href = \"https://example.com/crates\"\n",
            "\n",
            "[[badge]]\n",
            "id = \"docs-rs\"\n",
            "enabled = false\n",
            "alt = \"docs\"\n",
            "src = \"https://example.com/docs\"\n",
            "href = \"https://example.com/docs\"\n",
            "\n",
            "[[badge]]\n",
            "id = \"github\"\n",
            "enabled = false\n",
            "alt = \"github\"\n",
            "src = \"https://example.com/github\"\n",
            "href = \"https://example.com/github\"\n",
        );

        let badge_ids = |config: &config::Config<'_>, repo: &Repo| -> Vec<String> {
            config
                .lib_badges(repo, "any")
                .filter_map(|b| b.id.clone())
                .collect()
        };

        // 1. Running globally (outside of any project): each repo only gets
        //    the settings of the config repo(s) listing it.
        let global = global_config(&fs, &dir, top_kick, true);
        let paths = Paths {
            root: &home,
            current: None,
            config: None,
            cache: None,
            redirect: None,
            home: None,
        };
        let loaded = config::load_all_with(&fs, paths, &templating, &defaults, Some(&global));
        assert!(loaded.errors.is_empty(), "{:?}", loaded.errors);
        assert!(loaded.warnings.is_empty(), "{:?}", loaded.warnings);
        let config = loaded.config;

        let (repos, _) = collect_repos(
            &fanfare::testing::Recorder::new(),
            &fs,
            &config,
            &home,
            None,
        )
        .unwrap();
        let pub_repo = repos.iter().find(|r| r.path() == "pub").unwrap();
        let priv_repo = repos.iter().find(|r| r.path() == "priv").unwrap();

        assert_eq!(config.license(pub_repo, "any"), "public");
        assert_eq!(badge_ids(&config, pub_repo), ["crates-io", "docs-rs"]);

        assert_eq!(config.license(priv_repo, "any"), "private");
        assert_eq!(badge_ids(&config, priv_repo), ["github"]);

        // 2. Running inside `~/priv`: only `private` applies, not `public`.
        let global_in_project = global_config(&fs, &dir, top_kick, false);
        let priv_paths = Paths {
            root: &priv_dir,
            current: None,
            config: None,
            cache: None,
            redirect: None,
            home: None,
        };
        let loaded = config::load_all_with(
            &fs,
            priv_paths,
            &templating,
            &defaults,
            Some(&global_in_project),
        );
        assert!(loaded.errors.is_empty(), "{:?}", loaded.errors);
        assert!(loaded.warnings.is_empty(), "{:?}", loaded.warnings);
        assert_eq!(loaded.config.base.license.as_deref(), Some("private"));
        let priv_badges: Vec<_> = loaded
            .config
            .lib_badges(&crate::model::RepoRef::for_test("", None), "any")
            .filter_map(|b| b.id.as_deref())
            .collect();
        assert_eq!(priv_badges, ["github"]);

        // 3. Running inside an unlisted repo: only top-level `Kick.toml` applies.
        let unlisted_paths = Paths {
            root: &unlisted_dir,
            current: None,
            config: None,
            cache: None,
            redirect: None,
            home: None,
        };
        let loaded = config::load_all_with(
            &fs,
            unlisted_paths,
            &templating,
            &defaults,
            Some(&global_in_project),
        );
        assert!(loaded.errors.is_empty(), "{:?}", loaded.errors);
        assert!(loaded.warnings.is_empty(), "{:?}", loaded.warnings);
        assert_eq!(loaded.config.base.license.as_deref(), Some("top"));
        let unlisted_badges: Vec<_> = loaded
            .config
            .lib_badges(&crate::model::RepoRef::for_test("", None), "any")
            .filter_map(|b| b.id.as_deref())
            .collect();
        assert!(unlisted_badges.is_empty());
    }

    #[test]
    fn global_config_repo_priority_must_be_an_integer() {
        let (fs, dir) = memory();
        let home = dir.join("home");
        let repo = dir.join("config/kick/repos.d/bad");
        fs.create_dir_all(&home).unwrap();
        fs.create_dir_all(&repo).unwrap();
        fs.write(repo.join("Kick.toml"), "priority = \"high\"\n")
            .unwrap();

        let global = global_config(&fs, &dir, "", true);
        assert_eq!(global.repos[0].priority, 0);

        let templating = Templating::new().unwrap();
        let defaults = crate::config::defaults();

        let paths = Paths {
            root: &home,
            current: None,
            config: None,
            cache: None,
            redirect: None,
            home: None,
        };

        let loaded = config::load_all_with(&fs, paths, &templating, &defaults, Some(&global));
        let errors = loaded
            .warnings
            .iter()
            .map(|e| e.to_string())
            .collect::<Vec<_>>();
        assert!(
            errors
                .iter()
                .any(|e| e.contains("expected integer, got string")),
            "{errors:?}"
        );
    }

    #[test]
    fn global_relative_paths_resolve_against_config_dir() {
        let (fs, dir) = memory();
        let home = dir.join("home");
        let config_dir = dir.join("config/kick");

        fs.create_dir_all(&home).unwrap();
        fs.create_dir_all(config_dir.join("data")).unwrap();
        fs.create_dir_all(config_dir.join("repos/a")).unwrap();
        fs.write(config_dir.join("data/lib.md"), "lib template\n")
            .unwrap();

        // A template with the same relative path under the home directory
        // must not be the one used.
        fs.create_dir_all(home.join("data")).unwrap();
        fs.write(home.join("data/lib.md"), "wrong template\n")
            .unwrap();

        let global = global_config(
            &fs,
            &dir,
            "lib = \"data/lib.md\"\n\
             \n\
             [repo.\"repos/a\"]\n\
             url = \"https://example.com/a\"\n",
            true,
        );

        assert_eq!(global.dir(), config_dir);
        assert_eq!(
            global.resolve("data/lib.md").unwrap(),
            config_dir.join("data/lib.md")
        );

        let templating = Templating::new().unwrap();
        let defaults = crate::config::defaults();

        let paths = Paths {
            root: &home,
            current: None,
            config: None,
            cache: None,
            redirect: None,
            home: None,
        };

        let loaded = config::load_all_with(&fs, paths, &templating, &defaults, Some(&global));
        // Without `root` in `config.toml`, relative repo keys are a warning.
        assert_eq!(loaded.warnings.len(), 1, "{:?}", loaded.warnings);
        assert!(
            loaded.warnings[0]
                .to_string()
                .contains("requires `root` to be configured"),
            "{:?}",
            loaded.warnings
        );

        // With `root` configured, relative repo keys resolve against `root`,
        // while relative template paths still resolve against the config dir.
        fs.write(
            config_dir.join("config.toml"),
            "version = \"1.0\"\nroot = \"~/sync-root\"\n",
        )
        .unwrap();
        let global = global_config(
            &fs,
            &dir,
            "lib = \"data/lib.md\"\n\
             \n\
             [repo.\"repos/a\"]\n\
             url = \"https://example.com/a\"\n",
            true,
        );
        let loaded = config::load_all_with(&fs, paths, &templating, &defaults, Some(&global));
        assert!(loaded.errors.is_empty(), "{:?}", loaded.errors);
        assert!(loaded.warnings.is_empty(), "{:?}", loaded.warnings);
        let config = loaded.config;

        let keys = config.repos.keys().map(|k| k.as_str()).collect::<Vec<_>>();
        assert_eq!(keys, ["sync-root/repos/a"]);

        let source = loaded.sources.iter().find(|s| s.global).unwrap();
        assert!(source.repos.iter().any(|r| r.path == "sync-root/repos/a"));

        let (repos, _) = collect_repos(
            &fanfare::testing::Recorder::new(),
            &fs,
            &config,
            &home,
            None,
        )
        .unwrap();
        let a = &repos[0];
        assert_eq!(a.path(), "sync-root/repos/a");

        // The template is still read from the directory of the global `Kick.toml`.
        let lib = config.lib(a, "any").expect("lib template");
        let rendered = lib.render(&serde_json::json!({})).unwrap();
        assert_eq!(rendered, "lib template\n");
    }

    #[test]
    fn user_d_files_are_global_layers() {
        let (fs, dir) = memory();
        let home = dir.join("home");
        let config_dir = dir.join("config/kick");
        let private = config_dir.join("user.d/private");

        fs.create_dir_all(&home).unwrap();
        fs.create_dir_all(private.join("data")).unwrap();
        fs.create_dir_all(private.join("repos/army")).unwrap();
        fs.create_dir_all(config_dir.join("user.d/.git")).unwrap();
        fs.write(private.join("data/lib.md"), "private lib\n")
            .unwrap();
        fs.write(
            private.join("army.toml"),
            "lib = \"data/lib.md\"\n\
             [repo.\"repos/army\"]\n\
             url = \"https://example.com/army\"\n\
             [repo.\"~/a\"]\n\
             license = \"private\"\n",
        )
        .unwrap();
        fs.write(
            config_dir.join("user.d/.git/config.toml"),
            "license = \"hidden\"\n",
        )
        .unwrap();

        fs.write(
            config_dir.join("config.toml"),
            "version = \"1.0\"\nroot = \"~/work\"\n",
        )
        .unwrap();

        let global = global_config(
            &fs,
            &dir,
            "license = \"global\"\n\
             [repo.\"~/a\"]\n\
             url = \"https://example.com/a\"\n\
             branch = \"main\"\n\
             license = \"public\"\n",
            true,
        );

        assert_eq!(global.user_d, [private.join("army.toml")]);

        let templating = Templating::new().unwrap();
        let defaults = crate::config::defaults();

        let paths = Paths {
            root: &home,
            current: None,
            config: None,
            cache: None,
            redirect: None,
            home: None,
        };

        let loaded = config::load_all_with(&fs, paths, &templating, &defaults, Some(&global));
        assert!(loaded.errors.is_empty(), "{:?}", loaded.errors);
        assert!(loaded.warnings.is_empty(), "{:?}", loaded.warnings);
        let config = loaded.config;

        let keys = config.repos.keys().map(|k| k.as_str()).collect::<Vec<_>>();
        assert_eq!(keys, ["a", "work/repos/army"]);

        let (repos, _) = collect_repos(
            &fanfare::testing::Recorder::new(),
            &fs,
            &config,
            &home,
            None,
        )
        .unwrap();
        let army = repos.iter().find(|r| r.path() != "a").unwrap();
        let a = repos.iter().find(|r| r.path() == "a").unwrap();

        // A repo declared in two files merges, the later file winning.
        assert_eq!(config.license(a, "any"), "private");
        assert_eq!(config.branch(a), Some("main"));
        assert_eq!(config.license(army, "any"), "global");

        // Relative paths resolve against the directory of the file setting
        // them.
        let lib = config.lib(army, "any").expect("lib template");
        let rendered = lib.render(&serde_json::json!({})).unwrap();
        assert_eq!(rendered, "private lib\n");

        let sources = loaded
            .sources
            .iter()
            .filter(|s| s.global)
            .map(|s| s.path.clone())
            .collect::<Vec<_>>();
        assert_eq!(sources, [global.path.clone(), private.join("army.toml")]);

        // Repos declared only under `user.d/` are found outside of a project.
        let only = global_config(&fs, &dir, "license = \"global\"\n", true);
        assert!(only.declares_repos());
        let (root, _, global_repos) =
            super::find_root(&fs, &dir.join("config"), Some(&home), Some(&only));
        assert!(global_repos);
        assert_eq!(root, home);
    }

    #[test]
    fn user_d_layers_in_project() {
        let (fs, dir) = memory();
        let root = dir.join("project");
        fs.create_dir_all(&root).unwrap();
        fs.write(
            root.join("Kick.toml"),
            "[repo.\"x\"]\nurl = \"https://example.com/x\"\n",
        )
        .unwrap();

        let user_d = dir.join("config/kick/user.d");
        fs.create_dir_all(user_d.join("b")).unwrap();
        fs.write(user_d.join("a.toml"), "license = \"a\"\n")
            .unwrap();
        fs.write(user_d.join("b/c.toml"), "license = \"c\"\n")
            .unwrap();
        fs.write(user_d.join("ignored.txt"), "license = \"txt\"\n")
            .unwrap();

        let global = global_config(&fs, &dir, "license = \"global\"\n", false);
        assert_eq!(
            global.user_d,
            [user_d.join("a.toml"), user_d.join("b/c.toml")]
        );

        let templating = Templating::new().unwrap();
        let defaults = crate::config::defaults();

        let paths = Paths {
            root: &root,
            current: None,
            config: None,
            cache: None,
            redirect: None,
            home: None,
        };

        let loaded = config::load_all_with(&fs, paths, &templating, &defaults, Some(&global));
        assert!(loaded.errors.is_empty(), "{:?}", loaded.errors);
        assert!(loaded.warnings.is_empty(), "{:?}", loaded.warnings);

        let (repos, _) = collect_repos(
            &fanfare::testing::Recorder::new(),
            &fs,
            &loaded.config,
            &root,
            None,
        )
        .unwrap();
        assert_eq!(loaded.config.license(&repos[0], "any"), "c");
    }

    #[test]
    fn global_config_is_least_specific_in_project() {
        let (fs, dir) = memory();
        let root = dir.join("project");
        fs.create_dir_all(dir.join("home")).unwrap();
        fs.create_dir_all(root.join("x")).unwrap();

        fs.write(
            root.join("Kick.toml"),
            "[deploy]\nuser = \"project\"\n\n[repo.\"x\"]\nurl = \"https://example.com/x\"\n",
        )
        .unwrap();

        let global = global_config(
            &fs,
            &dir,
            "license = \"global\"\nbranch = \"trunk\"\n\n[deploy]\nuser = \"global\"\n\n[repo.\"~/a\"]\nurl = \"https://example.com/a\"\n",
            false,
        );

        let templating = Templating::new().unwrap();
        let defaults = crate::config::defaults();

        let paths = Paths {
            root: &root,
            current: None,
            config: None,
            cache: None,
            redirect: None,
            home: None,
        };

        let loaded = config::load_all_with(&fs, paths, &templating, &defaults, Some(&global));
        assert!(loaded.errors.is_empty(), "{:?}", loaded.errors);
        assert!(loaded.warnings.is_empty(), "{:?}", loaded.warnings);

        // The global configuration is loaded last.
        let last = loaded.sources.last().unwrap();
        assert!(last.global);
        assert!(last.repos.iter().all(|r| r.ignored));

        let config = loaded.config;
        let keys = config.repos.keys().map(|k| k.as_str()).collect::<Vec<_>>();
        assert_eq!(keys, ["x"], "global repos are not merged into a project");

        let (repos, _) = collect_repos(
            &fanfare::testing::Recorder::new(),
            &fs,
            &config,
            &root,
            None,
        )
        .unwrap();
        let x = &repos[0];

        assert_eq!(config.deploy(x).user.as_deref(), Some("project"));
        assert_eq!(config.license(x, "any"), "global");
        assert_eq!(config.branch(x), Some("trunk"));
    }

    #[test]
    fn global_repo_section_applies_to_project_root() {
        let (fs, dir) = memory();
        let root = dir.join("home/repo/rune");
        fs.create_dir_all(&root).unwrap();

        let user_d = dir.join("config/kick/user.d");
        fs.create_dir_all(&user_d).unwrap();
        fs.write(
            user_d.join("a.toml"),
            "[repo.\"~/repo/rune\"]\nlicense = \"user.d\"\n",
        )
        .unwrap();

        let global = global_config(
            &fs,
            &dir,
            "branch = \"trunk\"\nlicense = \"global\"\n\n\
             [repo.\"~/repo/rune\"]\nbranch = \"rune\"\nlicense = \"rune\"\n\n\
             [repo.\"~/repo/other\"]\nbranch = \"other\"\n",
            false,
        );

        let templating = Templating::new().unwrap();
        let defaults = crate::config::defaults();

        let paths = Paths {
            root: &root,
            current: None,
            config: None,
            cache: None,
            redirect: None,
            home: None,
        };

        let loaded = config::load_all_with(&fs, paths, &templating, &defaults, Some(&global));
        assert!(loaded.errors.is_empty(), "{:?}", loaded.errors);
        assert!(loaded.warnings.is_empty(), "{:?}", loaded.warnings);

        let sections = loaded
            .sources
            .iter()
            .filter(|s| s.global)
            .flat_map(|s| &s.repos)
            .map(|r| (r.key.as_str(), r.path.as_str(), r.ignored))
            .collect::<Vec<_>>();

        assert_eq!(
            sections,
            [
                ("~/repo/rune", "", false),
                ("~/repo/other", "~/repo/other", true),
                ("~/repo/rune", "", false),
            ]
        );

        let config = loaded.config;
        assert!(config.repos.is_empty());

        let rune = &Repo::new([RepoSource::Git], Default::default(), None);

        // Later global files are merged over earlier ones.
        assert_eq!(config.branch(rune), Some("rune"));
        assert_eq!(config.license(rune, "any"), "user.d");
    }

    #[test]
    fn global_repo_section_applies_to_worktrees() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let repo = base.join("home/repo");
        let rune = repo.join("rune");

        init(&rune);
        git(&rune, &["worktree", "add", "-q", ".kanban/slots/slot-1"]);
        git(&rune, &["worktree", "add", "-q", "../sibling"]);
        git(&rune, &["worktree", "add", "-q", "../named"]);
        git(&repo, &["clone", "-q", "rune", "clone"]);

        let global = global_config(
            &real(),
            &base,
            "branch = \"trunk\"\nlicense = \"global\"\n\n\
             [repo.\"~/repo/rune\"]\nbranch = \"rune\"\nlicense = \"rune\"\n\n\
             [repo.\"~/repo/named\"]\nbranch = \"named\"\n",
            false,
        );

        let templating = Templating::new().unwrap();
        let defaults = crate::config::defaults();

        let load = |root: &Path| {
            let paths = Paths {
                root,
                current: None,
                config: None,
                cache: None,
                redirect: None,
                home: None,
            };

            let loaded =
                config::load_all_with(&real(), paths, &templating, &defaults, Some(&global));
            assert!(loaded.errors.is_empty(), "{:?}", loaded.errors);
            assert!(loaded.warnings.is_empty(), "{:?}", loaded.warnings);

            let repo = &Repo::new([RepoSource::Git], Default::default(), None);
            let branch = loaded.config.branch(repo).map(str::to_owned);
            (branch, loaded.config.license(repo, "any").to_owned())
        };

        let expected = |branch: &str, license: &str| (Some(branch.to_owned()), license.to_owned());

        assert_eq!(load(&rune), expected("rune", "rune"));
        assert_eq!(
            load(&rune.join(".kanban/slots/slot-1")),
            expected("rune", "rune")
        );
        assert_eq!(load(&repo.join("sibling")), expected("rune", "rune"));
        // A section naming the worktree replaces those of its main checkout.
        assert_eq!(load(&repo.join("named")), expected("named", "global"));
        assert_eq!(load(&repo.join("clone")), expected("trunk", "global"));
    }

    #[test]
    fn global_repo_section_applies_under_project_config() {
        let (fs, dir) = memory();
        let root = dir.join("project");
        fs.create_dir_all(dir.join("home")).unwrap();
        fs.create_dir_all(root.join("x")).unwrap();

        fs.write(
            root.join("Kick.toml"),
            "license = \"project\"\n\n[repo.\"x\"]\nurl = \"https://example.com/x\"\n",
        )
        .unwrap();
        fs.write(root.join("x/Kick.toml"), "branch = \"own\"\n")
            .unwrap();

        let global = global_config(
            &fs,
            &dir,
            &format!(
                "branch = \"trunk\"\nlicense = \"global\"\n\n\
                 [repo.\"{root}\"]\nbranch = \"root\"\nlicense = \"root\"\n\n\
                 [repo.\"{root}/x\"]\nurl = \"https://example.com/global\"\nbranch = \"x\"\nlicense = \"x\"\n",
                root = root.display()
            ),
            false,
        );

        let templating = Templating::new().unwrap();
        let defaults = crate::config::defaults();

        let paths = Paths {
            root: &root,
            current: None,
            config: None,
            cache: None,
            redirect: None,
            home: None,
        };

        let loaded = config::load_all_with(&fs, paths, &templating, &defaults, Some(&global));
        assert!(loaded.errors.is_empty(), "{:?}", loaded.errors);
        assert!(loaded.warnings.is_empty(), "{:?}", loaded.warnings);

        let last = loaded.sources.last().unwrap();
        assert!(last.global);
        assert!(last.repos.iter().all(|r| !r.ignored));

        let config = loaded.config;
        let keys = config.repos.keys().map(|k| k.as_str()).collect::<Vec<_>>();
        assert_eq!(keys, ["x"]);

        let (repos, _) = collect_repos(
            &fanfare::testing::Recorder::new(),
            &fs,
            &config,
            &root,
            None,
        )
        .unwrap();
        let root_repo = &Repo::new([RepoSource::Git], Default::default(), None);
        let x = repos.iter().find(|r| r.path() == "x").unwrap();

        // The project's configuration takes precedence over the section.
        assert_eq!(config.branch(root_repo), Some("root"));
        assert_eq!(config.license(root_repo, "any"), "project");

        assert_eq!(config.branch(x), Some("own"));
        assert_eq!(config.license(x, "any"), "x");

        // The url is the project's.
        let urls = config.repos[RelativePath::new("x")]
            .urls
            .iter()
            .map(|u| u.as_str())
            .collect::<Vec<_>>();
        assert_eq!(urls, ["https://example.com/x"]);
    }

    /// A variable which is never set, used to test interpolation errors and
    /// fallbacks.
    const UNSET: &str = "KICK_TEST_UNSET_61D2B90B";

    #[test]
    fn project_paths_are_interpolated() {
        // NB: Cargo sets this when running tests.
        assert_eq!(
            std::env::var("CARGO_PKG_NAME").ok().as_deref(),
            Some(env!("CARGO_PKG_NAME"))
        );

        let (fs, dir) = memory();
        let root = dir.join("project");
        fs.create_dir_all(dir.join("home")).unwrap();
        fs.create_dir_all(root.join("templates")).unwrap();
        fs.write(root.join("templates/lib.md"), "lib template\n")
            .unwrap();

        fs.write(
            root.join("Kick.toml"),
            format!(
                "lib = \"${{{UNSET}:-templates}}/lib.md\"\n\
                 \n\
                 [repo.\"repos/$CARGO_PKG_NAME\"]\n\
                 url = \"https://example.com/kick\"\n\
                 cargo_toml = \"$$weird/${{CARGO_PKG_NAME}}.toml\"\n\
                 \n\
                 [repo.\"~/elsewhere\"]\n\
                 url = \"https://example.com/elsewhere\"\n"
            ),
        )
        .unwrap();

        let global = global_config(&fs, &dir, "", false);

        let templating = Templating::new().unwrap();
        let defaults = crate::config::defaults();

        let paths = Paths {
            root: &root,
            current: None,
            config: None,
            cache: None,
            redirect: None,
            home: None,
        };

        let loaded = config::load_all_with(&fs, paths, &templating, &defaults, Some(&global));
        assert!(loaded.errors.is_empty(), "{:?}", loaded.errors);
        assert!(loaded.warnings.is_empty(), "{:?}", loaded.warnings);
        let config = loaded.config;

        // `~` expands to the home directory and environment variables are
        // interpolated in repo keys.
        let keys = config.repos.keys().map(|k| k.as_str()).collect::<Vec<_>>();
        assert_eq!(keys, ["../home/elsewhere", "repos/kick"]);

        let (repos, _) = collect_repos(
            &fanfare::testing::Recorder::new(),
            &fs,
            &config,
            &root,
            None,
        )
        .unwrap();
        let kick = repos.iter().find(|r| r.path() == "repos/kick").unwrap();

        // `$$` is a literal `$`.
        assert_eq!(
            config.cargo_toml(kick).map(|p| p.as_str()),
            Some("$weird/kick.toml")
        );

        // The fallback is used for the unset variable.
        assert!(config.lib(kick, "any").is_some());
    }

    #[test]
    fn global_paths_are_interpolated() {
        let (fs, dir) = memory();
        let home = dir.join("home");
        fs.create_dir_all(home.join("templates")).unwrap();
        fs.write(home.join("templates/lib.md"), "lib template\n")
            .unwrap();

        fs.create_dir_all(dir.join("config/kick")).unwrap();
        fs.write(
            dir.join("config/kick/config.toml"),
            "version = \"1.0\"\nroot = \"~/repo\"\n",
        )
        .unwrap();

        let global = global_config(
            &fs,
            &dir,
            &format!(
                "lib = \"~/${{{UNSET}:-templates}}/lib.md\"\n\
                 \n\
                 [repo.\"~/src/$CARGO_PKG_NAME\"]\n\
                 url = \"https://example.com/kick\"\n\
                 \n\
                 [repo.\"${{{UNSET}:-~/other}}\"]\n\
                 url = \"https://example.com/other\"\n"
            ),
            true,
        );

        let templating = Templating::new().unwrap();
        let defaults = crate::config::defaults();

        let paths = Paths {
            root: &home,
            current: None,
            config: None,
            cache: None,
            redirect: None,
            home: None,
        };

        let loaded = config::load_all_with(&fs, paths, &templating, &defaults, Some(&global));
        assert!(loaded.errors.is_empty(), "{:?}", loaded.errors);
        assert!(loaded.warnings.is_empty(), "{:?}", loaded.warnings);
        let config = loaded.config;

        // NB: `~` is only expanded at the start of a value, so the fallback
        // `~/other` is a relative path starting with a directory named `~`,
        // which resolves against `root` in `config.toml`.
        let keys = config.repos.keys().map(|k| k.as_str()).collect::<Vec<_>>();
        assert_eq!(keys, ["repo/~/other", "src/kick"]);

        let (repos, _) = collect_repos(
            &fanfare::testing::Recorder::new(),
            &fs,
            &config,
            &home,
            None,
        )
        .unwrap();
        let kick = repos.iter().find(|r| r.path() == "src/kick").unwrap();

        // The key is kept as written.
        assert!(
            kick.source_list()
                .any(|s| *s == RepoSource::Global(String::from("~/src/$CARGO_PKG_NAME")))
        );

        assert!(config.lib(kick, "any").is_some());

        // The source lists the repos by the path they resolve to.
        let source = loaded.sources.iter().find(|s| s.global).unwrap();
        assert!(source.repos.iter().any(|r| r.path == "src/kick"));
    }

    #[test]
    fn unset_variables_are_errors() {
        let (fs, dir) = memory();
        let root = dir.join("project");
        fs.create_dir_all(dir.join("home")).unwrap();
        fs.create_dir_all(&root).unwrap();

        fs.write(
            root.join("Kick.toml"),
            format!(
                "[repo.\"repos/${UNSET}\"]\n\
                 url = \"https://example.com/a\"\n\
                 \n\
                 [repo.\"b\"]\n\
                 url = \"https://example.com/b\"\n\
                 cargo_toml = \"${{{UNSET}}}/Cargo.toml\"\n"
            ),
        )
        .unwrap();

        let global = global_config(&fs, &dir, &format!("lib = \"~/${UNSET}/lib.md\"\n"), false);

        let templating = Templating::new().unwrap();
        let defaults = crate::config::defaults();

        let paths = Paths {
            root: &root,
            current: None,
            config: None,
            cache: None,
            redirect: None,
            home: None,
        };

        let loaded = config::load_all_with(&fs, paths, &templating, &defaults, Some(&global));
        let errors = loaded
            .warnings
            .iter()
            .map(|e| e.to_string())
            .collect::<Vec<_>>();

        assert_eq!(errors.len(), 3, "{errors:?}");

        let project = root.join("Kick.toml");
        let project = project.display();

        // Each error names the file, the key and the variable.
        let find = |needle: &str| {
            errors
                .iter()
                .find(|e| e.contains(needle))
                .unwrap_or_else(|| panic!("no error containing {needle:?} in {errors:?}"))
        };

        let repo_key = find(&format!("repos/${UNSET}"));
        assert!(repo_key.starts_with(&format!("{project}: ")), "{repo_key}");
        assert!(
            repo_key.contains(&format!("environment variable `{UNSET}` is not set")),
            "{repo_key}"
        );

        let cargo_toml = find("cargo_toml");
        assert!(
            cargo_toml.starts_with(&format!("{project}: ")),
            "{cargo_toml}"
        );
        assert!(cargo_toml.contains(&format!("`{UNSET}`")), "{cargo_toml}");

        let lib = find("lib");
        assert!(
            lib.starts_with(&format!("{}: .lib: ", global.path.display())),
            "{lib}"
        );
        assert!(lib.contains(&format!("`{UNSET}`")), "{lib}");
    }

    fn test_repos(paths: &[&str]) -> Vec<Repo> {
        let url = url::Url::parse("https://example.com/repo").unwrap();

        paths
            .iter()
            .map(|path| Repo::new([RepoSource::Git], (*path).into(), url.clone()))
            .collect()
    }

    /// Resolve `-p` arguments from `current`, returning the paths of the
    /// matching repos for each.
    fn select(
        fs: &Filesystem,
        raw: &[&str],
        current: &Path,
        home: &Path,
        root: &Path,
        repos: &[Repo],
    ) -> Vec<Vec<String>> {
        raw.iter()
            .map(|raw| {
                let filter = PathFilter::new(fs, raw, current, Some(home), root, repos).unwrap();

                repos
                    .iter()
                    .filter(|repo| filter.is_match(repo.path()))
                    .map(|repo| repo.path().to_string())
                    .collect()
            })
            .collect()
    }

    #[test]
    fn path_filter_spellings() {
        let (fs, dir) = memory();
        let home = fs.canonicalize(&dir).unwrap();
        let root = home.join("projects");

        fs.create_dir_all(root.join("repos/a/src/nested")).unwrap();
        fs.create_dir_all(root.join("repos/ab")).unwrap();
        fs.create_dir_all(root.join("repos/b")).unwrap();
        fs.create_dir_all(root.join("other")).unwrap();

        let repos = test_repos(&["repos/a", "repos/ab", "repos/b"]);
        let repos_dir = root.join("repos");
        let a = &[vec![String::from("repos/a")]][..];

        // Relative to the current directory.
        assert_eq!(select(&fs, &["a"], &repos_dir, &home, &root, &repos), a);
        assert_eq!(select(&fs, &["./a"], &repos_dir, &home, &root, &repos), a);
        assert_eq!(select(&fs, &["a/"], &repos_dir, &home, &root, &repos), a);
        assert_eq!(
            select(&fs, &["../repos/a"], &repos_dir, &home, &root, &repos),
            a
        );
        assert_eq!(
            select(
                &fs,
                &["../../projects/repos/a/"],
                &repos_dir,
                &home,
                &root,
                &repos
            ),
            a
        );
        assert_eq!(
            select(
                &fs,
                &[".."],
                &root.join("repos/a/src"),
                &home,
                &root,
                &repos
            ),
            a
        );
        assert_eq!(
            select(&fs, &["."], &root.join("repos/a"), &home, &root, &repos),
            a
        );

        // Absolute and home-relative.
        let absolute = root.join("repos/a");
        let absolute = absolute.to_str().unwrap();
        assert_eq!(select(&fs, &[absolute], &home, &home, &root, &repos), a);
        assert_eq!(
            select(&fs, &["~/projects/repos/a"], &root, &home, &root, &repos),
            a
        );
        assert_eq!(
            select(&fs, &["~/projects/repos/a/"], &root, &home, &root, &repos),
            a
        );

        // A directory inside of a repo selects the repo.
        assert_eq!(
            select(&fs, &["a/src/nested"], &repos_dir, &home, &root, &repos),
            a
        );

        // Spelled as a path relative to the root (from the root) as before.
        assert_eq!(select(&fs, &["repos/a"], &root, &home, &root, &repos), a);

        // A root which is relative to the current directory.
        assert_eq!(
            select(&fs, &["a"], &repos_dir, &home, Path::new(".."), &repos),
            a
        );

        // Symlinks resolve to the repo they point to.
        #[cfg(unix)]
        {
            fs.symlink(root.join("repos/a"), home.join("link")).unwrap();
            assert_eq!(select(&fs, &["~/link"], &root, &home, &root, &repos), a);
            assert_eq!(select(&fs, &["link/src"], &home, &home, &root, &repos), a);
        }
    }

    #[test]
    fn path_filter_glob_fallback() {
        let (fs, dir) = memory();
        let home = fs.canonicalize(&dir).unwrap();
        let root = home.join("projects");

        fs.create_dir_all(root.join("repos/a")).unwrap();
        fs.create_dir_all(root.join("repos/b")).unwrap();
        fs.create_dir_all(root.join("sub")).unwrap();

        let repos = test_repos(&["repos/a", "repos/b"]);
        let sub = root.join("sub");

        // Not a directory relative to the current directory, so it is matched
        // against the repo paths relative to the root.
        assert_eq!(
            select(
                &fs,
                &["repos/*", "repos/b", "*a"],
                &sub,
                &home,
                &root,
                &repos
            ),
            [
                vec![String::from("repos/a"), String::from("repos/b")],
                vec![String::from("repos/b")],
                vec![String::from("repos/a")],
            ]
        );

        // An existing directory which is not inside of a repo falls back as
        // well, and matches nothing.
        assert_eq!(
            select(&fs, &[".", "nope"], &root, &home, &root, &repos),
            [Vec::<String>::new(), Vec::new()]
        );

        // The unmatched error names the arguments as typed.
        let raw = [
            String::from("repos/a"),
            String::from("."),
            String::from("nope"),
        ];
        let filters = raw
            .iter()
            .map(|r| PathFilter::new(&fs, r, &root, Some(&home), &root, &repos).unwrap())
            .collect::<Vec<_>>();
        let error = check_path_filters(&fs, &root, &raw, &filters, repos.iter().map(|r| r.path()))
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("filters `.`, `nope` do not match"),
            "{error}"
        );
    }

    #[test]
    fn path_filter_patterns() {
        let (fs, dir) = memory();
        let home = fs.canonicalize(&dir).unwrap();
        let repos = test_repos(&["repos/a", "repos/b", "repos/[a]"]);
        let select = |raw: &str| select(&fs, &[raw], &home, &home, &home, &repos).remove(0);

        assert_eq!(select("repos/?"), ["repos/a", "repos/b"]);
        assert_eq!(select("repos/[!a]"), ["repos/b"]);
        // The path of a repo is not a pattern.
        assert_eq!(select("repos/[a]"), ["repos/[a]"]);
        assert_eq!(select("repos/[[]a]"), ["repos/[a]"]);

        let Err(error) = PathFilter::new(&fs, "repos/[a", &home, Some(&home), &home, &repos) else {
            panic!("expected an error");
        };

        let error = error.to_string();
        assert!(error.starts_with("Invalid pattern `repos/[a`"), "{error}");
    }

    #[test]
    fn global_repos_from_inside_project() {
        let (fs, dir) = memory();
        let base = fs.canonicalize(&dir).unwrap();
        let home = base.join("home");
        let project = home.join("project");
        let other = home.join("src/other");

        fs.create_dir_all(project.join("repos/inner/src")).unwrap();
        fs.create_dir_all(other.join("src")).unwrap();
        fs.create_dir_all(home.join("src/third")).unwrap();
        fs.create_dir_all(home.join("unregistered")).unwrap();
        fs.write(project.join("Kick.toml"), "license = \"MIT\"\n")
            .unwrap();

        const GLOBAL: &str = "[repo.\"~/src/other\"]\nurl = \"https://example.com/other\"\n\
             [repo.\"~/src/third\"]\nurl = \"https://example.com/third\"\n\
             [repo.\"~/project\"]\nurl = \"https://example.com/project\"\n";

        let global = global_config(&fs, &base, GLOBAL, true);

        let current = project.join("repos/inner/src");
        let (root, _, global_repos) = super::find_root(&fs, &current, Some(&home), Some(&global));
        assert!(!global_repos);
        assert_eq!(fs.canonicalize(current.join(&root)).unwrap(), project);

        let opts = |all: bool, paths: &[&str]| RepoOptions {
            all,
            repos: paths.iter().map(|p| p.to_string()).collect(),
            ..RepoOptions::default()
        };

        let switch = |opts: &RepoOptions, global: &crate::global::Global| {
            selects_global_repos(
                &fanfare::testing::Recorder::new(),
                &fs,
                &current,
                &root,
                Some(opts),
                global,
            )
        };

        // A directory outside of the project inside of a global repo.
        assert!(switch(&opts(false, &["../../../../src/other"]), &global));
        assert!(switch(&opts(false, &["~/src/other/src"]), &global));
        let absolute = other.to_str().unwrap();
        assert!(switch(&opts(false, &[absolute]), &global));
        // `--all` and `--set` switch to the global repos.
        assert!(switch(&opts(true, &[]), &global));
        let with_set = RepoOptions {
            set: vec!["bad".parse().unwrap()],
            ..RepoOptions::default()
        };
        assert!(switch(&with_set, &global));
        let empty_set = RepoOptions {
            set: vec![super::SetOperations::default()],
            ..RepoOptions::default()
        };
        assert!(!switch(&empty_set, &global));

        // Directories inside of the project, globs and directories outside of
        // any global repo stay in the project.
        assert!(!switch(&opts(false, &[]), &global));
        assert!(!switch(&opts(false, &["."]), &global));
        assert!(!switch(&opts(false, &["~/project/repos/inner"]), &global));
        assert!(!switch(&opts(false, &["repos/*"]), &global));
        assert!(!switch(&opts(false, &["~/unregistered"]), &global));

        // Without global repos nothing changes.
        let empty = global_config(&fs, &base, "license = \"MIT\"\n", true);
        assert!(!switch(&opts(true, &[]), &empty));
        assert!(!switch(&with_set, &empty));
        assert!(!switch(&opts(false, &["~/src/other"]), &empty));

        // Once switched, the root is the home directory and the same arguments
        // select among the global repos.
        let global = global_config(&fs, &base, GLOBAL, true);

        let templating = Templating::new().unwrap();
        let defaults = crate::config::defaults();

        let paths = Paths {
            root: &home,
            current: None,
            config: None,
            cache: None,
            redirect: None,
            home: None,
        };

        let loaded = config::load_all_with(&fs, paths, &templating, &defaults, Some(&global));
        assert!(loaded.errors.is_empty(), "{:?}", loaded.errors);
        assert!(loaded.warnings.is_empty(), "{:?}", loaded.warnings);
        let (repos, from_group) = collect_repos(
            &fanfare::testing::Recorder::new(),
            &fs,
            &loaded.config,
            &home,
            None,
        )
        .unwrap();
        assert!(from_group);

        let mut all = repos
            .iter()
            .map(|r| r.path().to_string())
            .collect::<Vec<_>>();
        all.sort();
        assert_eq!(all, ["project", "src/other", "src/third"]);

        assert_eq!(
            select(
                &fs,
                &["../../../../src/other", "~/src/third/", ".."],
                &current,
                &home,
                &home,
                &repos
            ),
            [
                vec![String::from("src/other")],
                vec![String::from("src/third")],
                vec![String::from("project")],
            ]
        );
    }

    #[test]
    fn clap_definition() {
        use clap::CommandFactory;
        super::Opts::command().debug_assert();
    }

    fn names(names: &[&str]) -> Vec<String> {
        names.iter().map(|n| n.to_string()).collect()
    }

    #[test]
    fn select_by_name_matches() {
        let named = [
            ("a", RelativePath::new("repos/a")),
            ("b", RelativePath::new("repos/b")),
            ("dup", RelativePath::new("one/dup")),
            ("dup", RelativePath::new("two/dup")),
            ("root", RelativePath::new("")),
        ];

        assert_eq!(
            super::select_by_name(&names(&["b", "a", "root"]), &named).unwrap(),
            ["repos/b", "repos/a", ""]
                .map(relative_path::RelativePathBuf::from)
                .to_vec()
        );

        let error = |names: &[&str]| {
            super::select_by_name(&super::tests::names(names), &named)
                .unwrap_err()
                .report()
        };

        assert_eq!(
            error(&["nope"]),
            "Error: The `-n`/`--repo-name` name `nope` does not match any repo\n\
             \n\
             Hint: known names are `a`, `b`, `dup`, `root`\n\
             Hint: a repo's name is its `alias` if configured, else its `name`, else the last component of its directory\n"
        );

        assert_eq!(
            error(&["a", "dup"]),
            "Error: The `-n`/`--repo-name` name matches more than one repo: `dup` matches `one/dup`, `two/dup`\n\
             \n\
             Hint: select one of them with `-p`/`--path`, or give it a distinct `alias` in its configuration\n\
             Hint: a repo's name is its `alias` if configured, else its `name`, else the last component of its directory\n"
        );

        // Every problem is reported at once.
        assert_eq!(
            error(&["x", "dup", "y", "a"]),
            "Error: The `-n`/`--repo-name` names `x`, `y` do not match any repo\n\
             The `-n`/`--repo-name` name matches more than one repo: `dup` matches `one/dup`, `two/dup`\n\
             \n\
             Hint: known names are `a`, `b`, `dup`, `root`\n\
             Hint: select one of them with `-p`/`--path`, or give it a distinct `alias` in its configuration\n\
             Hint: a repo's name is its `alias` if configured, else its `name`, else the last component of its directory\n"
        );

        // The known names are capped.
        let many = (0..7)
            .map(|i| (format!("r{i}"), RelativePath::new("x")))
            .collect::<Vec<_>>();
        let error = super::select_by_name(&names(&["nope"]), &many)
            .unwrap_err()
            .report();
        assert!(
            error.contains("`r0`, `r1`, `r2`, `r3`, `r4`, and 2 more\n"),
            "{error}"
        );

        let error = super::select_by_name::<&str>(&names(&["nope"]), &[])
            .unwrap_err()
            .report();
        assert!(error.contains("no repos are configured\n"), "{error}");
        assert!(!error.contains("known names"), "{error}");
    }

    #[test]
    fn selection_names() {
        let (fs, dir) = memory();
        let root = fs.canonicalize(&dir).unwrap().join("project");
        fs.create_dir_all(root.join("repos/plain")).unwrap();
        fs.create_dir_all(root.join("repos/named")).unwrap();
        fs.create_dir_all(root.join("repos/aliased")).unwrap();
        fs.create_dir_all(root.join("repos/own")).unwrap();

        fs.write(
            root.join("Kick.toml"),
            "[repo.\"repos/plain\"]\nurl = \"https://example.com/plain\"\n\
             [repo.\"repos/named\"]\nurl = \"https://example.com/named\"\nname = \"crate-name\"\n\
             [repo.\"repos/aliased\"]\nurl = \"https://example.com/aliased\"\nname = \"crate\"\nalias = \"short\"\n\
             [repo.\"repos/own\"]\nurl = \"https://example.com/own\"\nname = \"outer\"\n",
        )
        .unwrap();

        // A repo's own Kick.toml is more specific than the project's.
        fs.write(root.join("repos/own/Kick.toml"), "alias = \"inner\"\n")
            .unwrap();

        let templating = Templating::new().unwrap();
        let defaults = crate::config::defaults();

        let paths = Paths {
            root: &root,
            current: None,
            config: None,
            cache: None,
            redirect: None,
            home: None,
        };

        let loaded = config::load_all(&fs, paths, &templating, &defaults);
        assert!(loaded.errors.is_empty(), "{:?}", loaded.errors);
        assert!(loaded.warnings.is_empty(), "{:?}", loaded.warnings);

        let name = |path: &str| {
            loaded
                .config
                .selection_name(&fs, &root, RelativePath::new(path))
                .map(|n| n.into_owned())
        };

        assert_eq!(name("repos/plain").as_deref(), Some("plain"));
        assert_eq!(name("repos/named").as_deref(), Some("crate-name"));
        assert_eq!(name("repos/aliased").as_deref(), Some("short"));
        assert_eq!(name("repos/own").as_deref(), Some("inner"));
        // `alias` does not change the crate name.
        let aliased = Repo::new(
            [RepoSource::Git],
            "repos/aliased".into(),
            url::Url::parse("https://example.com/aliased").unwrap(),
        );
        assert_eq!(loaded.config.name(&aliased), Some("crate"));
        // The root itself is named after its directory.
        assert_eq!(name("").as_deref(), Some("project"));
    }

    #[test]
    fn global_repos_by_name_from_inside_project() {
        let (fs, dir) = memory();
        let base = fs.canonicalize(&dir).unwrap();
        let home = base.join("home");
        let project = home.join("project");

        fs.create_dir_all(project.join("repos/inner/src")).unwrap();
        fs.create_dir_all(project.join("repos/shared")).unwrap();
        fs.create_dir_all(home.join("src/other")).unwrap();
        fs.create_dir_all(home.join("src/aiocp")).unwrap();
        fs.create_dir_all(home.join("src/shared")).unwrap();
        fs.write(
            project.join("Kick.toml"),
            "[repo.\"repos/inner\"]\nurl = \"https://example.com/inner\"\n\
             [repo.\"repos/shared\"]\nurl = \"https://example.com/shared\"\n",
        )
        .unwrap();

        const GLOBAL: &str = "[repo.\"~/src/other\"]\nurl = \"https://example.com/other\"\n\
             [repo.\"~/src/aiocp\"]\nurl = \"https://example.com/aiocp\"\nname = \"iocp\"\n\
             [repo.\"~/src/shared\"]\nurl = \"https://example.com/shared\"\n";

        let global = global_config(&fs, &base, GLOBAL, true);

        let current = project.join("repos/inner/src");
        let (root, _, global_repos) = super::find_root(&fs, &current, Some(&home), Some(&global));
        assert!(!global_repos);

        let opts = |names: &[&str]| RepoOptions {
            names: super::tests::names(names),
            ..RepoOptions::default()
        };

        let switch = |opts: &RepoOptions| {
            selects_global_repos(
                &fanfare::testing::Recorder::new(),
                &fs,
                &current,
                &root,
                Some(opts),
                &global,
            )
        };

        // Names only found among the global repos switch to them.
        assert!(switch(&opts(&["other"])));
        assert!(switch(&opts(&["iocp"])));
        // The directory name is not the name when `name` is set.
        assert!(!switch(&opts(&["aiocp"])));
        // Names in the project stay in the project, even if a global repo has
        // the same name.
        assert!(!switch(&opts(&["inner"])));
        assert!(!switch(&opts(&["shared"])));
        // Names matching nothing stay, and are reported as unknown later.
        assert!(!switch(&opts(&["nope"])));
        assert!(!switch(&opts(&[])));

        // Without global repos nothing changes.
        let empty = global_config(&fs, &base, "license = \"MIT\"\n", true);
        assert!(!selects_global_repos(
            &fanfare::testing::Recorder::new(),
            &fs,
            &current,
            &root,
            Some(&opts(&["other"])),
            &empty
        ));
    }

    #[test]
    fn project_root_repo_by_name() {
        let (fs, dir) = memory();
        let base = fs.canonicalize(&dir).unwrap();
        let home = base.join("home");
        // A standalone project without `[repo]` sections, so the root is the
        // repo, named after its directory.
        let project = home.join("standalone");
        fs.create_dir_all(&project).unwrap();
        fs.create_dir_all(home.join("src/standalone")).unwrap();
        fs.write(project.join("Kick.toml"), "license = \"MIT\"\n")
            .unwrap();

        let global = global_config(
            &fs,
            &base,
            "[repo.\"~/src/standalone\"]\nurl = \"https://example.com/standalone\"\n",
            true,
        );

        let opts = RepoOptions {
            names: names(&["standalone"]),
            ..RepoOptions::default()
        };

        assert!(!selects_global_repos(
            &fanfare::testing::Recorder::new(),
            &fs,
            &project,
            &project,
            Some(&opts),
            &global
        ));
    }

    /// Write configuration files relative to the global configuration
    /// directory and return a [`Global`] for them.
    fn discover_config(
        fs: &Filesystem,
        base: &Path,
        files: &[(&str, &str)],
        provides_repos: bool,
    ) -> crate::global::Global {
        let kick = base.join("config/kick");

        for (path, contents) in files {
            let path = kick.join(path);
            fs.create_dir_all(path.parent().unwrap()).unwrap();
            fs.write(path, contents).unwrap();
        }

        crate::global::Global::new(
            fs,
            &kick.join("Kick.toml"),
            &base.join("home"),
            provides_repos,
        )
    }

    /// Create projects with an empty `Kick.toml`.
    fn projects(fs: &Filesystem, dir: &Path, names: &[&str]) {
        for name in names {
            fs.create_dir_all(dir.join(name)).unwrap();
            fs.write(dir.join(name).join("Kick.toml"), "").unwrap();
        }
    }

    /// The path, license and source of each repo, outside of any project.
    fn discovered_repos(
        fs: &Filesystem,
        home: &Path,
        global: &crate::global::Global,
    ) -> Vec<[String; 3]> {
        let templating = Templating::new().unwrap();
        let defaults = crate::config::defaults();

        let loaded =
            config::load_all_with(fs, root_paths(home), &templating, &defaults, Some(global));
        assert!(loaded.errors.is_empty(), "{:?}", loaded.errors);
        assert!(loaded.warnings.is_empty(), "{:?}", loaded.warnings);

        let (repos, _) = collect_repos(
            &fanfare::testing::Recorder::new(),
            fs,
            &loaded.config,
            home,
            None,
        )
        .unwrap();

        repos
            .iter()
            .map(|repo| {
                [
                    repo.path().to_string(),
                    loaded.config.license(repo, "any").to_owned(),
                    repo.sources().to_string(),
                ]
            })
            .collect()
    }

    /// The license of the project at `root`, loaded from inside of it.
    fn license_inside(fs: &Filesystem, root: &Path, global: &crate::global::Global) -> String {
        let templating = Templating::new().unwrap();
        let defaults = crate::config::defaults();

        let loaded =
            config::load_all_with(fs, root_paths(root), &templating, &defaults, Some(global));
        assert!(loaded.errors.is_empty(), "{:?}", loaded.errors);
        assert!(loaded.warnings.is_empty(), "{:?}", loaded.warnings);

        let repo = Repo::new([RepoSource::Git], ".".into(), None);
        loaded.config.license(&repo, "any").to_owned()
    }

    fn root_paths(root: &Path) -> Paths<'_> {
        Paths {
            root,
            current: None,
            config: None,
            cache: None,
            redirect: None,
            home: None,
        }
    }

    const DISCOVERED: &str = "discovered in ~/repo (global)";

    #[test]
    fn discovers_direct_children_with_kick_toml() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let home = base.join("home");
        let repo = home.join("repo");

        // Not a git checkout, which is fine.
        projects(&real(), &repo, &["plain", ".hidden", "group/nested"]);
        fs::create_dir_all(repo.join("no-kick-toml")).unwrap();
        fs::write(repo.join("Kick.toml.bak"), "").unwrap();

        init(&repo.join("main"));
        fs::write(repo.join("main/Kick.toml"), "").unwrap();
        git(&repo.join("main"), &["worktree", "add", "-q", "../linked"]);
        fs::write(repo.join("linked/Kick.toml"), "").unwrap();

        // `~/missing` is not an error.
        let global = discover_config(
            &real(),
            &base,
            &[(
                "repos.d/a/Kick.toml",
                "license = \"a\"\ndiscover = [\"~/missing\", \"~/repo\"]\n",
            )],
            true,
        );

        assert_eq!(
            discovered_repos(&real(), &home, &global),
            [
                ["repo/main", "a", DISCOVERED],
                ["repo/plain", "a", DISCOVERED]
            ]
        );
    }

    #[test]
    fn discovers_from_every_global_file() {
        let (fs, dir) = memory();
        let base = fs.canonicalize(&dir).unwrap();
        let home = base.join("home");

        for parent in ["top", "user", "repo", "repo-user"] {
            projects(&fs, &home.join(parent), &["p"]);
        }

        // Relative entries resolve against the directory of the file.
        projects(&fs, &base.join("rel"), &["p"]);

        let global = discover_config(
            &fs,
            &base,
            &[
                ("Kick.toml", "license = \"top\"\ndiscover = [\"~/top\"]\n"),
                ("user.d/u.toml", "discover = [\"~/user\"]\n"),
                (
                    "repos.d/a/Kick.toml",
                    "license = \"a\"\ndiscover = [\"~/repo\"]\n",
                ),
                (
                    "repos.d/a/user.d/u.toml",
                    "discover = [\"~/repo-user\", \"../../../../../rel\"]\n",
                ),
            ],
            true,
        );

        let repos = discovered_repos(&fs, &home, &global)
            .into_iter()
            .map(|[path, license, _]| (path, license))
            .collect::<Vec<_>>();

        let repos = repos
            .iter()
            .map(|(path, license)| (path.as_str(), license.as_str()))
            .collect::<Vec<_>>();

        assert_eq!(
            repos,
            [
                ("../rel/p", "a"),
                ("repo/p", "a"),
                ("repo-user/p", "a"),
                ("top/p", "top"),
                ("user/p", "top"),
            ]
        );
    }

    #[test]
    fn discover_skips_configuration_directories() {
        let (fs, dir) = memory();
        let base = fs.canonicalize(&dir).unwrap();

        let global = discover_config(
            &fs,
            &base,
            &[
                ("Kick.toml", "discover = [\"..\", \"repos.d\"]\n"),
                ("repos.d/a/Kick.toml", ""),
            ],
            true,
        );

        assert_eq!(global.discovered, []);
        assert!(!global.declares_repos());
    }

    #[test]
    fn discover_is_validated() {
        let (fs, dir) = memory();
        let base = fs.canonicalize(&dir).unwrap();
        let home = base.join("home");
        projects(&fs, &home.join("repo"), &["p"]);

        let templating = Templating::new().unwrap();
        let defaults = crate::config::defaults();

        let warnings = |root: &Path, global: &crate::global::Global| {
            config::load_all_with(&fs, root_paths(root), &templating, &defaults, Some(global))
                .warnings
                .iter()
                .map(|w| w.to_string())
                .collect::<Vec<_>>()
        };

        // One bad entry does not affect the others.
        let global = discover_config(
            &fs,
            &base,
            &[("Kick.toml", "discover = [1, \"~/repo\"]\n")],
            true,
        );
        let found = warnings(&home, &global);
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(found[0].contains("expected string"), "{found:?}");
        assert_eq!(global.discovered.len(), 1);

        // It is not a setting of a project.
        let project = base.join("project");
        fs.create_dir_all(&project).unwrap();
        fs.write(project.join("Kick.toml"), "discover = [\"..\"]\n")
            .unwrap();
        let global = discover_config(&fs, &base, &[("Kick.toml", "")], false);
        let found = warnings(&project, &global);
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(found[0].contains("unsupported key: discover"), "{found:?}");
    }

    #[test]
    fn section_takes_precedence_over_discover() {
        let (fs, dir) = memory();
        let base = fs.canonicalize(&dir).unwrap();
        let home = base.join("home");
        projects(
            &fs,
            &home.join("repo"),
            &["listed", "no-url", "top", "unlisted"],
        );

        // `b` has the highest priority, but only claims what no section names.
        let files = [
            (
                "Kick.toml",
                "license = \"top\"\n[repo.\"~/repo/top\"]\nbranch = \"main\"\n",
            ),
            (
                "repos.d/a/Kick.toml",
                "license = \"a\"\n\
                 [repo.\"~/repo/listed\"]\nurl = \"https://example.com/listed\"\n\
                 [repo.\"~/repo/no-url\"]\nbranch = \"main\"\n",
            ),
            (
                "repos.d/b/Kick.toml",
                "priority = 10\nlicense = \"b\"\ndiscover = [\"~/repo\"]\n",
            ),
        ];

        let global = discover_config(&fs, &base, &files, true);

        assert_eq!(
            discovered_repos(&fs, &home, &global),
            [
                ["repo/listed", "a", "~/repo/listed (global)"],
                ["repo/no-url", "a", DISCOVERED],
                ["repo/top", "top", DISCOVERED],
                ["repo/unlisted", "b", DISCOVERED],
            ]
        );

        let global = discover_config(&fs, &base, &files, false);
        let license = |name: &str| license_inside(&fs, &home.join("repo").join(name), &global);
        assert_eq!(license("listed"), "a");
        assert_eq!(license("no-url"), "a");
        assert_eq!(license("top"), "top");
        assert_eq!(license("unlisted"), "b");
    }

    #[test]
    fn last_discover_claims_project() {
        let (fs, dir) = memory();
        let base = fs.canonicalize(&dir).unwrap();
        let home = base.join("home");
        projects(&fs, &home.join("repo"), &["p"]);

        let files = [
            (
                "repos.d/a/Kick.toml",
                "priority = 10\nlicense = \"a\"\ndiscover = [\"~/repo\"]\n",
            ),
            (
                "repos.d/b/Kick.toml",
                "license = \"b\"\nauthors = [\"b\"]\ndiscover = [\"~/repo\"]\n",
            ),
        ];

        let global = discover_config(&fs, &base, &files, true);
        assert_eq!(
            discovered_repos(&fs, &home, &global),
            [["repo/p", "a", DISCOVERED]]
        );

        // The settings of `b` are not merged in.
        let templating = Templating::new().unwrap();
        let defaults = crate::config::defaults();
        let loaded = config::load_all_with(
            &fs,
            root_paths(&home),
            &templating,
            &defaults,
            Some(&global),
        );
        let repo = Repo::new([RepoSource::Git], "repo/p".into(), None);
        assert_eq!(loaded.config.authors(&repo, "any"), Vec::<String>::new());
    }

    #[test]
    fn discovered_repos_are_selected_like_declared_ones() {
        let (fs, dir) = memory();
        let base = fs.canonicalize(&dir).unwrap();
        let home = base.join("home");
        let outside = base.join("outside");
        let project = home.join("project");
        fs.create_dir_all(&outside).unwrap();
        projects(&fs, &home, &["project"]);

        let files = [("repos.d/a/Kick.toml", "discover = [\"~/repo\"]\n")];

        let find = |global: &crate::global::Global| {
            let (_, _, global_repos) = super::find_root(&fs, &outside, Some(&home), Some(global));
            global_repos
        };

        let all = RepoOptions {
            all: true,
            ..RepoOptions::default()
        };

        let by_path = RepoOptions {
            repos: vec![String::from("~/repo/p")],
            ..RepoOptions::default()
        };

        let by_name = RepoOptions {
            names: names(&["p"]),
            ..RepoOptions::default()
        };

        // Nothing is discovered, so there are no global repos.
        let global = discover_config(&fs, &base, &files, true);
        assert!(!find(&global));
        assert!(!selects_global_repos(
            &fanfare::testing::Recorder::new(),
            &fs,
            &project,
            &project,
            Some(&all),
            &global
        ));

        projects(&fs, &home.join("repo"), &["p"]);
        let global = discover_config(&fs, &base, &files, true);
        assert!(find(&global));

        for opts in [&all, &by_path, &by_name] {
            assert!(
                selects_global_repos(
                    &fanfare::testing::Recorder::new(),
                    &fs,
                    &project,
                    &project,
                    Some(opts),
                    &global
                ),
                "{opts:?}"
            );
        }
    }

    #[test]
    fn discovered_defaults_apply_inside_project_and_worktree() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let repo = base.join("home/repo");
        let main = repo.join("main");
        let linked = base.join("elsewhere");

        projects(&real(), &repo, &["own"]);
        fs::write(repo.join("own/Kick.toml"), "license = \"own\"\n").unwrap();
        init(&main);
        fs::write(main.join("Kick.toml"), "").unwrap();
        git(&main, &["worktree", "add", "-q", linked.to_str().unwrap()]);

        let global = discover_config(
            &real(),
            &base,
            &[(
                "repos.d/a/Kick.toml",
                "license = \"a\"\ndiscover = [\"~/repo\"]\n",
            )],
            false,
        );

        assert_eq!(license_inside(&real(), &main, &global), "a");
        assert_eq!(license_inside(&real(), &linked, &global), "a");
        // The project's own configuration takes precedence.
        assert_eq!(license_inside(&real(), &repo.join("own"), &global), "own");
        // A project which is not discovered is unaffected.
        assert_ne!(license_inside(&real(), &base, &global), "a");
    }

    #[test]
    fn discovered_urls_are_read_from_origin() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let home = base.join("home");
        let repo = home.join("repo");

        // The directories are inside of a checkout, whose remote isn't theirs.
        init(&base);
        git(
            &base,
            &["remote", "add", "origin", "https://example.com/base"],
        );
        projects(&real(), &repo, &["plain"]);

        for name in ["no-origin", "origin", "unselected"] {
            init(&repo.join(name));
            fs::write(repo.join(name).join("Kick.toml"), "").unwrap();
        }

        for name in ["origin", "unselected"] {
            git(
                &repo.join(name),
                &["remote", "add", "origin", "https://example.com/origin"],
            );
        }

        let global = discover_config(
            &real(),
            &base,
            &[("Kick.toml", "discover = [\"~/repo\"]\n")],
            true,
        );

        let templating = Templating::new().unwrap();
        let defaults = crate::config::defaults();
        let loaded = config::load_all_with(
            &real(),
            root_paths(&home),
            &templating,
            &defaults,
            Some(&global),
        );

        let (mut repos, _) = collect_repos(
            &fanfare::testing::Recorder::new(),
            &real(),
            &loaded.config,
            &home,
            None,
        )
        .unwrap();
        assert!(repos.iter().all(|r| r.url().is_none()));

        repos
            .iter()
            .find(|r| r.path() == "repo/unselected")
            .unwrap()
            .disable();

        let system = crate::system::detect(&fanfare::testing::Recorder::new(), &real()).unwrap();
        super::load_discovered_urls(
            &fanfare::testing::Recorder::new(),
            &real(),
            &mut repos,
            &home,
            system.git.first(),
        );

        let urls = repos
            .iter()
            .map(|r| (r.path().as_str(), r.url().map(|u| u.as_str())))
            .collect::<Vec<_>>();

        assert_eq!(
            urls,
            [
                ("repo/no-origin", None),
                ("repo/origin", Some("https://example.com/origin")),
                ("repo/plain", None),
                ("repo/unselected", None),
            ]
        );
    }

    #[test]
    fn continuing_uses_the_same_worktree() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();

        init(&root.join("alpha"));
        init(&root.join("beta"));
        git(&root.join("alpha"), &["worktree", "add", "-q", ".wt/x"]);

        let repo = |path: &str| Repo::new([RepoSource::Config(path.into())], path.into(), None);
        let repos = [repo("alpha"), repo("beta")];

        let new = |redirect| {
            let items = ["alpha", "beta"]
                .map(|repo| ExecutionItem::pending(repo.into(), repo.to_owned()))
                .into();
            let spec = ExecutionSpec::Sync(SyncSpec { init_git: false });
            Execution::new("sync", root.to_owned(), redirect, false, spec, items)
        };

        let mut exec = new(Some(Redirect {
            repo: RelativePath::new("alpha"),
            worktree: RelativePath::new("alpha/.wt/x"),
        }));

        let continued = |exec: &Execution| {
            continued_worktree(&real(), root, exec, &repos, true).map_err(|error| error.to_string())
        };

        assert_eq!(continued(&new(None)), Ok(None));
        assert_eq!(
            continued(&exec),
            Ok(Some(("alpha".into(), "alpha/.wt/x".into())))
        );

        // Nothing but the worktree itself will do.
        let worktree = root.join("alpha/.wt/x");
        fs::remove_dir_all(&worktree).unwrap();
        let error = continued(&exec).unwrap_err();
        assert!(error.contains("worktree"), "{error}");

        fs::create_dir_all(&worktree).unwrap();
        assert!(continued(&exec).is_err());

        init(&worktree);
        assert!(continued(&exec).is_err());

        // It's no longer needed.
        let done = ItemStatus::Succeeded;
        exec.record_outcome(
            RelativePath::new("alpha"),
            done,
            Vec::new(),
            Vec::new(),
            None,
            1,
        );
        assert_eq!(continued(&exec), Ok(None));
    }

    #[test]
    fn continuing_standalone_repo_uses_the_same_worktree() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();

        init(root);
        git(root, &["worktree", "add", "-q", "wt"]);

        let repos = [Repo::new([RepoSource::Git], ".".into(), None)];

        let exec = Execution::new(
            "sync",
            root.to_owned(),
            Some(Redirect {
                repo: RelativePath::new(""),
                worktree: RelativePath::new("wt"),
            }),
            false,
            ExecutionSpec::Sync(SyncSpec { init_git: false }),
            vec![ExecutionItem::pending(".".into(), ".".into())],
        );

        assert_eq!(
            continued_worktree(&real(), root, &exec, &repos, false).unwrap(),
            Some(("".into(), "wt".into()))
        );

        fs::remove_dir_all(root.join("wt")).unwrap();
        assert!(continued_worktree(&real(), root, &exec, &repos, false).is_err());
    }

    #[test]
    fn set_implies_all_in_nested_worktree() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();

        init(root);
        let wt = root.join("wt");
        git(
            root,
            &["worktree", "add", "-b", "branch", wt.to_str().unwrap()],
        );

        let url = url::Url::parse("https://example.com/project").unwrap();
        let repos = vec![Repo::new([RepoSource::Git], ".".into(), url)];
        let paths = Paths {
            root,
            current: Some(RelativePath::new("wt")),
            config: None,
            cache: None,
            redirect: None,
            home: None,
        };

        let plain = RepoOptions::default();
        assert!(
            nested_worktree(&real(), paths, Some(&plain), false, &repos, false)
                .unwrap()
                .is_some()
        );

        let with_set = RepoOptions {
            set: vec!["bad".parse().unwrap()],
            ..RepoOptions::default()
        };
        assert!(with_set.is_all());
        assert_eq!(
            nested_worktree(&real(), paths, Some(&with_set), false, &repos, false).unwrap(),
            None
        );
    }

    #[test]
    fn finds_root_from_current_directory() {
        let (fs, dir) = memory();
        let project = dir.join("project");
        let checkout = dir.join("checkout");

        fs.create_dir_all(project.join("repos/a/.git")).unwrap();
        fs.create_dir_all(project.join("repos/a/src")).unwrap();
        fs.write(project.join("Kick.toml"), "").unwrap();
        fs.write(project.join("repos/a/Kick.toml"), "").unwrap();
        fs.create_dir_all(checkout.join("src")).unwrap();
        fs.write(checkout.join(".git"), "gitdir: /elsewhere\n")
            .unwrap();

        let find = |current: &Path| {
            let (root, current, global) = super::find_root(&fs, current, None, None);
            assert!(!global);
            (root, current.unwrap().to_string())
        };

        // The outermost `Kick.toml`, relative to the current directory.
        assert_eq!(
            find(&project.join("repos/a/src")),
            (Path::new("../../..").to_owned(), "repos/a/src".to_owned())
        );
        assert_eq!(find(&project), (Path::new(".").to_owned(), String::new()));

        // Without one it's the checkout, whose `.git` can be a file.
        assert_eq!(
            find(&checkout.join("src")),
            (Path::new("..").to_owned(), "src".to_owned())
        );

        // Outside of both it's the current directory.
        assert_eq!(find(&dir), (dir.clone(), String::new()));
    }
}
