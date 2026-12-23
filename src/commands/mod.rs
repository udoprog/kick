//! Helper system for setting up and running batches of commands.

mod action_config;
pub(crate) use self::action_config::ActionConfig;

mod action_runners;
use self::action_runners::{ActionError, ActionRunner, ActionRunners};

mod actions;
use self::actions::Actions;
pub(crate) use self::actions::StringObjectId;

mod batch;
pub(crate) use self::batch::Batch;

mod session_config;
use self::session_config::SessionConfig;

mod batch_options;
pub(crate) use self::batch_options::{BatchOptions, redact_value};

mod colors;
pub(crate) use self::colors::Colors;

mod env;
use self::env::{Env, StepEnv};

mod host;

mod r#prepare;
pub(crate) use self::r#prepare::Session;

mod remediations;
pub(crate) use self::remediations::Remediations;

mod report;
pub(crate) use self::report::Record;

mod run_on;
use self::run_on::RunOn;

mod run;
use self::run::{Interpreter, Run, RunKind};

mod schedule;
use self::schedule::{
    Schedule, ScheduleBasicCommand, ScheduleGroup, ScheduleNodeAction, ScheduleOutputs,
    ScheduleUse, build_steps,
};

mod scheduler;
use self::scheduler::Scheduler;

mod sessions;
pub(crate) use self::sessions::remove_abandoned;

mod uses;
use self::uses::{ActionName, Uses};

mod workflows;
pub(crate) use self::workflows::LoadedWorkflows;

mod written;

#[cfg(test)]
#[cfg(unix)]
mod tests;
