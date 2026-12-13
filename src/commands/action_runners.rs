use std::collections::{BTreeMap, HashMap};
use std::error::Error;
use std::fmt;
use std::path::Path;
use std::rc::Rc;
use std::str;
use std::sync::Arc;

use anyhow::{Result, bail};

use crate::action::ActionKind;
use crate::rstr::rformat;

use super::{
    ActionConfig, Env, Schedule, ScheduleGroup, ScheduleNodeAction, ScheduleOutputs, SessionConfig,
    build_steps,
};

#[derive(Debug)]
pub(super) struct ActionRunner {
    kind: ActionKind,
    defaults: BTreeMap<String, String>,
    outputs: BTreeMap<String, String>,
    action_path: Rc<Path>,
    repo_dir: Rc<Path>,
}

impl ActionRunner {
    pub(super) fn new(
        kind: ActionKind,
        defaults: BTreeMap<String, String>,
        outputs: BTreeMap<String, String>,
        action_path: Rc<Path>,
        repo_dir: Rc<Path>,
    ) -> Self {
        Self {
            kind,
            defaults,
            outputs,
            action_path,
            repo_dir,
        }
    }

    /// Get the state directory associated with the action.
    pub(super) fn repo_dir(&self) -> &Path {
        &self.repo_dir
    }

    /// Get the action path.
    pub(super) fn action_path(&self) -> &Path {
        &self.action_path
    }

    /// Get default input variables.
    pub(super) fn defaults(&self) -> impl Iterator<Item = (&str, &str)> {
        self.defaults.iter().map(|(k, v)| (k.as_str(), v.as_str()))
    }

    /// Get output variables.
    pub(super) fn outputs(&self) -> impl Iterator<Item = (&str, &str)> {
        self.outputs.iter().map(|(k, v)| (k.as_str(), v.as_str()))
    }
}

/// Why an action can't be used, which is the same for every step using it.
#[derive(Debug, Clone)]
pub(super) struct ActionError(Arc<anyhow::Error>);

impl From<anyhow::Error> for ActionError {
    fn from(error: anyhow::Error) -> Self {
        Self(Arc::new(error))
    }
}

impl fmt::Display for ActionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl Error for ActionError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        self.0.source()
    }
}

#[derive(Default, Debug)]
pub(crate) struct ActionRunners {
    runners: HashMap<String, ActionRunner>,
    errors: HashMap<String, ActionError>,
}

impl ActionRunners {
    /// Test if the given action has been loaded, or has failed to.
    pub(super) fn contains(&self, key: &str) -> bool {
        self.runners.contains_key(key) || self.errors.contains_key(key)
    }

    /// Keep why an action can't be used until a step needs it.
    pub(super) fn insert_error(&mut self, key: String, error: impl Into<ActionError>) {
        let error = error.into();
        tracing::debug!(key, ?error, "Action can't be used");
        self.errors.insert(key, error);
    }

    /// Get why an action can't be used, if it can't.
    pub(super) fn error(&self, key: &str) -> Option<&ActionError> {
        self.errors.get(key)
    }

    /// Insert an action runner.
    pub(super) fn insert(&mut self, key: String, runner: ActionRunner) {
        self.runners.insert(key, runner);
    }

    /// Build the run configurations of an action.
    pub(super) fn build(
        &self,
        batch: &SessionConfig<'_, '_>,
        c: &ActionConfig<'_>,
    ) -> Result<RunnerSteps> {
        let exposed = c.action_name().to_exposed();

        let Some(action) = self.runners.get(&*exposed) else {
            bail!("Could not find action runner for {}", c.action_name());
        };

        let mut pre = None;
        let mut post = None;

        let main = match &action.kind {
            ActionKind::Node {
                main: main_path,
                pre: pre_path,
                pre_if,
                post: post_path,
                post_if,
                node_version,
            } => {
                let env = Env::new(batch, Some(action), Some(c), c.env())?;

                if let Some(path) = pre_path {
                    pre = Some(Schedule::Group(ScheduleGroup::new(
                        Some(rformat!("{} (pre)", c.action_name()).as_rc()),
                        c.id().cloned(),
                        Rc::from([Schedule::NodeAction(ScheduleNodeAction::new(
                            path.clone(),
                            *node_version,
                            c.skipped(),
                            env.clone(),
                            pre_if.clone(),
                        ))]),
                    )));
                }

                if let Some(path) = post_path {
                    post = Some(Schedule::Group(ScheduleGroup::new(
                        Some(rformat!("{} (post)", c.action_name()).as_rc()),
                        c.id().cloned(),
                        Rc::from([Schedule::NodeAction(ScheduleNodeAction::new(
                            path.clone(),
                            *node_version,
                            c.skipped(),
                            env.clone(),
                            post_if.clone(),
                        ))]),
                    )));
                }

                let outputs = action
                    .outputs()
                    .map(|(k, v)| (k.to_owned(), v.to_owned()))
                    .collect::<BTreeMap<_, _>>();

                let mut group = ScheduleGroup::new(
                    Some(c.action_name().as_rc()),
                    c.id().cloned(),
                    Rc::from([Schedule::NodeAction(ScheduleNodeAction::new(
                        main_path.clone(),
                        *node_version,
                        c.skipped(),
                        env.clone(),
                        None,
                    ))]),
                );

                if !outputs.is_empty() && c.skipped().is_none() {
                    group = group.with_outputs(ScheduleOutputs {
                        env,
                        outputs: Rc::new(outputs),
                    });
                }

                Schedule::Group(group)
            }
            ActionKind::Composite { steps } => build_steps(
                batch,
                Some(c),
                c.id(),
                Some(c.action_name()),
                steps,
                Some(action),
                c.env(),
            )?,
        };

        Ok(RunnerSteps { main, pre, post })
    }
}

pub(super) struct RunnerSteps {
    pub(super) main: Schedule,
    pub(super) pre: Option<Schedule>,
    pub(super) post: Option<Schedule>,
}
