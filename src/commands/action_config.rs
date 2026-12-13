use std::collections::BTreeMap;
use std::rc::Rc;

use anyhow::Result;

use crate::config::Os;
use crate::rstr::{RStr, RString};

use super::{Batch, SessionConfig};

/// An actions configuration.
pub(crate) struct ActionConfig<'a> {
    os: &'a Os,
    action_name: &'a RStr,
    id: Option<&'a Rc<RStr>>,
    skipped: Option<String>,
    inputs: BTreeMap<String, RString>,
    env: BTreeMap<String, RString>,
    pub(super) repo: Option<&'a RStr>,
}

impl<'a> ActionConfig<'a> {
    /// Construct a new action configuration.
    pub(crate) fn new(os: &'a Os, action_name: &'a RStr) -> Self {
        Self {
            os,
            action_name,
            id: None,
            skipped: None,
            inputs: BTreeMap::new(),
            env: BTreeMap::new(),
            repo: None,
        }
    }

    /// Get the repo from the name of the name of the action, if it matches the
    /// pattern `<user>/<repo>@<version>`.
    pub(crate) fn repo_from_name(mut self) -> Self {
        if let Some((repo, _)) = self.action_name.split_once('@')
            && repo.find('/').is_some()
        {
            self.repo = Some(repo);
        }

        self
    }

    /// Get the os of the action.
    pub(super) fn os(&self) -> &Os {
        self.os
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
    pub(super) fn env(&self) -> &BTreeMap<String, RString> {
        &self.env
    }

    /// Set the environment of the step which uses the action.
    pub(super) fn with_env(mut self, env: BTreeMap<String, RString>) -> Self {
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
