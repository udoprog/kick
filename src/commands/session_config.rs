use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::env;
use std::path::{Component, Path, PathBuf};
use std::str;
use std::sync::Arc;

use crate::error::{Context, Message, Result};

use crate::config::{Distribution, Os};
use crate::ctxt::Ctxt;
use crate::model::Repo;
use crate::rstr::{RStr, RString, Secrets};
use crate::shell::Shell;
use crate::tilde::Tilde;
use crate::workflows::{Tree, Unset, WorkflowManifest, WorkflowManifests};

use super::sessions::SESSIONS_DIR;
use super::{LoadedWorkflows, RunOn};

const GITHUB_SERVER: &str = "https://github.com";

/// A batch runner configuration.
pub(crate) struct SessionConfig<'a, 'cx> {
    pub(super) cx: &'a Ctxt<'cx>,
    /// What tells the session apart from every other, also those of other
    /// processes.
    pub(super) id: String,
    pub(super) path: PathBuf,
    /// The absolute path of `path`, which is `$GITHUB_WORKSPACE`.
    pub(super) workspace: PathBuf,
    /// The owner and the name of the repo, if it is on GitHub.
    pub(super) repository: Option<(String, String)>,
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
    /// What is redacted in everything which is shown or recorded.
    pub(super) secrets: Secrets,
    /// What expressions have read but kick doesn't set.
    pub(super) unset: Unset,
}

impl<'a, 'cx> SessionConfig<'a, 'cx> {
    /// Construct a new batch configuration.
    pub(crate) fn new(cx: &'a Ctxt<'cx>, path: PathBuf, shell: Shell) -> Self {
        Self {
            cx,
            workspace: absolute(&path),
            repository: None,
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
            unset: Unset::default(),
        }
    }

    /// The directory of everything which is only for this session.
    pub(super) fn session_dir(&self) -> Result<PathBuf> {
        let cache = self.cache_dir()?;
        Ok(cache.join(SESSIONS_DIR).join(&self.id))
    }

    pub(super) fn cache_dir(&self) -> Result<&'cx Path> {
        self.cx.paths.cache.context(Message::MissingCacheDir)
    }

    /// Get the configured github server.
    pub(crate) fn github_server(&self) -> &str {
        self.github_server.as_deref().unwrap_or(GITHUB_SERVER)
    }

    /// What is hidden in what is shown, which is nothing if secrets are asked
    /// for.
    pub(crate) fn hidden(&self) -> Arc<Secrets> {
        Arc::new(if self.exposed {
            Secrets::default()
        } else {
            self.secrets.clone()
        })
    }

    /// A github token, if available.
    pub(crate) fn github_token(&self) -> Option<&RStr> {
        self.github_token.as_deref()
    }

    /// What expressions see also outside of steps, with the paths of this
    /// system.
    pub(super) fn context(&self) -> Tree {
        let mut tree = Tree::new();

        tree.insert(["github", "server_url"], self.github_server());
        tree.insert(["github", "workspace"], &*self.workspace.to_string_lossy());

        if let Some(token) = self.github_token() {
            tree.insert(["github", "token"], token);
        }

        if let Some((owner, name)) = &self.repository {
            tree.insert(["github", "repository"], format!("{owner}/{name}"));
            tree.insert(["github", "repository_owner"], owner);
        }

        tree.set_unset(Some(self.unset.clone()));
        tree.set_workspace(&self.workspace);
        tree
    }

    /// Warn about what expressions have read but kick doesn't set, once for
    /// each name.
    pub(super) fn warn_unset(&self) {
        for name in self.unset.take_new() {
            if self.alone {
                tracing::warn!("`{name}` is empty in expressions, since kick doesn't set it");
            } else {
                tracing::warn!(
                    "{}: `{name}` is empty in expressions, since kick doesn't set it",
                    self.path.tilde()
                );
            }
        }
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

    /// Load workflows from a repository, keeping why those which can't be read
    /// couldn't.
    pub(crate) fn load_github_workflows(&self, repo: &Repo) -> Result<LoadedWorkflows<'_, 'cx>> {
        let mut workflows = LoadedWorkflows::new(self);
        let wfs = WorkflowManifests::new(self.cx, repo)?;

        // NB: Only the jobs which are run are to be warned about.
        let mut context = self.context();
        context.set_unset(Some(Unset::default()));

        let load_jobs = |workflow: &WorkflowManifest<'_, '_>| {
            workflow
                .jobs(&context, &self.matrix_ignore, &self.matrix_filter)
                .with_context(|| Message::Path(self.cx.to_path(&workflow.path)))
        };

        for id in wfs.ids() {
            if let Some(path) = wfs.left_out(id) {
                workflows.insert_left_out(path, wfs.path(id));
            }

            let workflow = match wfs.open(id) {
                Ok(Some(workflow)) => workflow,
                Ok(None) => continue,
                Err(error) => {
                    workflows.insert_unread(id, error);
                    continue;
                }
            };

            match load_jobs(&workflow) {
                Ok(jobs) => workflows.insert(workflow, jobs),
                Err(error) => workflows.insert_unread(id, error),
            }
        }

        Ok(workflows)
    }
}

/// Get the absolute path without any `..`, which can only lead out of the
/// current directory.
fn absolute(path: &Path) -> PathBuf {
    let path = std::path::absolute(path).unwrap_or_else(|_| path.to_owned());
    let mut out = PathBuf::new();

    for component in path.components() {
        match component {
            Component::ParentDir => {
                out.pop();
            }
            component => out.push(component),
        }
    }

    out
}

#[cfg(all(test, unix))]
mod tests {
    use std::path::Path;

    use super::absolute;

    #[test]
    fn workspace_is_absolute() {
        let current = std::env::current_dir().unwrap();
        assert_eq!(absolute(Path::new(".")), current);
        assert_eq!(absolute(Path::new("..")), current.parent().unwrap());
        assert_eq!(
            absolute(Path::new("../a/b")),
            current.with_file_name("a").join("b")
        );
        assert_eq!(absolute(Path::new("/a/b")), Path::new("/a/b"));
    }
}
