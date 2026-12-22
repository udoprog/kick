use crate::error::{Message, Result};
use clap::{Parser, ValueEnum};

use crate::config::{Distribution, Os};
use crate::ctxt::Ctxt;
use crate::execution::BatchSpec;
use crate::model::Repo;
use crate::shell::Shell;

use super::{RunOn, SessionConfig};

#[derive(Default, Debug, Clone, Parser)]
pub(crate) struct BatchOptions {
    /// Run the command using the specified execution methods.
    #[arg(long)]
    pub(super) run_on: Vec<RunOnOption>,
    /// Environment variables to pass to the command to run in key[=value] form.
    /// Only specifying key means that the specified environment variable should
    /// be passed through.
    ///
    /// For WSL, this constructs the WSLENV environment variable, which dictates
    /// what environments are passed in.
    #[arg(long, short = 'E')]
    pub(super) env: Vec<String>,
    /// The level of the global `--verbose` flag.
    ///
    /// One level `-V` shows every command, with the directory and environment of
    /// those which aren't scripts, and what they print. Two levels `-VV` shows
    /// the full command as run from the host operating system.
    #[arg(skip)]
    pub(crate) verbose: u8,
    /// Show secrets in commands and in what they print.
    ///
    /// If this is not specified, secrets which kick knows of, such as the GitHub
    /// token, are shown and recorded as ***.
    #[arg(long)]
    pub(super) exposed: bool,
    /// Don't actually run any commands, just print what would be done.
    #[arg(long)]
    pub(super) dry_run: bool,
    /// Let commands read from the terminal.
    ///
    /// By default commands are run with stdin closed, so a tool which prompts
    /// for input (such as a credential prompt or a y/N question) sees end of
    /// input instead of stalling a run over many repos.
    ///
    /// The commands write straight to the terminal, so secrets which they print
    /// are not redacted.
    #[arg(long)]
    pub(super) interactive: bool,
    /// If there are any system remediations that have to be performed before
    /// running commands, apply them automatically.
    #[arg(long)]
    pub(super) fix: bool,
    /// Keep work files around and do not remove them at the end of the run.
    #[arg(long)]
    pub(super) keep: bool,
    /// The default shell to use when printing command invocations.
    ///
    /// By default this is bash for unix-like environments and powershell for
    /// windows.
    #[arg(long)]
    pub(super) shell: Option<Shell>,
    /// Matrix variables to ignore when running a job in a Github workflow.
    #[arg(long)]
    pub(super) matrix_ignore: Vec<String>,
    /// Filter matrix values with key=value arguments when running a job in a
    /// Github workflow, only allowing the values which match one of the
    /// conditions specified.
    #[arg(long)]
    pub(super) matrix_filter: Vec<String>,
}

/// Hide the value of a `key=value` argument, which could be a secret.
pub(crate) fn redact_value(arg: &str) -> String {
    match arg.split_once('=') {
        Some((key, _)) => format!("{key}=***"),
        None => arg.to_owned(),
    }
}

impl BatchOptions {
    /// The options without the values of environment variables.
    pub(crate) fn redacted(&self) -> Self {
        Self {
            env: self.env.iter().map(|env| redact_value(env)).collect(),
            ..self.clone()
        }
    }

    /// Returns whether commands should inherit interactive terminal I/O.
    #[inline]
    pub(crate) fn is_interactive(&self) -> bool {
        self.interactive
    }

    /// The matrix variables to filter by, and a value which is allowed for each.
    pub(crate) fn matrix_filters(&self) -> impl Iterator<Item = (&str, &str)> {
        let filters = self.matrix_filter.iter();
        filters.filter_map(|filter| filter.split_once('='))
    }

