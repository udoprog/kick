use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::env;
use std::path::{Path, PathBuf};
use std::str;

use crate::error::{Context, Message, Result};

use crate::config::{Distribution, Os};
use crate::ctxt::Ctxt;
use crate::model::Repo;
use crate::rstr::{RStr, RString, Secrets};
use crate::shell::Shell;
use crate::workflows::WorkflowManifests;

use super::{LoadedWorkflows, RunOn};

const GITHUB_SERVER: &str = "https://github.com";

/// A batch runner configuration.
pub(crate) struct SessionConfig<'a, 'cx> {
    pub(super) cx: &'a Ctxt<'cx>,
    /// What tells the session apart from every other, also those of other
    /// processes.
    pub(super) id: String,
    pub(super) path: PathBuf,
    pub(super) shell: Shell,
    pub(super) env: BTreeMap<String, String>,
    pub(super) env_passthrough: BTreeSet<String>,
    pub(super) run_on: Vec<(RunOn, Os)>,
    pub(super) verbose: u8,
    pub(super) dry_run: bool,
    pub(super) interactive: bool,
    /// Whether nothing else is run at the same time, so that what a command
    /// prints can be shown as it comes.
    pub(super) alone: bool,
    pub(super) exposed: bool,
    pub(super) matrix_ignore: HashSet<String>,
    pub(super) matrix_filter: Vec<(String, String)>,
    pub(super) fix: bool,
    pub(super) keep: bool,
    pub(super) github_server: Option<String>,
    pub(super) github_token: Option<Box<RStr>>,
    /// What is redacted in what steps write.
    pub(super) secrets: Secrets,
}

impl<'a, 'cx> SessionConfig<'a, 'cx> {
    /// Construct a new batch configuration.
    pub(crate) fn new(cx: &'a Ctxt<'cx>, path: PathBuf, shell: Shell) -> Self {
        Self {
            cx,
            path,
            shell,
            id: format!("{:016x}", rand::random::<u64>()),
            env: BTreeMap::new(),
            env_passthrough: BTreeSet::new(),
            run_on: Vec::new(),
            verbose: 0,
            dry_run: false,
            interactive: false,
            alone: false,
            exposed: false,
            matrix_ignore: HashSet::new(),
            matrix_filter: Vec::new(),
            fix: false,
            keep: false,
            github_server: None,
            github_token: cx
                .github_auth()
                .and_then(|t| RString::redacted(t.as_secret()))
                .map(Box::<RStr>::from),
            secrets: cx.secrets(),
        }
    }

    /// The directory of everything which is only for this session.
    pub(super) fn session_dir(&self) -> Result<PathBuf> {
        let cache = self.cache_dir()?;
        Ok(cache.join("sessions").join(&self.id))
    }

    pub(super) fn cache_dir(&self) -> Result<&'cx Path> {
        self.cx.paths.cache.context(Message::MissingCacheDir)
    }

    /// Get the configured github server.
    pub(crate) fn github_server(&self) -> &str {
        self.github_server.as_deref().unwrap_or(GITHUB_SERVER)
    }

    /// A github token, if available.
    pub(crate) fn github_token(&self) -> Option<&RStr> {
        self.github_token.as_deref()
    }

    /// Set if nothing else is run at the same time.
    pub(crate) fn set_alone(&mut self, alone: bool) {
        self.alone = alone;
    }

    /// Set an environment variable.
    pub(crate) fn set_env(&mut self, key: impl AsRef<str>, env: impl AsRef<str>) {
        self.env
            .insert(key.as_ref().to_owned(), env.as_ref().to_owned());
    }

    /// Parse an environment.
    pub(crate) fn parse_env(&mut self, env: &str) -> Result<()> {
        if let Some((key, value)) = env.split_once('=') {
            self.env.insert(key.to_owned(), value.to_owned());
        } else {
            self.env_passthrough.insert(env.to_owned());
        }

        Ok(())
    }

    /// Get the environment of a job, where variables which were asked for with
    /// `--env` replace those of the workflow.
    pub(super) fn job_env(&self, env: &BTreeMap<String, RString>) -> BTreeMap<String, RString> {
        let asked_for = |key: &str| {
            if let Some(value) = self.env.get(key) {
                return Some(RString::from(value));
            }

            let passed = self.env_passthrough.contains(key);
            passed
                .then(|| env::var(key).ok())
                .flatten()
                .map(RString::from)
        };

        env.iter()
            .map(|(key, value)| {
                let value = asked_for(key).unwrap_or_else(|| value.clone());
                (key.clone(), value)
            })
            .collect()
    }

    /// Add an operating system.
    pub(crate) fn add_os(&mut self, os: &Os) -> Result<()> {
        let run_on = RunOn::from_os(self, os, Distribution::Ubuntu)?;
        self.run_on.push((run_on, os.clone()));
        Ok(())
    }

    /// Add a run on.
    pub(crate) fn add_run_on(&mut self, run_on: RunOn, os: Os) -> Result<()> {
        if let RunOn::Wsl(..) = run_on
            && self.cx.system.wsl.is_empty()
        {
            return Err(Message::WslNotAvailable.into());
        }

        self.run_on.push((run_on, os));
        Ok(())
    }

    /// Load workflows from a repository.
    pub(crate) fn load_github_workflows(&self, repo: &Repo) -> Result<LoadedWorkflows<'_, 'cx>> {
        let mut workflows = Vec::new();
        let wfs = WorkflowManifests::new(self.cx, repo)?;

        for workflow in wfs.workflows() {
            let workflow = workflow?;

            let mut jobs = Vec::new();

            for job in workflow.jobs(&self.matrix_ignore, &self.matrix_filter)? {
                jobs.push(job);
            }

            workflows.push((workflow, jobs));
        }

        Ok(LoadedWorkflows::new(self, workflows))
    }
}
