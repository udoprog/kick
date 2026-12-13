use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::rc::Rc;

use crate::error::{Context, Message, Result};

use crate::process::OsArg;
use crate::rstr::{RStr, RString};
use crate::workflows::{Eval, ExprError, Tree};

use super::{ActionConfig, ActionRunner, Run, SessionConfig};

/// The name of `$RUNNER_TEMP` in the directory of the session.
pub(super) const TEMP_DIR: &str = "temp";

/// Evaluate what belongs to a step, which is kept as it is written if that
/// fails and the step is `skipped`.
pub(super) fn eval_step<'s>(
    eval: &Eval,
    source: &'s str,
    skipped: bool,
) -> Result<Cow<'s, RStr>> {
    match eval.eval(source) {
        Err(_) if skipped => Ok(Cow::Borrowed(RStr::new(source))),
        result => result.context(Message::WorkflowEvalExpr),
    }
}

/// The environment which is set by the workflow, its jobs and steps, and so is
/// seen by the actions they use.
#[derive(Default, Clone)]
pub(super) struct StepEnv {
    pub(super) values: BTreeMap<String, RString>,
    /// The variables which are set by a step, and so are not replaced by what
    /// is written to `$GITHUB_ENV`.
    from_steps: BTreeSet<String>,
}

impl StepEnv {
    /// The environment which is set by the workflow and the job.
    pub(super) fn from_job(values: BTreeMap<String, RString>) -> Self {
        Self {
            values,
            from_steps: BTreeSet::new(),
        }
    }
}

#[derive(Clone)]
pub(super) struct Env {
    env: Rc<BTreeMap<String, RString>>,
    pub(super) step_env: Rc<StepEnv>,
    /// The variables in `env` which kick sets itself.
    reserved: Rc<BTreeSet<String>>,
    pub(super) tree: Rc<Tree>,
    file_env: Rc<BTreeMap<&'static str, Rc<Path>>>,
    env_file: Rc<Path>,
    path_file: Rc<Path>,
    output_file: Rc<Path>,
    tools_path: Rc<Path>,
    temp_path: Rc<Path>,
}

impl Env {
    /// Construct a new environment from a specialized set of options.
    pub(super) fn new(
        batch: &SessionConfig<'_, '_>,
        runner: Option<&ActionRunner>,
        c: Option<&ActionConfig<'_>>,
        step_env: &StepEnv,
    ) -> Result<Self> {
        let session_dir = batch.session_dir()?;

        let env_file = Rc::<Path>::from(session_dir.join("env"));
        let output_file = Rc::<Path>::from(session_dir.join("output"));
        let path_file = Rc::<Path>::from(session_dir.join("path"));
        let temp_path = Rc::<Path>::from(session_dir.join(TEMP_DIR));

        let tools_path;
        let runner_os;

        let mut tree = Tree::new();
        let mut env = BTreeMap::new();
        let mut file_env = BTreeMap::new();

        if let Some(runner) = runner {
            file_env.insert("GITHUB_ACTION_PATH", Rc::<Path>::from(runner.action_path()));
            tools_path = Rc::<Path>::from(runner.repo_dir().join("tools"));
            tree.insert(
                ["runner", "action_path"],
                &*runner.action_path().to_string_lossy(),
            );
        } else {
            // Unlike the rest this is a cache, so it is shared by every session.
            tools_path = Rc::<Path>::from(batch.cache_dir()?.join("state").join("tools"));
        }

        file_env.insert("GITHUB_ENV", env_file.clone());
        file_env.insert("GITHUB_PATH", path_file.clone());
        file_env.insert("GITHUB_OUTPUT", output_file.clone());
        file_env.insert("RUNNER_TOOL_CACHE", tools_path.clone());
        file_env.insert("RUNNER_TEMP", temp_path.clone());

        if let Some(c) = c {
            if let Some(repo) = c.repo {
                env.insert(String::from("GITHUB_ACTION_REPOSITORY"), repo.to_owned());
            }

            runner_os = c.os();
        } else {
            runner_os = &batch.cx.os;
        }

        tree.insert(["runner", "os"], runner_os.as_tree_value());

        let github_tree = [(String::from("server"), RStr::new(batch.github_server()))]
            .into_iter()
            .chain(batch.github_token().map(|t| (String::from("token"), t)));

        tree.insert_prefix(["github"], github_tree);

        env.insert(
            String::from("GITHUB_SERVER"),
            RString::from(batch.github_server()),
        );

        if let Some(c) = c {
            let mut inputs = BTreeMap::new();

            if let Some(runner) = runner {
                let eval = Eval::new(&tree);

                for (k, v) in runner.defaults() {
                    let value = eval_step(eval, v, c.skipped().is_some())?;
                    inputs.insert(k.to_owned(), value.into_owned());
                }
            }

            inputs.extend(
                c.inputs()
                    .map(|(key, value)| (key.to_owned(), value.to_owned())),
            );

            if !inputs.is_empty() {
                for (key, value) in &inputs {
                    let key = key.to_uppercase();
                    env.insert(format!("INPUT_{key}"), value.clone());
                }

                tree.insert_prefix(["inputs"], inputs.clone());
            }
        }

        let reserved = env.keys().cloned();
        let reserved = reserved.chain(file_env.keys().map(|&key| key.to_owned()));
        let reserved = Rc::new(reserved.collect());

        for (key, value) in &step_env.values {
            env.entry(key.clone()).or_insert_with(|| value.clone());
        }

        let env_tree = env.iter().map(|(k, v)| (k.clone(), v.clone()));
        let env_tree = env_tree.chain(
            file_env
                .iter()
                .map(|(&k, v)| (k.to_owned(), RString::from(v.to_string_lossy()))),
        );

        tree.insert_prefix(["env"], env_tree);

        let env = Rc::new(env);
        let tree = Rc::new(tree);
        let file_env = Rc::new(file_env);

        Ok(Self {
            env,
            step_env: Rc::new(step_env.clone()),
            reserved,
            tree,
            file_env,
            env_file,
            path_file,
            output_file,
            tools_path,
            temp_path,
        })
    }

