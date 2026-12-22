use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::env::consts::ARCH;
use std::path::Path;
use std::rc::Rc;

use crate::error::{Context, Message, Result};

use crate::config::Os;
use crate::process::OsArg;
use crate::rstr::{RStr, RString};
use crate::workflows::{Eval, ExprError, Tree, Unset};

use super::{ActionConfig, ActionRunner, Run, RunOn, SessionConfig};

/// The name of `$RUNNER_TEMP` in the directory of the session.
pub(super) const TEMP_DIR: &str = "temp";

/// Evaluate what belongs to a step, which is kept as it is written if that
/// fails and the step is `skipped`.
pub(super) fn eval_step<'s>(eval: &Eval, source: &'s str, skipped: bool) -> Result<Cow<'s, RStr>> {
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

/// The architecture as GitHub names it, if it has a name for it.
pub(super) fn runner_arch(arch: &str) -> Option<&'static str> {
    match arch {
        "x86" => Some("X86"),
        "x86_64" => Some("X64"),
        "arm" => Some("ARM"),
        "aarch64" => Some("ARM64"),
        _ => None,
    }
}

/// A path of this system as it is on the one which a step runs on.
fn path_on(run_on: RunOn, path: &Path) -> Cow<'_, str> {
    let path = path.to_string_lossy();

    match run_on {
        RunOn::Same => path,
        RunOn::Wsl(..) => match path_to_wsl(&path) {
            Some(path) => Cow::Owned(path),
            None => path,
        },
    }
}

/// Translate a Windows path such as `C:\repo` to `/mnt/c/repo`, and
/// `\\wsl.localhost\Ubuntu\repo` to `/repo`.
///
/// Returns `None` if it isn't a path which WSL has.
fn path_to_wsl(path: &str) -> Option<String> {
    let path = path.replace('\\', "/");
    let path = path.strip_prefix("//?/").unwrap_or(&path);
    let unc = path.strip_prefix("UNC/").or(path.strip_prefix("//"));

    if let Some(unc) = unc {
        let (host, path) = unc.split_once('/')?;

        if !matches!(host, "wsl.localhost" | "wsl$") {
            return None;
        }

        let path = path.split_once('/').map_or("", |(_, path)| path);
        return Some(format!("/{path}"));
    }

    let (drive, path) = path.split_once(':')?;
    let mut letters = drive.chars();

    let (Some(letter), None) = (letters.next(), letters.next()) else {
        return None;
    };

    if !letter.is_ascii_alphabetic() || !path.starts_with('/') {
        return None;
    }

    let path = format!("/mnt/{}{path}", letter.to_ascii_lowercase());
    Some(path.trim_end_matches('/').to_owned())
}