    /// Serialize these options into an [`Execution`]-friendly [`BatchSpec`].
    pub(crate) fn to_spec(&self) -> BatchSpec {
        BatchSpec {
            run_on: self
                .run_on
                .iter()
                .map(|r| match r {
                    RunOnOption::Same => String::from("same"),
                    RunOnOption::Wsl => String::from("wsl"),
                })
                .collect(),
            env: self.env.clone(),
            verbose: self.verbose,
            exposed: self.exposed,
            dry_run: self.dry_run,
            interactive: self.interactive,
            fix: self.fix,
            keep: self.keep,
            shell: self.shell.map(|s| match s {
                Shell::Bash => String::from("bash"),
                Shell::Powershell => String::from("powershell"),
            }),
            matrix_ignore: self.matrix_ignore.clone(),
            matrix_filter: self.matrix_filter.clone(),
        }
    }

    /// Reconstruct `BatchOptions` from a serialized [`BatchSpec`].
    pub(crate) fn from_spec(spec: &BatchSpec) -> Result<Self> {
        let mut run_on = Vec::with_capacity(spec.run_on.len());

        for r in &spec.run_on {
            match r.as_str() {
                "same" => run_on.push(RunOnOption::Same),
                "wsl" => run_on.push(RunOnOption::Wsl),
                other => {
                    return Err(Message::UnknownRunOnOption {
                        option: other.to_owned(),
                    }
                    .into());
                }
            }
        }

        let shell = match spec.shell.as_deref() {
            Some("bash") => Some(Shell::Bash),
            Some("powershell") => Some(Shell::Powershell),
            Some(other) => {
                return Err(Message::UnknownShellOption {
                    shell: other.to_owned(),
                }
                .into());
            }
            None => None,
        };

        Ok(Self {
            run_on,
            env: spec.env.clone(),
            verbose: spec.verbose,
            exposed: spec.exposed,
            dry_run: spec.dry_run,
            interactive: spec.interactive,
            fix: spec.fix,
            keep: spec.keep,
            shell,
            matrix_ignore: spec.matrix_ignore.clone(),
            matrix_filter: spec.matrix_filter.clone(),
        })
    }

    /// Build a batch configuration from a set of commandline options.
    pub(crate) fn build<'a, 'cx>(
        &self,
        cx: &'a Ctxt<'cx>,
        repo: &'a Repo,
    ) -> Result<SessionConfig<'a, 'cx>> {
        let repo_path = cx.to_path(repo.path());

        let shell = self.shell.unwrap_or_else(|| cx.os.shell());

        let mut c = SessionConfig::new(cx, repo_path, shell);

        if let Some(repo) = repo.repo() {
            c.repository = Some((repo.owner.to_owned(), repo.name.to_owned()));
        }

        for &run_on in &self.run_on {
            c.add_run_on(run_on.to_run_on(), run_on.to_os(&cx.os))?;
        }

        if self.exposed {
            c.exposed = true;
        }

        c.verbose = self.verbose;

        if self.dry_run {
            c.dry_run = true;
        }

        if self.interactive {
            c.interactive = true;
        }

        for env in &self.env {
            c.parse_env(env)?;
        }

        for variable in &self.matrix_ignore {
            c.matrix_ignore.insert(variable.clone());
        }

        for (key, value) in self.matrix_filters() {
            c.matrix_filter.push((key.to_owned(), value.to_owned()));
        }

        if self.fix {
            c.fix = true;
        }

        if self.keep {
            c.keep = true;
        }

        Ok(c)
    }
}

/// A run on configuration.
#[derive(Debug, Clone, Copy, ValueEnum)]
pub(super) enum RunOnOption {
    /// Run on the same system (default).
    Same,
    /// Run over WSL with the specified distribution.
    Wsl,
}

impl RunOnOption {
    /// Coerce into a [`RunOn`].
    pub(super) fn to_run_on(self) -> RunOn {
        match self {
            Self::Same => RunOn::Same,
            Self::Wsl => RunOn::Wsl(Distribution::Ubuntu),
        }
    }

    /// Coerce into a [`Os`].
    pub(super) fn to_os(self, current_os: &Os) -> Os {
        match self {
            Self::Same => current_os.clone(),
            Self::Wsl => Os::Linux,
        }
    }
}