    /// Add what has been written to `$GITHUB_ENV`, which replaces what the
    /// workflow and the job set, but not what a step does.
    pub(super) fn with_written(mut self, written: &BTreeMap<String, RString>) -> Self {
        let written = written
            .iter()
            .filter(|(key, _)| !self.step_env.from_steps.contains(*key))
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect::<BTreeMap<_, _>>();

        if written.is_empty() {
            return self;
        }

        Rc::make_mut(&mut self.step_env)
            .values
            .extend(written.clone());

        let written = written
            .into_iter()
            .filter(|(key, _)| !self.reserved.contains(key))
            .collect::<BTreeMap<_, _>>();

        Rc::make_mut(&mut self.tree).insert_prefix(["env"], written.clone());
        Rc::make_mut(&mut self.env).extend(written);
        self
    }

    /// Extend with a specified set of environments.
    ///
    /// Variables which can't be evaluated are kept as they are written, and
    /// returned with why. It is an error unless the step they are for is
    /// skipped.
    pub(super) fn extend_with(
        mut self,
        parent: &Tree,
        raw_env: &BTreeMap<String, String>,
    ) -> (Self, Vec<(String, ExprError)>) {
        let mut errors = Vec::new();

        if parent.is_empty() && raw_env.is_empty() {
            return (self, errors);
        }

        let mut tree = self.tree.as_ref().clone();

        if !parent.is_empty() {
            tree.extend(parent);
        }

        if !raw_env.is_empty() {
            let eval = Eval::new(&tree);

            let mut new_env = BTreeMap::new();

            for (k, v) in raw_env {
                let value = match eval.eval(v) {
                    Ok(value) => value.into_owned(),
                    Err(error) => {
                        errors.push((k.clone(), error));
                        RString::from(v)
                    }
                };

                new_env.insert(k.clone(), value);
            }

            tree.insert_prefix(["env"], new_env.clone());

            Rc::make_mut(&mut self.env).extend(new_env.clone());

            let step_env = Rc::make_mut(&mut self.step_env);
            step_env.from_steps.extend(new_env.keys().cloned());
            step_env.values.extend(new_env);
        }

        self.tree = Rc::new(tree);
        (self, errors)
    }

    /// Modify the tree of the environment.
    pub(super) fn with_tree(self, tree: Rc<Tree>) -> Self {
        Self { tree, ..self }
    }

    /// Build an os environment.
    pub(super) fn build_os_env(&self) -> BTreeMap<String, OsArg> {
        let files = self
            .file_env
            .iter()
            .map(|(&key, value)| (key.to_owned(), OsArg::from(value)));

        let values = self.env.iter().map(|(k, v)| (k.clone(), OsArg::from(v)));

        files.chain(values).collect::<BTreeMap<_, _>>()
    }

    #[inline]
    pub(super) fn decorate(&self, run: Run) -> Run {
        run.with_env_is_file(self.file_env.keys().cloned())
            .with_env_file(Some(self.env_file.clone()))
            .with_path_file(Some(self.path_file.clone()))
            .with_output_file(Some(self.output_file.clone()))
            .with_tools_path(self.tools_path.clone())
            .with_temp_path(self.temp_path.clone())
    }
}
