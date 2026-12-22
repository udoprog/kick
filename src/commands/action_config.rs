use std::collections::BTreeMap;
use std::rc::Rc;

use crate::error::Result;

use crate::config::Os;
use crate::rstr::{RStr, RString};

use super::{Batch, RunOn, SessionConfig, StepEnv, Uses};

/// An actions configuration.
pub(crate) struct ActionConfig<'a> {
    os: &'a Os,
    run_on: RunOn,
    action_name: &'a RStr,
    id: Option<&'a Rc<RStr>>,
    skipped: Option<String>,
    inputs: BTreeMap<String, RString>,
    env: StepEnv,
    /// The repo which the action is in, like `owner/repo`.
    pub(super) repo: Option<RString>,
}

impl<'a> ActionConfig<'a> {
    /// Construct a new action configuration.
    pub(crate) fn new(os: &'a Os, action_name: &'a RStr) -> Self {
        Self {
            os,
            run_on: RunOn::Same,
            action_name,
            id: None,
            skipped: None,
            inputs: BTreeMap::new(),
            env: StepEnv::default(),
            repo: None,
        }
    }

    /// Get the repo from the name of the action, if it is one which is in a
    /// repo.
    pub(crate) fn repo_from_name(mut self) -> Self {
        self.repo = Uses::parse(self.action_name)
            .ok()
            .map(|uses| uses.repository());
        self
    }

    /// Get the os of the action.
    pub(super) fn os(&self) -> &Os {
        self.os
    }

    /// Get where the action runs.
    pub(super) fn run_on(&self) -> RunOn {
        self.run_on
    }

    /// Set where the action runs.
    pub(super) fn with_run_on(mut self, run_on: RunOn) -> Self {
        self.run_on = run_on;
        self
    }

    /// Get the name of the action being configured.
    pub(crate) fn action_name(&self) -> &RStr {
        self.action_name
    }

    /// Get the id of the action.
    pub(crate) fn id(&self) -> Option<&Rc<RStr>> {
        self.id
    }

    /// Get the skipped config.
    pub(crate) fn skipped(&self) -> Option<&str> {
        self.skipped.as_deref()
    }

    /// Get the input variables for runner.
    pub(crate) fn inputs(&self) -> impl Iterator<Item = (&str, &RStr)> {
        self.inputs.iter().map(|(k, v)| (k.as_str(), v.as_rstr()))
    }

    /// Set the id of the action.
    pub(crate) fn with_id(mut self, id: Option<&'a Rc<RStr>>) -> Self {
        self.id = id;
        self
    }

    /// Set the skipped status of the action.
    pub(crate) fn with_skipped<S>(mut self, skipped: Option<S>) -> Self
    where
        S: AsRef<RStr>,
    {
        self.skipped = skipped.map(|s| s.as_ref().to_string_lossy().into_owned());
        self
    }

    /// Set inputs variables for runner.
    pub(crate) fn with_inputs(mut self, inputs: BTreeMap<String, RString>) -> Self {
        self.inputs = inputs;
        self
    }

    /// Get the environment of the step which uses the action.
    pub(super) fn env(&self) -> &StepEnv {
        &self.env
    }

    /// Set the environment of the step which uses the action.
    pub(super) fn with_env(mut self, env: StepEnv) -> Self {
        self.env = env;
        self
    }

    /// Construct a new use batch.
    pub(crate) fn new_use_batch(
        &self,
        batch: &SessionConfig<'_, '_>,
        id: impl AsRef<RStr>,
    ) -> Result<Batch> {
        Batch::with_use(batch, self, id)
    }
}