#[derive(Clone)]
pub(super) struct Env {
    env: Rc<BTreeMap<String, RString>>,
    pub(super) step_env: Rc<StepEnv>,
    /// The variables in `env` which kick sets itself.
    reserved: Rc<BTreeSet<String>>,
    pub(super) tree: Rc<Tree>,
    file_env: Rc<BTreeMap<&'static str, Rc<Path>>>,
    /// The paths which expressions see outside of `env`.
    paths: Rc<BTreeMap<[&'static str; 2], Rc<Path>>>,
    /// The system which the paths in `tree` are for.
    run_on: RunOn,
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

        let mut tree = batch.context();
        let mut env = BTreeMap::new();
        let mut file_env = BTreeMap::new();
        let mut paths = BTreeMap::new();

        if c.is_some_and(|c| c.skipped().is_some()) {
            tree.set_unset(None);
        }

        if let Some(runner) = runner {
            let action_path = Rc::<Path>::from(runner.action_path());
            file_env.insert("GITHUB_ACTION_PATH", action_path.clone());
            paths.insert(["github", "action_path"], action_path);
            tools_path = Rc::<Path>::from(runner.repo_dir().join("tools"));
        } else {
            // Unlike the rest this is a cache, so it is shared by every session.
            tools_path = Rc::<Path>::from(batch.cache_dir()?.join("state").join("tools"));
        }

        file_env.insert("GITHUB_ENV", env_file.clone());
        file_env.insert("GITHUB_PATH", path_file.clone());
        file_env.insert("GITHUB_OUTPUT", output_file.clone());
        file_env.insert("RUNNER_TOOL_CACHE", tools_path.clone());
        file_env.insert("RUNNER_TEMP", temp_path.clone());

        let workspace = Rc::<Path>::from(batch.workspace.as_path());
        file_env.insert("GITHUB_WORKSPACE", workspace.clone());

        paths.insert(["github", "workspace"], workspace);
        paths.insert(["runner", "temp"], temp_path.clone());
        paths.insert(["runner", "tool_cache"], tools_path.clone());

        let run_on = c.map(ActionConfig::run_on).unwrap_or_default();

        for (&key, path) in &paths {
            tree.insert(key, &*path_on(run_on, path));
        }

        if let Some(c) = c {
            if let Some(repo) = &c.repo {
                env.insert(String::from("GITHUB_ACTION_REPOSITORY"), repo.clone());
            }

            runner_os = c.os();
        } else {
            runner_os = &batch.cx.os;
        }

        tree.insert(["runner", "os"], runner_os.as_tree_value());

        if let Some(arch) = runner_arch(ARCH) {
            tree.insert(["runner", "arch"], arch);
        }

        env.insert(
            String::from("GITHUB_SERVER_URL"),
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
                .map(|(&k, v)| (k.to_owned(), RString::from(path_on(run_on, v)))),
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
            paths: Rc::new(paths),
            run_on,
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

        self.replace(written);
        self
    }

    /// Replace variables of the environment, except for those which kick sets.
    fn replace(&mut self, values: BTreeMap<String, RString>) {
        if values.is_empty() {
            return;
        }

        Rc::make_mut(&mut self.step_env)
            .values
            .extend(values.clone());

        let values = values
            .into_iter()
            .filter(|(key, _)| !self.reserved.contains(key))
            .collect::<BTreeMap<_, _>>();

        Rc::make_mut(&mut self.tree).insert_prefix(["env"], values.clone());
        Rc::make_mut(&mut self.env).extend(values);
    }

    /// Have expressions see the name and the paths of the system which a step
    /// runs on.
    ///
    /// The variables which are paths are left to WSL to translate.
    pub(super) fn on(mut self, run_on: RunOn, os: &Os) -> Self {
        Rc::make_mut(&mut self.tree).insert(["runner", "os"], os.as_tree_value());

        if self.run_on == run_on {
            return self;
        }

        self.run_on = run_on;

        let tree = Rc::make_mut(&mut self.tree);

        for (&key, path) in self.paths.iter() {
            tree.insert(key, &*path_on(run_on, path));
        }

        for (&key, path) in self.file_env.iter() {
            tree.insert(["env", key], &*path_on(run_on, path));
        }

        // The environment of the workflow and the job is evaluated before it is
        // known where the job runs, so it might contain the workspace.
        if let Some(workspace) = self.paths.get(&["github", "workspace"]) {
            let from = workspace.to_string_lossy();
            let to = path_on(run_on, workspace);

            let values = self.step_env.values.iter();
            let values = values.filter(|(_, value)| from != to && value.as_raw().contains(&*from));
            let values = values.map(|(key, value)| (key.clone(), value.replace(&from, &to)));
            let values = values.collect();
            self.replace(values);
        }

        self
    }

    /// Keep the names which expressions read but aren't set in `unset`.
    pub(super) fn with_unset(mut self, unset: Option<Unset>) -> Self {
        Rc::make_mut(&mut self.tree).set_unset(unset);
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

#[cfg(test)]
mod tests {
    use super::{path_to_wsl, runner_arch};

    #[test]
    fn paths_are_translated_to_wsl() {
        let wsl = |path| path_to_wsl(path);
        let some = |path: &str| Some(path.to_owned());

        assert_eq!(wsl(r"C:\Users\me\repo"), some("/mnt/c/Users/me/repo"));
        assert_eq!(wsl(r"\\?\D:\repo"), some("/mnt/d/repo"));
        assert_eq!(wsl(r"C:\"), some("/mnt/c"));
        assert_eq!(wsl(r"\\wsl.localhost\Ubuntu\home\me"), some("/home/me"));
        assert_eq!(wsl(r"\\?\UNC\wsl$\Ubuntu\home"), some("/home"));
        assert_eq!(wsl(r"\\server\share\repo"), None);
        assert_eq!(wsl("C:repo"), None);
        assert_eq!(wsl("/home/me"), None);
    }

    #[test]
    fn architectures_are_named_as_github_does() {
        assert_eq!(runner_arch("x86_64"), Some("X64"));
        assert_eq!(runner_arch("aarch64"), Some("ARM64"));
        assert_eq!(runner_arch("riscv64"), None);
    }
}
